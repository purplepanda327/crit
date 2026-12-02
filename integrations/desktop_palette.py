"""Native view for Crit's command palette; the child owns filtering, selection and execution."""

PALETTE_CSS = b"""
#palette-shade { background-color: rgba(12,10,13,.28); }
#palette-panel { background-color: #323034; border: 1px solid #615b63;
  border-radius: 13px; padding: 8px; box-shadow: 0 12px 32px rgba(0,0,0,.35); }
#palette-panel entry { background: transparent; border: 0; border-radius: 0;
  color: #eee9ee; padding: 7px 9px; box-shadow: none; font-size: 15px; }
#palette-list { background: transparent; color: #e3dfe5; }
#palette-list row { min-height: 29px; padding: 0 10px; border-radius: 6px; }
#palette-list row:selected { background: #58515b; color: #fff; }
#palette-list row:hover { background: #49434c; }
#palette-divider { background: #514b53; min-height: 1px; margin: 4px 1px; }
#palette-empty { color: #bbb4bf; padding: 12px; }
#palette-grip { color: #958b98; font-size: 10px; }
"""
PALETTE_LIGHT_CSS = b"""
#palette-shade { background-color: rgba(60,57,63,.15); }
#palette-panel { background-color: #faf9fa; border-color: #c5c1c7; }
#palette-panel entry, #palette-list { color: #302d33; }
#palette-list row:selected { background-color: #dedbe1; color: #241f27; }
#palette-list row:hover { background-color: #e8e5ea; }
#palette-divider { background-color: #dbd8dd; }
#palette-empty { color: #65616a; }
#palette-grip { color: #807684; }
"""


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
        self.shade.add(wrapper)
        self.panel = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.panel.set_name("palette-panel")
        wrapper.add(self.panel)
        self.entry = Gtk.Entry()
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
        self.scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        self.panel.pack_start(self.scroll, True, True, 0)
        self.rows = Gtk.ListBox()
        self.rows.set_name("palette-list")
        self.rows.set_can_focus(False)
        self.rows.set_activate_on_single_click(True)
        self.rows.connect("row-activated", self.clicked)
        self.scroll.add(self.rows)
        self.empty = label("No matching commands")
        self.empty.set_name("palette-empty")
        self.panel.pack_start(self.empty, False, False, 0)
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
        self.entry.grab_focus()

    def resize(self, _widget, area):
        if area.width <= 1 or area.height <= 1:
            return
        wanted_width, wanted_height = getattr(self.desktop, "palette_size", (500, 320))
        width = min(wanted_width, max(1, area.width - 36))
        if self.panel.get_size_request().width != width:
            self.panel.set_size_request(width, -1)
        height = min(len(self.names or []) * 30 + 2, wanted_height, max(1, area.height - 100))
        if self.scroll.get_min_content_height() != height:
            self.scroll.set_min_content_height(height)

    def adjust_size(self, width, height, original, dx, dy):
        area = self.desktop.overlay.get_allocation()
        max_width, max_height = max(1, area.width - 36), max(1, area.height - 100)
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
            self.resize(self.shade, self.desktop.overlay.get_allocation())
        selected = self.rows.get_row_at_index(state["selected"])
        if selected is not None:
            self.rows.select_row(selected)
            # List layout is updated after this callback when the filter changed.
            GLib.idle_add(self.reveal, selected)
        self.syncing = False

    def reveal(self, row):
        if row.get_parent() == self.rows and self.rows.get_selected_row() == row:
            area = row.get_allocation()
            self.scroll.get_vadjustment().clamp_page(area.y, area.y + area.height)
        return False
