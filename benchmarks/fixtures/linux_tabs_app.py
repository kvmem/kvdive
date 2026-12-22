#!/usr/bin/env python3
"""Deterministic GTK3 5-Tab Workspace fixture for multi-tab closing & barge-in tests.

Each tab exposes a real AT-SPI2 TabItem + Close button and persists exact
remaining tabs and close timestamps to `--state <path.json>`.
"""
import argparse
import json
from pathlib import Path
import time
import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--state", required=True)
    ap.add_argument("--tabs", type=int, default=5)
    args = ap.parse_args()
    state_path = Path(args.state)

    win = Gtk.Window(title="Workspace Tabs")
    win.set_default_size(960, 480)
    win.move(80, 60)
    win.connect("destroy", Gtk.main_quit)

    notebook = Gtk.Notebook()
    notebook.set_scrollable(True)
    win.add(notebook)

    tab_names = [f"Tab {i}" for i in range(1, args.tabs + 1)]
    closed_events = []

    def persist() -> None:
        remaining = []
        for idx in range(notebook.get_n_pages()):
            page = notebook.get_nth_page(idx)
            remaining.append(getattr(page, "_tab_name", f"Tab {idx + 1}"))
        cur_idx = notebook.get_current_page()
        cur_name = remaining[cur_idx] if 0 <= cur_idx < len(remaining) else ""
        if cur_name:
            win.set_title(f"{cur_name} - Workspace Tabs")
        payload = {
            "remaining": remaining,
            "current": cur_name,
            "closed_events": closed_events,
            "updated_at": time.time(),
        }
        state_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")

    def add_tab(name: str) -> None:
        page = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        page._tab_name = name
        page.set_margin_top(20)
        page.set_margin_start(20)
        lbl = Gtk.Label(label=f"Content of {name}")
        close_in_page = Gtk.Button(label=f"Close {name}")
        close_in_page.get_accessible().set_name(f"Close {name}")
        page.pack_start(lbl, False, False, 0)
        page.pack_start(close_in_page, False, False, 0)

        tab_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        tab_lbl = Gtk.Label(label=name)
        close_btn = Gtk.Button(label="×")
        close_btn.set_relief(Gtk.ReliefStyle.NONE)
        close_btn.get_accessible().set_name(f"Close {name}")
        tab_hdr.pack_start(tab_lbl, False, False, 0)
        tab_hdr.pack_start(close_btn, False, False, 0)
        tab_hdr.show_all()

        def do_close(_w, target_page=page, target_name=name):
            pnum = notebook.page_num(target_page)
            if pnum >= 0:
                notebook.remove_page(pnum)
                closed_events.append({"tab": target_name, "at": time.time()})
                persist()

        close_btn.connect("clicked", do_close)
        close_in_page.connect("clicked", do_close)
        notebook.append_page(page, tab_hdr)

    for nm in tab_names:
        add_tab(nm)

    def on_key(_w, ev):
        if (ev.state & Gdk.ModifierType.CONTROL_MASK) and ev.keyval in (Gdk.KEY_w, Gdk.KEY_W):
            cur_idx = notebook.get_current_page()
            if cur_idx >= 0:
                page = notebook.get_nth_page(cur_idx)
                tname = getattr(page, "_tab_name", f"Tab {cur_idx + 1}")
                notebook.remove_page(cur_idx)
                closed_events.append({"tab": tname, "at": time.time()})
                persist()
                return True
        return False

    win.connect("key-press-event", on_key)
    notebook.connect("switch-page", lambda _nb, _p, _idx: persist())
    win.show_all()
    notebook.set_current_page(0)
    persist()
    Gtk.main()


if __name__ == "__main__":
    main()
