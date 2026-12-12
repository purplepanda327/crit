"""The native window displays the same Crit PTY and routes controls to its rendered hit targets."""
import fcntl
import json
from collections import deque
import os
from pathlib import Path
import shlex
import socket
import signal
import subprocess
import struct
import sys
import termios

if __name__ == "__main__" and "CRIT_DESKTOP_EXE_FD" in os.environ:
    # Keep the Rust-selected executable open in the GTK process while VTE
    # starts its matching terminal. Other spawned programs do not need this fd.
    executable_fd = int(os.environ.pop("CRIT_DESKTOP_EXE_FD"))
    os.set_inheritable(executable_fd, False)
    sys.argv[1] = f"/proc/{os.getpid()}/fd/{executable_fd}"

try:
    import gi
    gi.require_version("Atk", "1.0")
    gi.require_version("Gdk", "3.0")
    gi.require_version("Gtk", "3.0")
    gi.require_version("Vte", "2.91")
    from gi.repository import Atk, Gdk, Gio, GLib, Gtk, Pango, Vte
except (ImportError, ValueError) as error:
    sys.exit(f"crit desktop requires Python PyGObject, GTK 3 and VTE 2.91: {error}")

CSS = b"""
#toolbar {
  min-height: 40px; padding: 0 9px; border: 0; border-radius: 0;
  box-shadow: none; background-image: none;
}
button.commands, button.tab, button.light {
  padding: 0; margin: 0; min-width: 0; min-height: 0; border: 0;
  border-radius: 0; box-shadow: none; text-shadow: none;
  background-image: none; background-color: transparent; font-family: sans-serif;
}
button.commands { min-width: 32px; }
button.routing { padding: 0 8px; }
button.light { min-width: 12px; min-height: 12px; border-radius: 50%; }
button.light.close { background-color: #fc625d; }
button.light.minimize { background-color: #fdbc40; }
button.light.maximize { background-color: #34c749; }
button.light:hover { border: 1px solid rgba(255,255,255,.65); }
button.tab { padding: 0 15px 0 9px; font-size: 15px; }
#toolbar.compact { min-height: 32px; padding: 0 5px; }
#toolbar.compact button.tab { padding: 0 7px 0 3px; font-size: 14px; }
#toolbar.compact button.commands { min-width: 26px; }
button.chat-filter { padding: 0 5px; font-size: 12px; }
.chat-empty { font-family: sans-serif; font-size: 12px; padding: 0 5px; }
button.overflow { padding: 0 4px; font-size: 12px; }
.tab-mark { min-width: 2px; min-height: 14px; margin: 0 7px 0 0; }
#toolbar.compact .tab-mark { margin-right: 4px; min-height: 12px; }
button.tab, .tab-mark { transition: none; }
button.tab label.selected-caption { font-weight: 600; }
.tab-status { font-family: monospace; margin-left: 2px; }
.tab-status.working { color: #90bfff; }
.tab-status.blocked { color: #e8bc80; }
.tab-status.done { color: #a5d6b3; }
.tab-status.error { color: #ed9191; }
window.solid-csd decoration, #crit-window decoration { padding: 0; border-radius: 7px; box-shadow: none; }
vte-terminal { padding: 0; }
"""


def light_desktop():
    requested = os.environ.get("CRIT_DESKTOP_THEME")
    if requested in ("dark", "light"):
        return requested == "light"
    gtk_variant = os.environ.get("GTK_THEME", "").rpartition(":")[2].lower()
    if gtk_variant in ("dark", "light"):
        return gtk_variant == "light"
    schemas = Gio.SettingsSchemaSource.get_default()
    schema = schemas.lookup("org.gnome.desktop.interface", True) if schemas else None
    if schema and schema.has_key("color-scheme"):
        return Gio.Settings.new_full(schema, None, None).get_string("color-scheme") == "prefer-light"
    return False


KITTY_ANSI = ("000000 cc0403 19cb00 cecb00 0d73cc cb1ed1 0dcdcd dddddd "
              "767676 f2201f 23fd00 fffd00 1a8fff fd28ff 14ffff ffffff")
ALACRITTY_ANSI = ("181818 ac4242 90a959 f4bf75 6a9fb5 aa759f 75b5aa d8d8d8 "
                  "6b6b6b c55555 aac474 feca88 82b8c8 c28cb8 93d3c3 f8f8f8")
ANSI_NAMES = ("black", "red", "green", "yellow", "blue", "magenta", "cyan", "white")
FRAME_BYTES = 262144


def rgb(value):
    """Normalize terminal config colors to unambiguous RGB for GTK and the PTY."""
    if not isinstance(value, str):
        return None
    rgba = Gdk.RGBA()
    if rgba.parse(value):
        return "#" + "".join(f"{round(channel * 255):02x}" for channel in (rgba.red, rgba.green, rgba.blue))
    return None


def terminal_settings(path, alacritty, values, parents=()):
    """Read static styling in include order. An include cycle never hides later overrides."""
    try:
        identity = path.resolve()
        if identity in parents or len(parents) >= 16 or not path.is_file():
            return
        parents = (*parents, identity)
        contents = path.read_text(encoding="utf-8")
        if alacritty:
            try:
                import tomllib
            except ImportError:
                import tomli as tomllib
            config = tomllib.loads(contents)
            def table(node, key):
                child = node.get(key)
                return child if isinstance(child, dict) else {}
            includes = table(config, "general").get("import", config.get("import", []))
            if isinstance(includes, list):
                for include in includes:
                    if isinstance(include, str):
                        terminal_settings(path.parent / Path(include).expanduser(), True, values, parents)
            colors = table(config, "colors")
            values.update(table(colors, "primary"))
            for group, key, setting in (("cursor", "cursor", "cursor"), ("cursor", "text", "cursor_text_color"),
                                        ("selection", "background", "selection_background"),
                                        ("selection", "text", "selection_foreground")):
                if key in table(colors, group):
                    values[setting] = colors[group][key]
            for offset, group in ((0, "normal"), (8, "bright")):
                for index, key in enumerate(ANSI_NAMES, offset):
                    if key in table(colors, group):
                        values[f"color{index}"] = colors[group][key]
            indexed = colors.get("indexed_colors", [])
            if isinstance(indexed, list):
                for entry in indexed:
                    if isinstance(entry, dict) and type(entry.get("index")) is int and 16 <= entry["index"] < 256:
                        values[f"color{entry['index']}"] = entry.get("color")
            if "draw_bold_text_with_bright_colors" in colors:
                values["bright_bold"] = colors["draw_bold_text_with_bright_colors"] is True
            font = table(config, "font")
            if "size" in font:
                values["font_size"] = font["size"]
            if "family" in table(font, "normal"):
                values["font_family"] = font["normal"]["family"]
        else:
            for line in contents.splitlines():
                words = line.lstrip().split(None, 1)
                if len(words) != 2 or words[0].startswith("#"):
                    continue
                key, value = words
                if key in ("include", "globinclude"):
                    target = Path(os.path.expandvars(value.strip())).expanduser()
                    if key == "include":
                        terminal_settings(path.parent / target, False, values, parents)
                    else:
                        import glob
                        for candidate in sorted(glob.iglob(str(path.parent / target))):
                            terminal_settings(Path(candidate), False, values, parents)
                elif key in ("foreground", "background", "cursor", "cursor_text_color", "selection_foreground",
                             "selection_background", "font_family", "font_size") or key.startswith("color"):
                    values[key] = value.strip()
    except (OSError, ValueError, RuntimeError, ImportError):
        return


def terminal_profile():
    home = Path.home()
    config = Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
    kitty_directory = os.environ.get("KITTY_CONFIG_DIRECTORY")
    kitty = [Path(kitty_directory) / "kitty.conf"] if kitty_directory else [
        config / "kitty/kitty.conf", home / ".config/kitty/kitty.conf"]
    workbox = socket.gethostname() == "workbox"
    alacritty = ([config / "crit/alacritty.toml"] if workbox else []) + [
        config / "alacritty/alacritty.toml", config / "alacritty.toml", home / ".config/alacritty/alacritty.toml",
        home / ".alacritty.toml", Path("/etc/alacritty/alacritty.toml")]
    kitty_path = next((p for p in kitty if p.is_file()), None)
    alacritty_path = next((p for p in alacritty if p.is_file()), None)
    use_alacritty = workbox or bool(os.environ.get("ALACRITTY_WINDOW_ID")) or (
        alacritty_path is not None and not kitty_path and not os.environ.get("KITTY_WINDOW_ID"))
    values = {} if use_alacritty else {
        "cursor": "#cccccc", "cursor_text_color": "#111111",
        "selection_background": "#fffacd", "selection_foreground": "#000000"}
    profile_path = alacritty_path if use_alacritty else kitty_path
    if profile_path:
        terminal_settings(profile_path, use_alacritty, values)
    # A live Kitty window may have runtime colors that differ from its configuration.
    window, listen = os.environ.get("KITTY_WINDOW_ID", ""), os.environ.get("KITTY_LISTEN_ON", "")
    if not use_alacritty and window.isdecimal() and listen.startswith("unix:"):
        try:
            reply = subprocess.run(["kitten", "@", "--to", listen, "get-colors", "--match", f"id:{window}"],
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   timeout=.15, check=True, text=True)
            for line in reply.stdout.splitlines():
                pair = line.split(None, 1)
                if len(pair) == 2:
                    values[pair[0]] = pair[1]
        except (OSError, ValueError, subprocess.SubprocessError):
            pass
    values["background"] = rgb(values.get("background")) or ("#181818" if use_alacritty else "#000000")
    values["foreground"] = rgb(values.get("foreground")) or ("#d8d8d8" if use_alacritty else "#dddddd")
    basic = (ALACRITTY_ANSI if use_alacritty else KITTY_ANSI).split()
    # Keep the standard xterm extended palette unless the terminal profile overrides it.
    levels = (0, 95, 135, 175, 215, 255)
    extended = [f"{r:02x}{g:02x}{b:02x}" for r in levels for g in levels for b in levels]
    extended += [f"{level:02x}" * 3 for level in range(8, 239, 10)]
    values["ansi"] = [color(rgb(values.get(f"color{i}")) or "#" + base) for i, base in enumerate(basic + extended)]
    family = values.get("font_family")
    if not use_alacritty and isinstance(family, str) and "=" in family:
        try:
            family = next((arg[7:] for arg in shlex.split(family) if arg.startswith("family=")), None)
        except ValueError:
            family = None
    font = Pango.FontDescription()
    font.set_family(family if isinstance(family, str) and family else "Monospace")
    try:
        size = float(values.get("font_size", 11.25 if use_alacritty else 11))
    except (TypeError, ValueError):
        size = 11
    font.set_size(round((size if 1 <= size <= 200 else 11) * Pango.SCALE))
    values["font"] = font
    return values


def styled(widget, *classes):
    for name in classes:
        widget.get_style_context().add_class(name)
    return widget


def label(text, style=None):
    widget = Gtk.Label(label=text, xalign=0)
    widget.set_single_line_mode(True)
    widget.set_ellipsize(Pango.EllipsizeMode.END)
    return styled(widget, style) if style else widget


def button(content, tooltip, func, *styles):
    item = styled(Gtk.Button(), *styles)
    item.set_can_focus(False)
    item.add(content if isinstance(content, Gtk.Widget) else Gtk.Label(label=content))
    item.set_tooltip_text(tooltip)
    item.get_accessible().set_name(tooltip)
    item.connect("clicked", lambda *_: func())
    return item


def clear(box):
    for child in box.get_children():
        box.remove(child)


def color(value):
    rgba = Gdk.RGBA()
    rgba.parse(value)
    return rgba


class WorkspaceTab(Gtk.Button):
    """Draw the selection behind the caption without changing the button geometry."""
    REVEAL_US = 200_000
    MARKER_FADE_US = 120_000

    def __init__(self, desktop):
        super().__init__()
        self.desktop = desktop
        self.state = None
        self.reveal = 1.0
        self.reveal_tick = 0
        self.set_can_focus(False)
        styled(self, "tab")
        contents = Gtk.Box()
        self.mark = styled(Gtk.Box(), "tab-mark")
        self.mark.set_valign(Gtk.Align.CENTER)
        # A homogeneous stack reserves both font weights so the row stays still on selection.
        self.captions = Gtk.Stack()
        self.regular = label("")
        self.selected = styled(label(""), "selected-caption")
        for caption in (self.regular, self.selected):
            self.captions.add(caption)
        contents.pack_start(self.mark, False, False, 0)
        contents.pack_start(self.captions, True, True, 0)
        self.indicator = styled(Gtk.Label(), "tab-status")
        self.indicator.set_width_chars(1)
        contents.pack_end(self.indicator, False, False, 0)
        self.add(contents)
        self.connect("clicked", self.activate_tab)
        self.connect("size-allocate", self.reveal_active)

    def activate_tab(self, *_):
        tab = self.state
        if tab:
            self.desktop.click(tab["target"])

    def reveal_active(self, *_):
        if self.state and self.state["active"]:
            area = self.get_allocation()
            self.desktop.tab_scroll.get_hadjustment().clamp_page(area.x, area.x + area.width)

    def do_draw(self, cr):
        if self.state and self.state["active"]:
            width = self.get_allocated_width()
            height = self.get_allocated_height()
            left, top, right, bottom = 0, 0, width, height
            if self.reveal < 1:
                # Start inside the marker's painted bounds. Fractional edges let Cairo
                # blend each frame smoothly as the highlight grows to fill the tab.
                x, y = self.mark.translate_coordinates(self, 0, 0)
                remaining = 1 - self.reveal
                left = x * remaining
                top = y * remaining
                right -= (width - x - self.mark.get_allocated_width()) * remaining
                bottom -= (height - y - self.mark.get_allocated_height()) * remaining
            ink = self.get_style_context().get_color(self.get_state_flags())
            cr.save()
            cr.set_source_rgba(ink.red, ink.green, ink.blue, ink.alpha * .125)
            cr.rectangle(left, top, right - left, bottom - top)
            cr.fill()
            cr.restore()
        return Gtk.Button.do_draw(self, cr)

    def set_reveal(self, animate):
        if self.reveal_tick:
            self.remove_tick_callback(self.reveal_tick)
            self.reveal_tick = 0
        self.reveal = 0.0 if animate else 1.0
        self.mark.set_opacity(.15 if animate else 1)
        if animate:
            self.reveal_start = GLib.get_monotonic_time()
            self.reveal_tick = self.add_tick_callback(self.advance_reveal)
        self.queue_draw()

    def advance_reveal(self, _widget, clock):
        elapsed = max(0, clock.get_frame_time() - self.reveal_start)
        t = min(1, elapsed / self.REVEAL_US)
        # The bar brightens first while the fill accelerates away from it and slows to rest.
        self.reveal = t * t * (3 - 2 * t)
        self.mark.set_opacity(1 - .85 * (1 - min(1, elapsed / self.MARKER_FADE_US)) ** 2)
        self.queue_draw()
        if self.reveal < 1:
            return GLib.SOURCE_CONTINUE
        self.reveal_tick = 0
        return GLib.SOURCE_REMOVE

    def update(self, tab, compact, animate, chat=False):
        limit = 16 if compact else 28
        if chat:
            limit = min(limit, max(1, tab["width"] - 3))
        mode = Pango.EllipsizeMode.END if chat else Pango.EllipsizeMode.MIDDLE
        for caption in (self.regular, self.selected):
            caption.set_ellipsize(mode)
            caption.set_max_width_chars(limit)
        if tab == self.state and not animate:
            return
        before = (self.state or {}).get("indicator")
        after = tab.get("indicator")
        if before != after:
            style = self.indicator.get_style_context()
            if before:
                style.remove_class(before["state"])
            if after:
                style.add_class(after["state"])
            self.indicator.get_accessible().set_name(after["state"] if after else "")
            self.indicator.set_text(after["frames"][0] if after else "")
        self.state = tab
        title, suffix = tab["title"], tab.get("suffix")
        escape = GLib.markup_escape_text
        if suffix and title.endswith(suffix):
            markup = escape(title[:-len(suffix)]) + '<span size="smaller">' + escape(suffix) + '</span>'
            for caption in (self.regular, self.selected):
                caption.set_markup(markup)
        else:
            for caption in (self.regular, self.selected):
                caption.set_text(title)
        self.captions.set_visible_child(self.selected if tab["active"] else self.regular)
        full = tab.get("full_title", title)
        self.set_tooltip_text(full + "\n" + tab["detail"])
        self.get_accessible().set_name(full)
        style = self.get_style_context()
        if tab["active"]:
            style.add_class("selected")
            if animate:
                self.set_reveal(True)
            self.reveal_active()
        else:
            style.remove_class("selected")
            if self.reveal_tick:
                self.set_reveal(False)
        self.get_accessible().set_description("Current tab" if tab["active"] else "")


class PalettePanel(Gtk.Box):
    """Prefer the dragged width; unlike a size request it must not force the overlay wider."""
    def __init__(self, width):
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.ideal_width = width

    def do_get_preferred_width(self):
        minimum, _ = Gtk.Box.do_get_preferred_width(self)
        return minimum, max(minimum, self.ideal_width)


def sync_pty_pixels(term, *_):
    """VTE supplies rows and columns. Also publish the cell's pixel dimensions to Crit."""
    pty = term.get_pty()
    if pty is None:
        return
    try:
        fd = pty.get_fd()
        if fd < 0:
            return
        rows, cols, width, height = struct.unpack("HHHH", fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8)))
        pixels = cols * term.get_char_width(), rows * term.get_char_height()
        if 0 < min(pixels) and max(pixels) <= 65535 and pixels != (width, height):
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, *pixels))
    except OSError:
        # The last allocation can arrive while the terminal is closing.
        pass


class TerminalSurface(Gtk.Bin):
    """Clip the PTY rows replaced by the native toolbar and its divider."""
    def __init__(self):
        super().__init__()
        self.hidden_rows = 0
        self.set_has_window(False)

    def do_get_preferred_width(self):
        return 1, 800

    def do_get_preferred_height(self):
        return 1, 500

    def do_size_allocate(self, allocation):
        self.set_allocation(allocation)
        terminal = self.get_child()
        if terminal:
            hidden = self.hidden_rows * max(1, terminal.get_char_height())
            child = Gdk.Rectangle()
            child.x, child.y = allocation.x, allocation.y - hidden
            child.width = allocation.width
            child.height = max(1, allocation.height + hidden)
            terminal.size_allocate(child)


class Desktop:
    def __init__(self):
        self.model = None
        self.success = True
        self.tab_buttons = []
        self.tab_layout = None
        self.active_tab = None
        self.palette = None
        self.pending_controls = deque()
        self.child_pid = None
        self.child_fd = None
        self.close_dialog = None
        self.indicator_timer = 0
        self.closing = False
        self.held_launch_keys = set()
        self.window = Gtk.Window(title="Crit")
        self.window.set_name("crit-window")
        self.window.set_default_size(1080, 650)
        self.window.set_size_request(300, 200)
        self.window.connect("delete-event", self.close)
        self.window.connect("key-press-event", self.window_key)
        self.window.connect("key-release-event", self.release_launch_key)
        self.window.connect("focus-out-event", lambda *_: self.held_launch_keys.clear())
        self.window.connect("destroy", lambda *_: Gtk.main_quit())
        self.window.connect("map", self.sync_tab_indicators)
        self.window.connect("unmap", self.sync_tab_indicators)
        self.window.connect_after("window-state-event", self.sync_tab_indicators)
        self.window.get_settings().connect("notify::gtk-enable-animations", self.sync_tab_indicators)

        self.bar = Gtk.Box(spacing=8)
        self.bar.set_name("toolbar")
        self.bar.connect("size-allocate", self.toolbar_resized)
        self.window.set_titlebar(self.bar)
        lights = Gtk.Box(spacing=7)
        lights.set_valign(Gtk.Align.CENTER)
        lights.set_margin_start(5)
        lights.set_margin_end(7)
        for css, tip, func in [
            ("close", "Close Crit", lambda: self.close()),
            ("minimize", "Minimize", self.window.iconify),
            ("maximize", "Toggle maximize", self.toggle_maximized)]:
            item = styled(Gtk.Button(), "light", css)
            item.set_can_focus(False)
            item.set_tooltip_text(tip)
            item.get_accessible().set_name(tip)
            item.connect("clicked", lambda _, action=func: action())
            lights.pack_start(item, False, False, 0)
        self.bar.pack_start(lights, False, False, 0)
        self.tabs = Gtk.Box()
        self.tab_scroll = Gtk.ScrolledWindow()
        self.tab_scroll.set_policy(Gtk.PolicyType.EXTERNAL, Gtk.PolicyType.NEVER)
        self.tab_scroll.set_propagate_natural_width(True)
        self.tab_scroll.add(self.tabs)
        self.tab_lane = Gtk.Box()
        self.filter_caption = label("")
        self.filter_caption.set_max_width_chars(18)
        filter_content = Gtk.Box(spacing=4)
        filter_content.pack_start(self.filter_caption, True, True, 0)
        filter_content.pack_end(Gtk.Label(label="▾"), False, False, 0)
        filter_content.show_all()
        self.chat_filter = button(filter_content, "Filter chats by device",
                                  lambda: self.click({"kind": "filter"}),
                                  "commands", "chat-filter")
        self.chat_filter.set_no_show_all(True)
        self.chat_empty = label("No live chats", "chat-empty")
        self.chat_empty.set_no_show_all(True)
        scope = Gtk.Box()
        scope.pack_start(self.chat_filter, False, False, 0)
        scope.pack_start(self.chat_empty, False, False, 0)
        self.tab_lane.pack_start(scope, False, False, 0)
        self.edges = {}
        for side in ("before", "after", "chat_overflow"):
            edge = self.target_button("", "More tabs",
                                      lambda key=side: (self.model.get(key) or {}).get("target"),
                                      "commands", "overflow")
            edge.get_child().show()
            edge.set_no_show_all(True)
            self.edges[side] = edge
        self.tab_lane.pack_start(self.edges["before"], False, False, 0)
        self.tab_lane.pack_start(self.tab_scroll, True, True, 0)
        self.tab_lane.pack_start(self.edges["after"], False, False, 0)
        self.tab_lane.pack_start(self.edges["chat_overflow"], False, False, 0)
        self.bar.pack_start(self.tab_lane, True, True, 0)
        menu = Gtk.Image.new_from_icon_name("view-more-horizontal-symbolic", Gtk.IconSize.MENU)
        self.commands = button(menu, "Command palette (Ctrl+Shift+P)",
                               lambda: self.palette_input(dict(op="open", request=0)), "commands")
        self.new_tab = self.target_button(Gtk.Image.new_from_icon_name("list-add-symbolic", Gtk.IconSize.MENU),
                                          "New tab (Ctrl+Shift+T)",
                                          lambda: self.model["actions"].get("new_tab_target"), "commands")
        tools = Gtk.Box(spacing=2)
        tools.pack_start(self.commands, False, False, 0)
        tools.pack_start(self.new_tab, False, False, 0)
        self.toolbar_mode = Gtk.Stack(hhomogeneous=False)
        self.toolbar_mode.add_named(tools, "commands")
        routing = button("Pane keys", "Return keyboard shortcuts to Crit (F12)",
                         lambda: self.palette_input(dict(op="exit_native_keys", request=0)), "commands", "routing")
        self.toolbar_mode.add_named(routing, "native")
        self.bar.pack_end(self.toolbar_mode, False, False, 0)
        self.commands.set_sensitive(False)
        self.new_tab.set_sensitive(False)

        self.overlay = Gtk.Overlay()
        self.overlay.set_margin_start(8)
        self.overlay.set_margin_end(8)
        self.overlay.set_margin_bottom(4)
        self.window.add(self.overlay)
        self.layout = TerminalSurface()
        self.layout.set_name("workspace")
        self.overlay.add(self.layout)
        self.term = Vte.Terminal()
        self.term.set_font(PROFILE["font"])
        self.term.set_colors(color(PROFILE["foreground"]), color(PROFILE["background"]), PROFILE["ansi"])
        self.term.set_bold_is_bright(PROFILE.get("bright_bold", False))
        for setting, setter in (("cursor", self.term.set_color_cursor),
                                ("cursor_text_color", self.term.set_color_cursor_foreground),
                                ("selection_background", self.term.set_color_highlight),
                                ("selection_foreground", self.term.set_color_highlight_foreground)):
            value = rgb(PROFILE.get(setting))
            if value:
                setter(color(value))
        self.term.set_scrollback_lines(0)
        self.term.set_mouse_autohide(True)
        self.layout.add(self.term)
        self.term.connect_after("notify::pty", sync_pty_pixels)
        self.term.connect_after("size-allocate", sync_pty_pixels)
        self.term.connect("char-size-changed", lambda *_: self.update_size())
        self.term.connect("child-exited", self.exited)
        self.recv, send = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        send.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, FRAME_BYTES)
        self.recv.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, FRAME_BYTES)
        self.recv.setblocking(False)
        GLib.io_add_watch(self.recv.fileno(), GLib.IO_IN, self.receive)
        self.window.show_all()
        self.tab_lane.hide()
        self.term.grab_focus()
        self.update_size()
        # VTE owns and closes the sending descriptor once it has mapped it in Crit.
        child_env = ["CRIT_DESKTOP_FD=3", "TERM_PROGRAM=vte", "COLORTERM=truecolor", "CRIT_DESKTOP_THEME=" + ("light" if LIGHT else "dark"),
                     "CRIT_DESKTOP_FG=" + PROFILE["foreground"], "CRIT_DESKTOP_BG=" + PROFILE["background"]]
        self.term.spawn_with_fds_async(Vte.PtyFlags.DEFAULT, None,
            [sys.argv[1], "__current", "--no-kitty", *sys.argv[2:]], child_env,
            [send.detach()], [3], GLib.SpawnFlags.DEFAULT, None, None, -1, None, self.spawned)

    def spawned(self, _term, pid, error, _data=None):
        if error:
            print(f"crit desktop: {error.message}", file=sys.stderr)
            self.success = False
            self.window.destroy()
        else:
            self.child_pid = pid
            try:
                self.child_fd = os.pidfd_open(pid)
            except (AttributeError, OSError):
                # VTE also supports Python and kernels without pidfds.
                pass
            if self.closing:
                self.stop_child()

    def exited(self, _term, status):
        if self.child_fd is not None:
            os.close(self.child_fd)
            self.child_fd = None
        self.child_pid = None
        self.success = status == 0 or (self.closing and os.WIFSIGNALED(status)
                                      and os.WTERMSIG(status) == signal.SIGTERM)
        if not self.success:
            # Preserve a real startup failure that would otherwise disappear with the window.
            try:
                text = self.term.get_text_format(Vte.Format.TEXT) or ""
                print(text.strip(), file=sys.stderr)
            except Exception:
                print(f"Crit exited with status {status}", file=sys.stderr)
        self.window.destroy()

    def close(self, *_):
        if self.closing:
            return True
        if self.close_dialog is not None:
            self.close_dialog.present()
            return True
        dialog = Gtk.MessageDialog(
            transient_for=self.window, modal=True, destroy_with_parent=True,
            message_type=Gtk.MessageType.QUESTION, buttons=Gtk.ButtonsType.NONE,
            text="Quit Crit?")
        dialog.format_secondary_text("Crit will stop this window’s processes and save its workspace when available.")
        dialog.add_button("Cancel", Gtk.ResponseType.CANCEL)
        dialog.add_button("Quit", Gtk.ResponseType.ACCEPT)
        dialog.set_default_response(Gtk.ResponseType.CANCEL)
        dialog.set_resizable(True)
        self.close_dialog = dialog
        dialog.connect("response", self.close_response)
        dialog.show_all()
        return True

    def close_response(self, dialog, response):
        self.close_dialog = None
        dialog.destroy()
        if response == Gtk.ResponseType.ACCEPT:
            self.closing = True
            if self.child_pid is not None:
                self.stop_child()
        else:
            (self.palette.entry if self.palette else self.term).grab_focus()

    def stop_child(self):
        # Crit handles SIGTERM through its ordinary save-and-exit path, including when
        # a dialog has focus or native key routing gives every key to an agent.
        try:
            if self.child_fd is not None:
                signal.pidfd_send_signal(self.child_fd, signal.SIGTERM)
            else:
                os.kill(self.child_pid, signal.SIGTERM)
        except ProcessLookupError:
            pass  # VTE will deliver child-exited.

    def release_launch_key(self, _window, event):
        self.held_launch_keys.discard(event.hardware_keycode)
        return False

    def window_key(self, _window, event):
        modifiers = event.state & Gtk.accelerator_get_default_mod_mask()
        control_shift = Gdk.ModifierType.CONTROL_MASK | Gdk.ModifierType.SHIFT_MASK
        key = Gdk.keyval_to_lower(event.keyval)
        if self.palette:
            if modifiers == control_shift and key == Gdk.KEY_v:
                self.palette.entry.paste_clipboard()
                return True
            return False
        # Handle toolbar shortcuts before GTK focus traversal or VTE's legacy key encoding.
        if self.model and (not self.model["modal"] or self.model["finding"]):
            if key == Gdk.KEY_f and modifiers == control_shift:
                self.term.feed_child(b"\x1b[102;6u")
                return True
            if (self.model["finding"] and key in (Gdk.KEY_Return, Gdk.KEY_KP_Enter)
                    and modifiers == Gdk.ModifierType.SHIFT_MASK):
                self.term.feed_child(b"\x1b[13;2u")
                return True
        if (key in (Gdk.KEY_Tab, Gdk.KEY_ISO_Left_Tab) and self.model and not self.model["modal"]
                and modifiers in (Gdk.ModifierType.CONTROL_MASK, control_shift)):
            self.term.feed_child(b"\x1b[1;6D" if modifiers == control_shift else b"\x1b[1;6C")
            return True
        if modifiers == control_shift and key == Gdk.KEY_p and self.commands.get_sensitive():
            self.commands.clicked()
            return True
        if modifiers == control_shift and key == Gdk.KEY_t and self.new_tab.get_sensitive():
            self.new_tab.clicked()
            return True
        if modifiers == control_shift and self.model and not self.model["modal"] and not self.model["native_keys"]:
            code = {Gdk.KEY_n: 110, Gdk.KEY_comma: 44, Gdk.KEY_less: 44,
                    Gdk.KEY_period: 46, Gdk.KEY_greater: 46}.get(key)
            if code is not None:
                # These shortcuts start processes. VTE's escape sequence
                # would turn each key repeat into a fresh press.
                if event.hardware_keycode not in self.held_launch_keys:
                    self.held_launch_keys.add(event.hardware_keycode)
                    self.term.feed_child(f"\x1b[{code};6u".encode("ascii"))
                return True
        if modifiers == control_shift and key == Gdk.KEY_v:
            self.term.paste_clipboard()
            return True
        if modifiers == Gdk.ModifierType.SHIFT_MASK and key == Gdk.KEY_Insert:
            self.term.paste_primary()
            return True
        if modifiers == control_shift and key == Gdk.KEY_c and self.term.get_has_selection():
            self.term.copy_clipboard_format(Vte.Format.TEXT)
            return True
        return False

    def toggle_maximized(self):
        if self.window.is_maximized():
            self.window.unmaximize()
        else:
            self.window.maximize()

    def cell(self):
        return max(1, self.term.get_char_width()), max(1, self.term.get_char_height())

    def update_size(self):
        self.layout.hidden_rows = self.model["strip_rows"] if self.model else 0
        self.overlay.set_margin_top(0 if self.layout.hidden_rows else 4)
        self.layout.queue_resize()
        self.overlay.queue_resize()

    def target_button(self, content, tooltip, target, *styles):
        # Overflow arrows and the new-tab button stay in place while their destination changes.
        def activate():
            current = target() if self.model else None
            if current is not None and (item.press_target is None or item.press_target == current):
                self.click(current)
        item = button(content, tooltip, activate, *styles)
        item.press_target = None
        item.connect("pressed", lambda b: setattr(b, "press_target", target() if self.model else None))
        item.connect_after("released", lambda b: setattr(b, "press_target", None))
        return item

    def click(self, target):
        if (not self.model or not self.model["strip_rows"]
                or not self.model.get("toolbar_enabled", not self.model["modal"])):
            return
        self.palette_input(dict(op="toolbar", request=0, target=target))
        self.term.grab_focus()

    def palette_input(self, message):
        # Keep edits and activation ordered if the UI thread of Crit is briefly busy.
        data = json.dumps(message, ensure_ascii=False).encode()
        if self.pending_controls:
            self.pending_controls.append(data)
        else:
            try:
                self.recv.send(data)
            except BlockingIOError:
                self.pending_controls.append(data)
                GLib.io_add_watch(self.recv.fileno(), GLib.IO_OUT, self.flush_controls)
            except OSError:
                pass

    def flush_controls(self, *_):
        try:
            while self.pending_controls:
                self.recv.send(self.pending_controls[0])
                self.pending_controls.popleft()
        except BlockingIOError:
            return True
        except OSError:
            self.pending_controls.clear()
        return False

    def receive(self, *_):
        packet = None
        try:
            while True:
                data, _, flags, _ = self.recv.recvmsg(FRAME_BYTES)
                if not data:
                    return False
                if not flags & socket.MSG_TRUNC:
                    packet = data
        except BlockingIOError:
            pass
        except OSError:
            return False
        if packet is None:
            return True
        latest = json.loads(packet)
        old_rows = self.layout.hidden_rows
        self.model = latest
        state = latest["palette"]
        if old_rows != latest["strip_rows"]:
            self.update_size()
        self.rebuild_bar()
        if self.palette and (state is None or state["request"] != self.palette.request):
            self.palette.shade.destroy()
            self.palette = None
            self.term.grab_focus()
        if state is not None:
            if self.palette is None:
                self.palette = NativePalette(self, state)
            else:
                self.palette.update(state)
            self.overlay.reorder_overlay(self.palette.shade, -1)
        return True

    def toolbar_resized(self, _, allocation):
        if self.model and self.model["strip_rows"]:
            compact = allocation.width < 850
            if self.tab_layout and compact != self.tab_layout[1]:
                self.rebuild_bar()

    def rebuild_bar(self):
        f = self.model
        scope = f["chat_filter"]
        self.toolbar_mode.set_visible_child_name("native" if f["native_keys"] else "commands")
        self.tab_lane.set_visible(bool(f["strip_rows"]))
        self.tab_lane.set_sensitive(f.get("toolbar_enabled", not f["modal"]))
        self.commands.set_sensitive(not f["modal"] and "palette" in f["actions"])
        self.new_tab.set_sensitive(not f["modal"] and "new_tab" in f["actions"])
        if not f["strip_rows"]:
            self.chat_filter.hide()
            self.chat_empty.hide()
            self.tab_layout = None
            self.active_tab = None
            if self.indicator_timer:
                self.sync_tab_indicators()
            return
        compact = self.bar.get_allocated_width() < 850
        tabs = f["tabs"]
        chats = f.get("chats", [])
        layout = (tabs, compact, f.get("before"), f.get("after"), chats, f.get("chat_overflow"), scope)
        if layout == self.tab_layout:
            return
        self.tab_layout = layout
        self.chat_filter.set_visible(scope is not None)
        self.chat_empty.set_visible(bool(scope and scope["empty"]))
        if scope:
            self.chat_filter.set_margin_start(6 if compact else 12)
            self.filter_caption.set_text(scope["label"])
            text = f'Filter chats by device: {scope["label"]}'
            self.chat_filter.set_tooltip_text(text)
            self.chat_filter.get_accessible().set_name(text)
        style = self.bar.get_style_context()
        states = [*tabs, *chats]
        active = next((tab["target"] for tab in states if tab["active"]), None)
        animate = (self.active_tab is not None and active != self.active_tab
                   and self.window.get_settings().get_property("gtk-enable-animations"))
        self.active_tab = active
        if compact:
            style.add_class("compact")
        else:
            style.remove_class("compact")
        for side, edge in self.edges.items():
            hidden = f.get(side)
            edge.set_visible(bool(hidden))
            if hidden:
                count = hidden["count"]
                if side == "chat_overflow":
                    caption = f"+{count}"
                    destination = "chats on this device" if scope and scope["filtered"] else "chats on all devices"
                    text = f"Open {destination} ({count} hidden)"
                else:
                    caption = f"‹ {count}" if side == "before" else f"{count} ›"
                    direction = "previous" if side == "before" else "next"
                    text = f"Open {direction} tab ({count} hidden)"
                edge.get_child().set_text(caption)
                edge.set_tooltip_text(text)
                edge.get_accessible().set_name(text)
        # Keep the local overflow between local tabs and chats, even when scrolling.
        after = self.edges["after"]
        after_parent = self.tabs if chats else self.tab_lane
        if after.get_parent() != after_parent:
            after.get_parent().remove(after)
            after_parent.pack_start(after, False, False, 0)
            if not chats:
                after_parent.reorder_child(after, 3)
        # A press and release on the same GTK widget must still refer to the same
        # job, even if a peer update inserts a tab between those two GTK events.
        previous = self.tab_buttons
        buttons = {tuple(sorted(tab.state["target"].items())): tab for tab in previous}
        self.tab_buttons = []
        spread = bool(f.get("before") or f.get("after"))
        for index, state in enumerate(states):
            tab = buttons.pop(tuple(sorted(state["target"].items())), None)
            if tab is None:
                tab = WorkspaceTab(self)
                self.tabs.pack_start(tab, spread, True, 0)
                tab.show_all()
            self.tab_buttons.append(tab)
            self.tabs.set_child_packing(tab, spread, True, 0, Gtk.PackType.START)
            chat = index >= len(tabs)
            tab.update(state, compact, animate and state["active"], chat)
        for old in buttons.values():
            old.destroy()
        if previous != self.tab_buttons:
            for index, tab in enumerate(self.tab_buttons):
                self.tabs.reorder_child(tab, index)
        if chats:
            self.tabs.reorder_child(after, len(tabs))
        self.sync_tab_indicators()

    def sync_tab_indicators(self, *_):
        if self.indicator_timer:
            GLib.source_remove(self.indicator_timer)
            self.indicator_timer = 0
        if not self.model or not self.model["strip_rows"]:
            return False
        gdk_window = self.window.get_window()
        if (not self.window.get_mapped() or not gdk_window or
                gdk_window.get_state() & (Gdk.WindowState.ICONIFIED | Gdk.WindowState.WITHDRAWN)):
            return False
        motion = self.window.get_settings().get_property("gtk-enable-animations")
        now = GLib.get_monotonic_time() // 1000
        delay = None
        for tab in self.tab_buttons:
            if not motion and tab.reveal_tick:
                tab.set_reveal(False)
            mark = tab.state.get("indicator") if tab.state else None
            if not mark or not mark["step_ms"]:
                continue
            step = mark["step_ms"]
            frames = mark["frames"]
            glyph = frames[(now // step) % len(frames)] if motion else frames[0]
            if glyph != tab.indicator.get_text():
                tab.indicator.set_text(glyph)
            if motion:
                remaining = step - now % step
                delay = remaining if delay is None else min(delay, remaining)
        if delay is not None:
            self.indicator_timer = GLib.timeout_add(delay, self.advance_tab_indicators)
        return False

    def advance_tab_indicators(self):
        self.indicator_timer = 0
        self.sync_tab_indicators()
        return GLib.SOURCE_REMOVE


if __name__ == "__main__":
    GLib.set_prgname("crit")
    GLib.set_application_name("Crit")
    if not Gtk.init_check()[0]:
        sys.exit("crit desktop needs a graphical Linux display (Wayland or X11)")
    provider = Gtk.CssProvider()
    LIGHT = light_desktop()
    PROFILE = terminal_profile()
    bg, fg = PROFILE["background"], PROFILE["foreground"]
    terminal_css = f"""
#crit-window, #workspace, #toolbar, #crit-window decoration {{ background-color: {bg}; }}
#toolbar {{ box-shadow: inset 0 -1px alpha({fg}, .23); }}
button.commands, button.tab {{ color: alpha({fg}, .80); }}
.chat-empty {{ color: alpha({fg}, .65); }}
button.commands:hover, button.tab:hover {{ color: {fg}; background-color: alpha({fg}, .05); }}
button.tab.selected {{ color: {fg}; background-color: transparent; }}
button.tab .tab-mark {{ background-color: transparent; }}
button.tab.selected .tab-mark {{ background-color: alpha({fg}, .8); }}
button.commands:disabled, button.tab:disabled {{ color: alpha({fg}, .45); }}
#crit-window decoration {{ border: 1px solid alpha({fg}, .16); }}
"""
    provider.load_from_data(CSS + palette_css(bg, fg, os.environ.get("CRIT_DESKTOP_THEME"),
                                              bool(os.environ.get("NO_COLOR"))) + terminal_css.encode())
    Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
    app = Desktop()
    Gtk.main()
    sys.exit(0 if app.success else 1)
