import os
from pathlib import Path
import runpy
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import desktop
from desktop import Gdk, Gtk, Pango


class TerminalProfileTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.config = Path(directory.name)
        self.enterContext(patch.dict(os.environ, {"HOME": directory.name, "XDG_CONFIG_HOME": directory.name}, clear=True))

    def write(self, name, content):
        path = self.config / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(content)

    @patch("desktop.socket.gethostname", return_value="host")
    def test_kitty_includes_and_runtime_overrides(self, _):
        self.write("kitty/kitty.conf", "foreground #ffffff\nglobinclude themes/*.conf\ncolor42 #123456\n")
        self.write("kitty/themes/custom.conf", "include ../kitty.conf\nbackground #234567\ncolor1 #dc0859\n")
        os.environ.update(KITTY_WINDOW_ID="4", KITTY_LISTEN_ON="unix:@kitty")
        with patch("desktop.subprocess.run") as run:
            run.return_value.stdout = "foreground #cccccc\n"
            profile = desktop.terminal_profile()
        self.assertEqual((profile["background"], profile["foreground"]), ("#234567", "#cccccc"))
        self.assertEqual(profile["ansi"][1], desktop.color("#dc0859"))
        self.assertEqual(profile["ansi"][42], desktop.color("#123456"))
        self.assertEqual(len(profile["ansi"]), 256)

    @patch("desktop.socket.gethostname", return_value="workbox")
    def test_workbox_uses_renderer_profile_with_imports(self, _):
        self.write("kitty/kitty.conf", "background #ee0000\n")
        self.write("crit/alacritty.toml", '[general]\nimport = ["base.toml"]\n[colors.bright]\nblue = "#103080"\n')
        self.write("crit/base.toml", '[colors.primary]\nbackground = "#234567"\n'
                   '[colors.selection]\nbackground = "#334455"\n[font]\nsize = 13\nnormal = {family="Work Mono"}\n')
        profile = desktop.terminal_profile()
        self.assertEqual(profile["background"], "#234567")
        self.assertEqual(profile["ansi"][12], desktop.color("#103080"))
        self.assertEqual(profile["selection_background"], "#334455")
        self.assertEqual(profile["font"].to_string(), "Work Mono 13")

    @patch("desktop.socket.gethostname", return_value="host")
    def test_chrome_theme_and_invalid_values_leave_a_usable_terminal(self, _):
        os.environ["CRIT_DESKTOP_THEME"] = "light"
        self.write("kitty/kitty.conf", "background invalid\nfont_size nan\ncolor11 nonsense\n")
        profile = desktop.terminal_profile()
        self.assertEqual(profile["background"], "#000000")
        self.assertEqual(profile["font"].get_size(), 11 * desktop.Pango.SCALE)
        self.assertEqual(profile["ansi"][11], desktop.color("#fffd00"))


@unittest.skipUnless(Gtk.init_check()[0], "requires a GTK display")
class NativePaletteTest(unittest.TestCase):
    def open(self, no_color):
        # The launcher embeds both Python files in the same namespace.
        renderer = runpy.run_path(str(Path(desktop.__file__).with_name("desktop_palette.py")),
                                  init_globals=vars(desktop))
        provider = Gtk.CssProvider()
        provider.load_from_data(renderer["palette_css"]("#faf4ea", "#231f20", None, no_color))
        screen = Gdk.Screen.get_default()
        Gtk.StyleContext.add_provider_for_screen(screen, provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
        self.addCleanup(Gtk.StyleContext.remove_provider_for_screen, screen, provider)
        window = Gtk.OffscreenWindow()
        self.addCleanup(window.destroy)
        self.overlay = Gtk.Overlay()
        self.overlay.add(Gtk.DrawingArea())
        window.add(self.overlay)
        window.show_all()
        names = [f"{i}: " + "An unusually long command " * 8 for i in range(24)]
        return renderer["NativePalette"](SimpleNamespace(overlay=self.overlay), {
            "request": 1, "revision": 0, "query": "", "selected": len(names) - 1, "matches": names,
        })

    def allocate(self, width, height):
        rect = Gdk.Rectangle()
        rect.width, rect.height = width, height
        self.overlay.size_allocate(rect)

    def test_resize_keeps_long_results_and_footer_inside_the_view(self):
        palette = self.open(False)
        self.allocate(650, 450)
        wide = palette.panel.get_allocated_width()
        self.allocate(284, 170)
        self.assertLess(palette.panel.get_allocated_width(), wide)
        for widget in (palette.panel, palette.entry, palette.scroll, palette.run):
            x, y = widget.translate_coordinates(self.overlay, 0, 0)
            self.assertGreaterEqual(x, 0)
            self.assertGreaterEqual(y, 0)
            self.assertLessEqual(x + widget.get_allocated_width(), 284)
            self.assertLessEqual(y + widget.get_allocated_height(), 170)
        self.assertGreater(palette.rows.get_allocated_height(), palette.scroll.get_allocated_height())
        selected = palette.rows.get_selected_row().get_allocation()
        scroll = palette.scroll.get_vadjustment()
        self.assertLessEqual(scroll.get_value(), selected.y)
        self.assertGreaterEqual(scroll.get_value() + scroll.get_page_size(), selected.y + selected.height)

    def test_no_color_keeps_the_selected_marker_without_a_row_tint(self):
        palette = self.open(True)
        self.allocate(500, 320)
        row = palette.rows.get_selected_row()
        caption = row.get_child()
        def style(widget, prop):
            return widget.get_style_context().get_property(prop, widget.get_state_flags())
        self.assertEqual(style(row, "background-color"), desktop.color("#faf4ea"))
        self.assertEqual(style(row, "border-left-color"), desktop.color("#231f20"))
        self.assertGreater(style(row, "border-left-width"), 0)
        self.assertEqual(style(caption, "font-weight"), Pango.Weight.BOLD)


class TabAnimationTest(unittest.TestCase):
    @patch("desktop.GLib.timeout_add", return_value=17)
    @patch("desktop.GLib.source_remove")
    @patch("desktop.GLib.get_monotonic_time", return_value=140_000)
    def test_background_activity_obeys_motion_setting_and_sleeps_when_idle(self, _clock, remove, schedule):
        ui = object.__new__(desktop.Desktop)
        ui.window = Mock()
        ui.window.is_active.return_value = False
        ui.window.get_mapped.return_value = True
        ui.window.get_window.return_value.get_state.return_value = 0
        motion = ui.window.get_settings.return_value.get_property
        motion.return_value = True
        ui.model = {"strip_rows": 2}
        ui.indicator_timer = 0
        tab = Mock()
        tab.reveal_tick = 0
        tab.state = {"indicator": {"frames": ["a", "b"], "step_ms": 125}}
        ui.tab_buttons = [tab]

        ui.sync_tab_indicators()
        tab.indicator.set_text.assert_called_with("b")
        schedule.assert_called_once_with(110, ui.advance_tab_indicators)
        self.assertEqual(ui.indicator_timer, 17)

        motion.return_value = False
        ui.sync_tab_indicators()
        tab.indicator.set_text.assert_called_with("a")
        remove.assert_called_once_with(17)
        self.assertEqual(ui.indicator_timer, 0)
        motion.return_value = True
        tab.state = {}
        ui.sync_tab_indicators()
        self.assertEqual(schedule.call_count, 1)


if __name__ == "__main__":
    unittest.main()
