"""Native view for Crit's command palette; the child owns filtering, selection and execution."""

PALETTE_CSS = b"""
#palette-shade { background-color: rgba(0,0,0,.18); }
#palette-panel { color: @picker_fg; background: @picker_surface;
  border: 1px solid @picker_rule; border-radius: 12px; padding: 12px 16px; }
#palette-panel.compact { padding: 4px 8px; }
#palette-heading { font-weight: bold; margin-bottom: 4px; }
#palette-panel entry { background: transparent; border: 0; border-radius: 0; min-height: 24px;
  color: @picker_fg; caret-color: @picker_fg; padding: 2px 0; box-shadow: none; }
#palette-panel entry image { color: @picker_secondary; }
#palette-list { background: transparent; color: @picker_fg; }
#palette-list row { background: transparent; min-height: 28px; padding: 0 10px;
  border-radius: 0; border: 0; border-left: 3px solid transparent; transition: none; }
#palette-list row:hover { background: @picker_hover; }
#palette-list row:selected { background: @picker_selected; border-left-color: @picker_fg; }
#palette-list row label { color: @picker_fg; }
#palette-list row:selected label { font-weight: bold; }
#palette-divider { background: @picker_rule; min-height: 1px; margin: 4px 0; }
#palette-empty { color: @picker_secondary; padding: 5px 0; }
#palette-footer { color: @picker_secondary; margin-top: 5px; }
#palette-footer button { color: @picker_secondary; min-height: 20px; min-width: 0; padding: 1px 3px;
  background: transparent; border: 0; box-shadow: none; text-shadow: none; }
#palette-footer button.accept { color: @picker_fg; }
#palette-footer button:disabled { color: @picker_secondary; }
#palette-footer button:hover { background: @picker_hover; }
#palette-grip { color: @picker_secondary; font-size: 10px; }
"""


def palette_css(bg, fg, theme, no_color):
    # Match the PTY's actual colors unless the user explicitly requests the opposite chrome.
    if theme in ("light", "dark"):
        def luminance(rgb):
            return sum(weight * int(rgb[i:i + 2], 16) for i, weight in ((1, .213), (3, .715), (5, .072)))
        if (luminance(bg) > luminance(fg)) != (theme == "light"):
            bg, fg = fg, bg
    def wash(weight):
        return bg if no_color else f"mix({bg}, {fg}, {weight})"
    return f"""
@define-color picker_fg {fg};
@define-color picker_surface {wash(.063)};
@define-color picker_selected {wash(.18)};
@define-color picker_hover {wash(.11)};
@define-color picker_secondary mix({bg}, {fg}, .70);
@define-color picker_rule mix({bg}, {fg}, .35);
""".encode() + PALETTE_CSS


class NativePalette:
    def __init__(self, desktop, state):
        self.desktop = desktop
        self.request = state["request"]
        self.revision = state["revision"]
        self.syncing = False
        self.names = None
        self.rendered_query = None
        self.drag = None
        self.shade = Gtk.EventBox()
        self.shade.set_name("palette-shade")
        self.shade.set_hexpand(True)
        self.shade.set_vexpand(True)
        self.shade.connect("button-press-event", self.outside)
        wrapper = Gtk.Overlay()
        wrapper.set_halign(Gtk.Align.CENTER)
        wrapper.set_valign(Gtk.Align.CENTER)
        wrapper.set_margin_top(4)
        wrapper.set_margin_bottom(4)
        wrapper.set_margin_start(12)
        wrapper.set_margin_end(12)
        self.shade.add(wrapper)
        self.panel = PalettePanel(getattr(desktop, "palette_size", (500, 320))[0])
        self.panel.set_name("palette-panel")
        self.panel.get_accessible().set_role(Atk.Role.DIALOG)
        self.panel.get_accessible().set_name("Command palette")
        wrapper.add(self.panel)
        heading = label("Command palette")
        heading.set_name("palette-heading")
        heading.get_accessible().set_role(Atk.Role.HEADING)
        self.panel.pack_start(heading, False, False, 0)
        self.entry = Gtk.Entry()
        self.entry.set_width_chars(1)
        self.entry.set_placeholder_text("Search commands…")
        self.entry.set_icon_from_icon_name(Gtk.EntryIconPosition.PRIMARY, "system-search-symbolic")
        self.entry.get_accessible().set_name("Search commands")
        self.entry.set_max_length(256)
        self.entry.connect("changed", self.edited)
        self.entry.connect("key-press-event", self.key)
        self.entry.connect("activate", lambda *_: self.activate())
        self.panel.pack_start(self.entry, False, False, 0)
        divider = Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL)
        divider.set_name("palette-divider")
        self.panel.pack_start(divider, False, False, 0)
        self.scroll = Gtk.ScrolledWindow()
        self.scroll.set_policy(Gtk.PolicyType.EXTERNAL, Gtk.PolicyType.AUTOMATIC)
        self.scroll.set_propagate_natural_height(True)
        self.panel.pack_start(self.scroll, True, True, 0)
        self.rows = Gtk.ListBox()
        self.rows.set_name("palette-list")
        self.rows.get_accessible().set_name("Matching commands")
        self.rows.set_can_focus(False)
        self.rows.set_activate_on_single_click(True)
        self.rows.connect("row-activated", self.clicked)
        self.scroll.add(self.rows)
        self.scroll.get_vadjustment().connect("changed", self.reveal)
        self.empty = label("No matching commands")
        self.empty.set_name("palette-empty")
        self.panel.pack_start(self.empty, False, False, 0)
        footer = Gtk.Box(spacing=6)
        footer.set_name("palette-footer")
        footer.pack_start(label("↑↓ choose"), True, True, 0)
        self.run = button(label("Enter run"), "Run selected command", self.activate, "accept")
        back = button(label("Esc close"), "Close command palette", lambda: self.send("cancel"))
        for action in (self.run, back):
            action.set_focus_on_click(False)
            footer.pack_start(action, False, False, 0)
        self.panel.pack_end(footer, False, False, 0)
        grip = Gtk.EventBox()
        grip.set_visible_window(False)
        grip.set_above_child(True)
        grip.set_halign(Gtk.Align.END)
        grip.set_valign(Gtk.Align.END)
        grip.set_size_request(17, 15)
        grip.set_tooltip_text("Resize command palette · Alt+Shift+arrows")
        grip.get_accessible().set_name("Resize command palette")
        mark = Gtk.Label(label="◢")
        mark.set_name("palette-grip")
        grip.add(mark)
        grip.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK |
                        Gdk.EventMask.BUTTON1_MOTION_MASK | Gdk.EventMask.ENTER_NOTIFY_MASK)
        grip.connect("enter-notify-event", self.grip_enter)
        grip.connect("button-press-event", self.begin_drag)
        grip.connect("motion-notify-event", self.drag_motion)
        grip.connect("button-release-event", self.end_drag)
        grip.connect("grab-broken-event", self.end_drag)
        wrapper.add_overlay(grip)
        desktop.overlay.add_overlay(self.shade)
        allocation_handler = desktop.overlay.connect("size-allocate", self.resize)
        self.shade.connect("destroy", lambda *_: desktop.overlay.disconnect(allocation_handler))
        self.shade.show_all()
        self.update(state)
        self.resize(self.shade, desktop.overlay.get_allocation())
        self.entry.grab_focus()

    def resize(self, _widget, area):
        if area.width <= 1 or area.height <= 1:
            return
        wanted_width, wanted_height = getattr(self.desktop, "palette_size", (500, 320))
        width = min(wanted_width, max(1, area.width - 24))
        style = self.panel.get_style_context()
        if area.height < 220 or width < 340:
            style.add_class("compact")
        else:
            style.remove_class("compact")
        if self.panel.ideal_width != wanted_width:
            self.panel.ideal_width = wanted_width
            self.panel.queue_resize()
        if self.scroll.get_max_content_height() != wanted_height:
            self.scroll.set_max_content_height(wanted_height)

    def adjust_size(self, width, height, original, dx, dy):
        area = self.desktop.overlay.get_allocation()
        chrome = self.panel.get_allocated_height() - self.scroll.get_allocated_height()
        max_width, max_height = max(1, area.width - 24), max(1, area.height - chrome - 8)
        self.desktop.palette_size = (
            min(max_width, max(260, round(width + dx))) if dx else original[0],
            min(max_height, max(60, round(height + dy))) if dy else original[1],
        )
        self.resize(self.shade, area)

    def size_at_grab(self):
        return (self.panel.get_allocated_width(), self.scroll.get_allocated_height(),
                getattr(self.desktop, "palette_size", (500, 320)))

    def grip_enter(self, widget, event):
        cursor = Gdk.Cursor.new_from_name(widget.get_display(), "se-resize")
        event.window.set_cursor(cursor)
        return False

    def begin_drag(self, _grip, event):
        if event.button != 1:
            return False
        self.drag = (event.x_root, event.y_root, *self.size_at_grab())
        self.entry.grab_focus()
        return True

    def drag_motion(self, _grip, event):
        if self.drag is None:
            return False
        x, y, width, height, original = self.drag
        # Both edges move as the panel stays centered over the terminal.
        self.adjust_size(width, height, original, 2 * (event.x_root - x), 2 * (event.y_root - y))
        return True

    def end_drag(self, _grip, _event):
        self.drag = None
        return False

    def send(self, op, **values):
        self.desktop.palette_input(dict(request=self.request, op=op, **values))

    def edited(self, *_):
        if self.syncing:
            return
        raw = self.entry.get_text()
        query = ''.join(c for c in raw if ord(c) >= 32 and not (127 <= ord(c) <= 159))
        query = query.encode("utf-8")[:256].decode("utf-8", errors="ignore")
        if raw != query:
            self.syncing = True
            self.entry.set_text(query)
            self.entry.set_position(-1)
            self.syncing = False
        self.revision += 1
        self.send("edit", revision=self.revision, query=query)

    def key(self, _entry, event):
        key = event.keyval
        mods = event.state & Gtk.accelerator_get_default_mod_mask()
        ctrl, shift = Gdk.ModifierType.CONTROL_MASK, Gdk.ModifierType.SHIFT_MASK
        if mods == Gdk.ModifierType.MOD1_MASK | shift and key in (
                Gdk.KEY_Left, Gdk.KEY_Right, Gdk.KEY_Up, Gdk.KEY_Down):
            dx = 32 * ((key == Gdk.KEY_Right) - (key == Gdk.KEY_Left))
            dy = 30 * ((key == Gdk.KEY_Down) - (key == Gdk.KEY_Up))
            self.adjust_size(*self.size_at_grab(), dx, dy)
        elif key == Gdk.KEY_Escape or (mods == ctrl | shift and Gdk.keyval_to_lower(key) == Gdk.KEY_p):
            self.send("cancel")
        elif key == Gdk.KEY_F1:
            self.send("ask")
        elif key == Gdk.KEY_F12:
            self.send("native_keys")
        elif key in (Gdk.KEY_Up, Gdk.KEY_ISO_Left_Tab) or (key == Gdk.KEY_Tab and mods == shift):
            self.send("previous")
        elif key in (Gdk.KEY_Down, Gdk.KEY_Tab):
            self.send("next")
        elif key in (Gdk.KEY_Home, Gdk.KEY_End) and mods == 0:
            self.send("first" if key == Gdk.KEY_Home else "last")
        elif key == Gdk.KEY_u and mods == ctrl:
            self.entry.set_text("")
        else:
            return False
        return True

    def activate(self):
        self.send("activate", query=self.entry.get_text(), label=None)

    def clicked(self, _rows, row):
        if self.rendered_query == self.entry.get_text():
            self.send("activate", query=self.rendered_query, label=row.command)

    def outside(self, _widget, event):
        # Child pointer events bubble with coordinates relative to the event window.
        # Translate to the shade before deciding whether the backdrop was clicked.
        x, y = self.shade.get_window().get_origin()[-2:]
        left, top = self.panel.translate_coordinates(self.shade, 0, 0)
        if not (left <= event.x_root - x < left + self.panel.get_allocated_width()
                and top <= event.y_root - y < top + self.panel.get_allocated_height()):
            self.send("cancel")
            return True
        return False

    def update(self, state):
        if state["revision"] < self.revision:
            return
        self.revision = state["revision"]
        self.rendered_query = state["query"]
        self.syncing = True
        if self.entry.get_text() != self.rendered_query:
            self.entry.set_text(self.rendered_query)
            self.entry.set_position(-1)
        if self.names != state["matches"]:
            self.names = state["matches"]
            clear(self.rows)
            for name in self.names:
                row = Gtk.ListBoxRow()
                row.set_can_focus(False)
                row.command = name
                row.add(label(name))
                self.rows.add(row)
            self.rows.show_all()
            self.scroll.set_visible(bool(self.names))
            self.empty.set_visible(not self.names)
            self.run.set_sensitive(bool(self.names))
        selected = self.rows.get_row_at_index(state["selected"])
        if selected is not None and selected != self.rows.get_selected_row():
            self.rows.select_row(selected)
            # List layout is updated after this callback when the filter changed.
            GLib.idle_add(self.reveal)
        self.syncing = False

    def reveal(self, *_):
        row = self.rows.get_selected_row()
        if row is not None:
            area = row.get_allocation()
            self.scroll.get_vadjustment().clamp_page(area.y, area.y + area.height)
        return False
