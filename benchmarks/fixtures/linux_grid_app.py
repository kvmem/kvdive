#!/usr/bin/env python3
"""Deterministic GTK3 2x4 Card Grid + Search fixture for Linux AT-SPI2 / 2D grounding tests.

Writes every user/agent interaction directly to `--state <path.json>` for
objective external verification.
"""
import argparse
import json
from pathlib import Path
import time
import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk


CARDS = [
    ("R1C1", "Quantum Computing"),
    ("R1C2", "Distributed Systems"),
    ("R1C3", "Compiler Design"),
    ("R1C4", "Kernel Security"),
    ("R2C1", "Neural Rendering"),
    ("R2C2", "Graph Databases"),
    ("R2C3", "Storage Engines"),
    ("R2C4", "Formal Verification"),
]


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--state", required=True)
    args = ap.parse_args()
    state_path = Path(args.state)

    state = {
        "ready": True,
        "clicks": [],
        "last_clicked": None,
        "search_query": "",
        "searches": [],
        "updated_at": time.time(),
    }

    def save() -> None:
        state["updated_at"] = time.time()
        state_path.write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")

    save()

    win = Gtk.Window(title="Research Catalog Grid")
    win.set_default_size(960, 560)
    win.move(80, 60)
    win.connect("destroy", Gtk.main_quit)

    vbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    vbox.set_margin_top(16)
    vbox.set_margin_bottom(16)
    vbox.set_margin_start(16)
    vbox.set_margin_end(16)
    win.add(vbox)

    # Top search row
    top = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    entry = Gtk.Entry()
    entry.set_placeholder_text("Search topics")
    entry.get_accessible().set_name("Search Box")
    search_btn = Gtk.Button(label="Search")
    reset_btn = Gtk.Button(label="Reset")
    status = Gtk.Label(label="Ready")

    def on_search(_widget=None) -> None:
        q = entry.get_text().strip()
        state["search_query"] = q
        state["searches"].append({"query": q, "at": time.time()})
        status.set_text(f"Searched: {q}")
        win.set_title(f"Research Catalog - {q}" if q else "Research Catalog Grid")
        save()

    def on_reset(_widget=None) -> None:
        entry.set_text("")
        state["last_clicked"] = None
        state["search_query"] = ""
        status.set_text("Reset")
        win.set_title("Research Catalog Grid")
        save()

    entry.connect("activate", on_search)
    search_btn.connect("clicked", on_search)
    reset_btn.connect("clicked", on_reset)
    top.pack_start(entry, True, True, 0)
    top.pack_start(search_btn, False, False, 0)
    top.pack_start(reset_btn, False, False, 0)
    vbox.pack_start(top, False, False, 0)

    # 2x4 grid of cards
    grid = Gtk.Grid()
    grid.set_row_spacing(18)
    grid.set_column_spacing(18)
    grid.set_row_homogeneous(True)
    grid.set_column_homogeneous(True)

    for idx, (code, label) in enumerate(CARDS):
        row = idx // 4
        col = idx % 4
        btn = Gtk.Button(label=label)
        btn.set_size_request(200, 150)

        def make_cb(c=code, l=label):
            def _cb(_w):
                state["last_clicked"] = c
                state["clicks"].append({"code": c, "label": l, "at": time.time()})
                status.set_text(f"Selected: {l}")
                win.set_title(f"Selected {l} - Research Catalog")
                save()

            return _cb

        btn.connect("clicked", make_cb())
        grid.attach(btn, col, row, 1, 1)

    vbox.pack_start(grid, True, True, 0)
    vbox.pack_start(status, False, False, 0)
    win.show_all()
    Gtk.main()


if __name__ == "__main__":
    main()
