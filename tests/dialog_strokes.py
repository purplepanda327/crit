"""Measure the four edges of a real Crit dialog in the Linux desktop terminal."""
from itertools import groupby
import os
from pathlib import Path
import signal
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "integrations"))
from desktop import GLib, Gtk, Pango, Vte, sync_pty_pixels


def wait_for(check, message):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        while Gtk.events_pending():
            Gtk.main_iteration_do(False)
        result = check()
        if result:
            return result
        time.sleep(0.02)
    raise AssertionError(message)


def runs(positions):
    """Group consecutive pixel coordinates into strokes."""
    return [[value for _, value in group]
            for _, group in groupby(enumerate(positions), key=lambda item: item[1] - item[0])]


def stroke_widths(pixbuf):
    channels, stride = pixbuf.get_n_channels(), pixbuf.get_rowstride()
    width, height = pixbuf.get_width(), pixbuf.get_height()
    data = pixbuf.get_pixels()
    # A black/white terminal palette gives Crit's border an RGB value of 89.
    ink = bytes((89, 89, 89)) + (b"\xff" if channels == 4 else b"")

    def row(y):
        return data[y * stride:y * stride + width * channels]

    start = (width // 2 - 12) * channels
    caps = runs(y for y in range(height) if row(y)[start:start + 24 * channels] == ink * 24)
    if len(caps) != 2:
        return None
    middle = row((caps[0][-1] + caps[1][0]) // 2)
    sides = runs(x for x in range(width) if middle[x * channels:(x + 1) * channels] == ink)
    if len(sides) >= 2:
        return tuple(map(len, (caps[0], caps[1], sides[0], sides[-1])))
    return None


def font_sizes(term):
    # Fontconfig and DPI can change the point sizes for a given pixel grid.
    found = {}
    for size in range(7, 25):
        font = Pango.FontDescription(f"DejaVu Sans Mono {size}")
        term.set_font(font)
        width, height = term.get_char_width(), term.get_char_height()
        if width >= 7 and height == 2 * width:
            kind = "whole quarter" if width % 4 == 0 else ("round up" if width % 8 < 4 else "round down")
            found.setdefault(kind, font)
    assert "whole quarter" in found and len(found) >= 2, f"Needed whole and fractional cell widths, found {found}"
    return found.values()


def check_dialog(binary, font):
    with tempfile.TemporaryDirectory(prefix="crit-dialog-pixels-") as root:
        window, term = Gtk.OffscreenWindow(), Vte.Terminal()
        term.connect_after("notify::pty", sync_pty_pixels)
        term.connect_after("size-allocate", sync_pty_pixels)
        term.set_font(font)
        window.add(term)
        window.show_all()
        width, height = term.get_char_width(), term.get_char_height()
        term.set_size(62, 16)
        term.set_size_request(62 * width + 2, 16 * height + 2)
        # Even a shell-only profile checks installed agents on launch.
        tools = Path(root) / "bin"
        tools.mkdir()
        (tools / "git").symlink_to("/usr/bin/git")
        env = dict(HOME=root, PATH=str(tools), SHELL="/bin/sh", PS1="ready> ",
                   TERM="xterm-256color", LANG="C.UTF-8", CRIT_NO_SELF_UPDATE="1",
                   CRIT_SANDBOX=root + "/sandbox", XDG_RUNTIME_DIR=root,
                   XDG_CONFIG_HOME=root + "/config", XDG_CACHE_HOME=root + "/cache",
                   XDG_DATA_HOME=root + "/data", XDG_STATE_HOME=root + "/state",
                   CRIT_DESKTOP_BG="#000000", CRIT_DESKTOP_FG="#ffffff")
        cmd = ["/usr/bin/env", "-i", *(f"{k}={v}" for k, v in env.items()), binary,
               "--no-persist", "--no-kitty", "--fresh", "--repo", root, "--agent", "shell"]
        child, exited = [], []
        term.connect("child-exited", lambda _, status: exited.append(status))
        term.spawn_with_fds_async(Vte.PtyFlags.DEFAULT, root, cmd, None, [], [], GLib.SpawnFlags.DEFAULT,
                                  None, None, -1, None, lambda _term, pid, error, *_: child.append((pid, error)))
        try:
            _, error = wait_for(lambda: child and child[0], "Crit did not start")
            assert not error, error

            def shown(text):
                if hasattr(term, "get_text_format"):
                    contents = term.get_text_format(Vte.Format.TEXT)
                else:
                    contents = term.get_text()[0]
                return text in (contents or "")

            wait_for(lambda: shown("ready>"), "The shell did not open")
            term.feed_child(b"\x1b[116;6u")  # Ctrl+Shift+T opens New tab.
            wait_for(lambda: shown("New tab"), "The picker did not open")
            widths = wait_for(lambda: stroke_widths(window.get_pixbuf()), "No complete dialog outline")
            print(f"{width}×{height} cell, top/bottom/left/right {widths}", flush=True)
            assert len(set(widths)) == 1, (width, height, widths)
        finally:
            if child and child[0][0] > 0 and not exited:
                os.kill(child[0][0], signal.SIGTERM)
                wait_for(lambda: exited, "Crit did not exit")
            window.destroy()


if __name__ == "__main__":
    window, terminal = Gtk.OffscreenWindow(), Vte.Terminal()
    window.add(terminal)
    window.show_all()
    fonts = list(font_sizes(terminal))
    window.destroy()
    for font in fonts:
        check_dialog(str(Path(sys.argv[1]).resolve()), font)
