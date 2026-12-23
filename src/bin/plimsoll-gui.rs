//! Desktop app: one window over the same library as the CLI. "All drives" is the copy map
//! (folders × drives, with a what-if for wiping); a drive, a search or a tag is a file list.
//! Ledger reads that can take seconds run on threads; scans, verifies and copies run as
//! `plimsoll` child processes, like `plimsoll watch`.

use anyhow::{Context, Result};
use plimsoll::{accounting, map, query, retire, store, tags};
use query::{human, lossy};
use rusqlite::{Connection, OptionalExtension, params};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

slint::slint! {
    #[edition = "1.19"]
    import { Button, LineEdit, ComboBox, CheckBox, ScrollView, ListView, Palette } from "std-widgets.slint";

    export struct Nav { text: string, count: string, kind: int, index: int }  // kind: 0 heading, 1 all drives, 2 drive, 3 tag
    export struct Cell { text: string, kind: int }                            // kind: 0 nothing here, 1 fine, 2 below policy, 3 wiped, 4 corrupt
    export struct Row { name: string, files: string, size: string, copies: string, places: string, modified: string, below: bool, cells: [Cell] }
    export struct Column { name: string, note: string, wiped: bool }
    export struct Place { drive: string, path: string, note: string, bad: bool }

    export global Mono {
        in property <string> family: "monospace";
    }

    // Colours with a meaning; everything else comes from the desktop's Palette.
    global Tint {
        property <bool> dark: Palette.color-scheme == ColorScheme.dark;
        out property <brush> side: dark ? #ffffff0a : #00000008;
        out property <brush> selected: dark ? #ffffff1f : #00000014;
        out property <brush> muted: dark ? #b4bcc5 : #4f5b67;
        out property <brush> good: dark ? #1f4a35 : #cfe8d8;
        out property <brush> warn: dark ? #57431a : #fbe3b0;
        out property <brush> bad: dark ? #5a2a26 : #f6cdc6;
        out property <brush> held: dark ? #2f5c93 : #1c3f6e;
        out property <brush> short: dark ? #e8b04a : #f0b440;
        out property <brush> short-text: dark ? #f0bd60 : #7a4f00;
        out property <brush> bad-text: dark ? #ff9a8c : #a32a1c;
    }

    component Report inherits ScrollView {
        in property <string> text;
        content-width: max(self.visible-width, t.preferred-width + 16px);
        content-height: max(self.visible-height, t.preferred-height + 16px);
        t := Text { x: 8px; y: 8px; text: root.text; font-family: Mono.family; }
    }

    component Banner inherits Rectangle {
        in property <int> kind;  // 0 neutral, 1 good, 2 warning, 3 bad
        in property <string> title;
        in property <string> text;
        background: kind == 1 ? Tint.good : kind == 2 ? Tint.warn : kind == 3 ? Tint.bad : Tint.side;
        border-radius: 6px;
        vertical-stretch: 0;
        HorizontalLayout {
            padding: 12px;
            padding-left: 16px;
            spacing: 8px;
            VerticalLayout {
                horizontal-stretch: 1;
                alignment: center;
                spacing: 2px;
                Text { text: root.title; font-size: 20px; font-weight: 600; wrap: word-wrap; }
                if root.text != "": Text { text: root.text; wrap: word-wrap; }
            }
            VerticalLayout { alignment: center; HorizontalLayout { spacing: 8px; @children } }
        }
    }

    component NavItem inherits Rectangle {
        in property <string> text;
        in property <string> count;
        in property <bool> selected;
        callback clicked();
        height: 36px;
        border-radius: 5px;
        border-width: fs.has-focus ? 2px : 0px;
        border-color: Palette.accent-background;
        background: selected ? Tint.selected : ta.has-hover ? Tint.side : transparent;
        accessible-role: button;
        accessible-label: root.text;
        accessible-action-default => { root.clicked(); }
        fs := FocusScope {
            focus-on-click: false;
            key-pressed(e) => {
                if e.text == Key.Return || e.text == " " { root.clicked(); return accept; }
                reject
            }
        }
        ta := TouchArea { clicked => { root.clicked(); } }
        HorizontalLayout {
            padding-left: 10px; padding-right: 10px; spacing: 8px;
            Text { text: root.text; vertical-alignment: center; overflow: elide; horizontal-stretch: 1; font-weight: root.selected ? 600 : 400; }
            Text { text: root.count; vertical-alignment: center; color: Tint.muted; }
        }
    }

    component Head inherits Text { color: Tint.muted; vertical-alignment: center; overflow: elide; }
    component Num inherits Text { horizontal-alignment: right; vertical-alignment: center; }

    // The copy map or a file list: same rows, same keys (arrows, Return to open, Backspace for up).
    component Rows inherits Rectangle {
        in property <[Row]> rows;
        in property <bool> is-map;
        in property <[Column]> columns;
        in-out property <int> current: -1;
        in-out property <length> scroll <=> list.content-y;
        callback selected(int);
        callback opened(int);
        callback up();
        callback wipe(int);
        property <length> row-h: is-map ? 42px : 34px;
        property <length> name-w: 220px;
        property <length> count-w: 76px;
        property <length> col-w: max(136px, (self.width - name-w - count-w - 16px) / max(1, columns.length));
        property <length> map-w: name-w + count-w + col-w * columns.length;
        public function grab-focus() { fs.focus(); }
        function step(d: int) {
            if rows.length > 0 {
                root.current = clamp(root.current + d, 0, rows.length - 1);
                if root.current * row-h + list.content-y < 0px {
                    list.content-y = -root.current * row-h;
                } else if (root.current + 1) * row-h + list.content-y > list.visible-height {
                    list.content-y = list.visible-height - (root.current + 1) * row-h;
                }
                root.selected(root.current);
            }
        }
        fs := FocusScope {
            key-pressed(e) => {
                if e.text == Key.DownArrow { root.step(1); return accept; }
                if e.text == Key.UpArrow { root.step(-1); return accept; }
                if e.text == Key.PageDown { root.step(10); return accept; }
                if e.text == Key.PageUp { root.step(-10); return accept; }
                if e.text == Key.Return && root.current >= 0 { root.opened(root.current); return accept; }
                if e.text == Key.Backspace { root.up(); return accept; }
                reject
            }
            VerticalLayout {
                if root.is-map: Rectangle {
                    height: 88px;
                    clip: true;
                    HorizontalLayout {
                        x: list.content-x + root.name-w;
                        width: root.map-w - root.name-w;
                        for c[i] in root.columns: VerticalLayout {
                            width: root.col-w;
                            padding: 3px;
                            spacing: 2px;
                            alignment: end;
                            Text { text: c.name; font-size: 15px; font-weight: 600; overflow: elide; }
                            Text { text: c.note; color: Tint.muted; font-size: 12px; overflow: elide; }
                            Button { text: c.wiped ? "Put it back" : "If I wipe it?"; accessible-label: self.text + " " + c.name; checked: c.wiped; clicked => { root.wipe(i); } }
                        }
                        VerticalLayout { width: root.count-w; alignment: end; padding: 10px; Head { text: "Copies"; horizontal-alignment: right; } }
                    }
                    Rectangle {  // stays put when many drives scroll sideways
                        x: 0; width: root.name-w;
                        background: Palette.background;
                        Head { x: 10px; y: parent.height - self.height - 10px; text: "Folder"; }
                    }
                }
                if !root.is-map: HorizontalLayout {
                    height: 30px; padding-left: 10px; padding-right: 18px; spacing: 10px;
                    Head { text: "Name"; horizontal-stretch: 1; min-width: 60px; preferred-width: 60px; }
                    Head { text: "Files"; width: 70px; horizontal-alignment: right; }
                    Head { text: "Size"; width: 80px; horizontal-alignment: right; }
                    Head { text: "Copies"; width: 54px; horizontal-alignment: right; }
                    Head { text: "Places"; width: 54px; horizontal-alignment: right; }
                    Head { text: "Modified"; width: 150px; }
                }
                list := ListView {
                    content-width: root.is-map ? max(self.visible-width, root.map-w) : self.visible-width;
                    for r[i] in root.rows: Rectangle {
                        x: 0;
                        width: list.content-width;
                        height: root.row-h;
                        background: i == root.current ? Tint.selected : ta.has-hover ? Tint.side : transparent;
                        border-radius: 4px;
                        border-width: i == root.current && fs.has-focus ? 1px : 0px;
                        border-color: Palette.accent-background;
                        accessible-role: list-item;
                        accessible-label: r.name + ", copies: " + r.copies + (r.below ? ", below policy" : "");
                        accessible-item-selected: i == root.current;
                        accessible-item-index: i;
                        accessible-action-default => { root.current = i; root.selected(i); }
                        ta := TouchArea {
                            clicked => { fs.focus(); root.current = i; root.selected(i); }
                            double-clicked => { root.opened(i); }
                        }
                        if root.is-map: HorizontalLayout {
                            x: root.name-w;
                            width: root.map-w - root.name-w;
                            for c in r.cells: Rectangle {
                                width: root.col-w;
                                Rectangle {
                                    x: 3px; y: 2px; width: parent.width - 6px; height: parent.height - 4px;
                                    border-radius: 4px;
                                    background: c.kind == 1 ? Tint.held : c.kind == 2 ? Tint.short : c.kind == 4 ? Tint.bad : c.kind == 3 ? transparent : Tint.side;
                                    border-width: c.kind == 3 ? 1px : 0px;
                                    border-color: Tint.muted;
                                    Text {
                                        x: 10px; width: parent.width - 16px; height: 100%;
                                        text: c.text;
                                        overflow: elide;
                                        vertical-alignment: center;
                                        color: c.kind == 1 ? #ffffff : c.kind == 2 ? #171b20 : Palette.foreground;
                                    }
                                }
                            }
                            Num { text: r.copies + "  "; width: root.count-w; font-size: 15px; font-weight: 600; color: r.copies == "0" ? Tint.bad-text : r.below ? Tint.short-text : Palette.foreground; }
                        }
                        if root.is-map: Rectangle {
                            x: -list.content-x; width: root.name-w;
                            background: Palette.background;
                            Rectangle { background: i == root.current ? Tint.selected : ta.has-hover ? Tint.side : transparent; }
                            Text { x: 10px; width: parent.width - 16px; height: 100%; text: r.name; overflow: elide; vertical-alignment: center; font-weight: 500; }
                        }
                        if !root.is-map: HorizontalLayout {
                            padding-left: 10px; padding-right: 18px; spacing: 10px;
                            Text { text: r.name; horizontal-stretch: 1; min-width: 60px; preferred-width: 60px; overflow: elide; vertical-alignment: center; }
                            Num { text: r.files; width: 70px; }
                            Num { text: r.size; width: 80px; }
                            Num { text: r.copies; width: 54px; font-weight: 600; color: r.copies == "0" ? Tint.bad-text : r.below ? Tint.short-text : Palette.foreground; }
                            Num { text: r.places; width: 54px; }
                            Text { text: r.modified; width: 150px; vertical-alignment: center; color: Tint.muted; }
                        }
                    }
                }
            }
        }
    }

    component Dialog inherits Rectangle {
        in property <length> card-width: 560px;
        in property <string> title;
        callback cancelled();
        background: #000000a0;
        TouchArea { }  // blocks the window underneath
        fs := FocusScope {
            init => { self.focus(); }
            key-pressed(e) => {
                if e.text == Key.Escape { root.cancelled(); return accept; }
                reject
            }
            Rectangle {
                width: min(root.card-width, parent.width - 32px);
                height: min(card.preferred-height, parent.height - 32px);
                x: (parent.width - self.width) / 2;
                y: (parent.height - self.height) / 2;
                background: Palette.background;
                border-radius: 8px;
                border-width: 1px;
                border-color: Palette.border;
                clip: true;
                card := VerticalLayout {
                    padding: 20px;
                    spacing: 14px;
                    if root.title != "": Text { text: root.title; font-size: 19px; font-weight: 600; wrap: word-wrap; }
                    @children
                }
            }
        }
    }

    export component App inherits Window {
        title: "Plimsoll";
        icon: @image-url("../../data/io.github.fagostini.Plimsoll.svg");
        preferred-width: 1280px;
        preferred-height: 800px;
        min-width: 1080px;
        min-height: 560px;

        in property <string> status;
        in property <string> version;
        in property <bool> busy;
        in property <string> busy-note;  // non-empty: modal "please wait" while busy; run() clears it when done
        in-out property <int> dialog;    // 0 none, 1 add a drive, 2 copy files below policy, 3 report

        in property <[Nav]> nav;
        in property <int> nav-current;   // index into nav
        callback nav-picked(int);

        // Filters
        in-out property <string> pattern;
        in-out property <bool> below-only;
        in-out property <int> copies-filter;  // 0 = any, then 0, 1, 2, 3, 4+ copies
        in-out property <int> places-filter;  // 0 = any, then 1, 2, 3+ places
        callback find(string);
        callback filter-changed();

        // Main pane
        in property <bool> is-map: true;
        in property <bool> is-drive;
        in property <bool> has-ledger: true;
        in-out property <string> where;
        in property <bool> can-up;
        in property <string> list-note;       // shown instead of rows: loading, nothing found
        in property <[Column]> columns;
        in property <[Row]> rows;
        in-out property <int> entry-row: -1;
        in-out property <length> scroll <=> table.scroll;
        callback go(string);
        callback up();
        callback open(int);
        callback select(int);
        callback wipe(int);

        // Banner: the state of the ledger, or whether the drive in question can be wiped
        in property <int> banner-kind;
        in property <string> banner-title;
        in property <string> banner-text;
        in property <bool> banner-copy;       // offer to copy the files below policy
        in property <bool> banner-details;    // there is a full wipe report
        in property <bool> banner-rescan;
        callback wipe-details();
        callback rescan-asked();              // the drive the banner is about
        in property <bool> shared-disk;       // the drive has other partitions on its disk
        in-out property <bool> whole-disk;
        callback whole-disk-changed();

        // Drive
        in-out property <string> location-text;
        in-out property <bool> scan-hidden;
        callback rescan(bool);
        callback verify();
        callback set-location(string);
        callback export();
        callback forget();

        // Selection
        in property <string> sel-name;
        in property <string> sel-info;
        in property <string> sel-status;
        in property <int> sel-kind;           // 0 neutral, 1 meets policy, 2 below
        in property <[Place]> sel-places;
        in property <bool> sel-open;
        in-out property <string> tag-name;
        callback tag(string, bool);           // tag, add (false = remove)

        // Add a drive
        in-out property <string> scan-path;
        in-out property <string> scan-label;
        in-out property <bool> new-hidden;
        callback pick-folder();
        callback scan-new(string, string, bool);

        // Copy files below policy
        in-out property <string> min-size: "1";
        in-out property <string> copy-dest;
        in-out property <bool> copy-previewed;  // Copy now only after a preview of this destination
        in property <string> copy-report;
        callback pick-copy-dest();
        callback copy-at-risk(string, string, bool);  // dest, min size, really copy (false = preview)

        in property <string> report-title;
        in property <string> report;
        in property <bool> has-report;        // output of the last scan, verify… to look at
        callback show-report();
        callback stop();

        // Tutorial: -1 = hidden
        in-out property <int> tour-step: -1;
        callback tour-done();
        property <[{title: string, body: string}]> steps: [
            { title: "Welcome to Plimsoll",
              body: "Plimsoll keeps a catalog of every file on every drive you own.\n\nIt tells you:\n•  where the copies of a file are\n•  which files exist only once\n•  whether a drive is safe to wipe\n\nIt never changes, moves or deletes your files." },
            { title: "1. Catalog a drive",
              body: "•  Plug in a drive and click Add a drive\n•  Choose it, and give it a label if you like\n•  Include hidden files if you may want to wipe it one day\n\nRepeat for every drive, phone or cloud folder you own." },
            { title: "2. The copy map",
              body: "All drives shows your folders against your drives. Each file is counted once, even if its drives keep it under different folders.\n\n•  Blue: enough copies\n•  Yellow: files below your copy policy\n•  Double-click a folder to open it" },
            { title: "3. Can I wipe this drive?",
              body: "Click \"If I wipe it?\" above a drive. The map shows what would be left, and the banner gives the verdict.\n\nIt says \"safe to wipe\" only if every file keeps enough copies elsewhere, recently verified, and the drive was fully scanned in the last 7 days." },
            { title: "4. Files at risk",
              body: "Below policy keeps only files with too few copies.\n\nThe default is 2 copies of everything. Change it in ~/.config/plimsoll/policy.toml.\n\nTo fix them, click Copy them… and choose a folder on another drive." },
            { title: "5. One drive at a time",
              body: "Pick a drive on the left to browse it, even unplugged, and to:\n\n•  Rescan: picks up changes\n•  Verify: catches silent corruption\n•  Say where you keep it: home, offsite…\n\nSelect a file or folder to see all its copies, or to tag it. A tag follows every copy." },
            { title: "You're set",
              body: "Start by adding your first drive.\n\nReopen this tutorial any time with the Tutorial button, bottom left." },
        ];
        public function focus-rows() { table.grab-focus(); }
        public function show-step(i: int) { root.tour-step = i; }
        function end-tour() { root.tour-step = -1; root.tour-done(); }

        VerticalLayout {
            // Search and filters
            Rectangle {
                background: Tint.side;
                vertical-stretch: 0;
                HorizontalLayout {
                    padding: 10px;
                    spacing: 8px;
                    LineEdit { placeholder-text: "Find on every drive: *.jpg, IMG_2014*, Photos/**/*.cr2"; text <=> root.pattern; accepted(s) => { root.find(s); } horizontal-stretch: 1; }
                    Button { text: "Find"; enabled: root.pattern != ""; clicked => { root.find(root.pattern); } }
                    CheckBox { text: "Below policy"; checked <=> root.below-only; toggled => { root.filter-changed(); } }
                    ComboBox { width: 130px; accessible-label: "Number of copies"; model: ["Any copies", "0 copies", "1 copy", "2 copies", "3 copies", "4+ copies"]; current-index <=> root.copies-filter; selected => { root.filter-changed(); } }
                    ComboBox { width: 130px; accessible-label: "Number of places"; model: ["Any places", "1 place", "2 places", "3+ places"]; current-index <=> root.places-filter; selected => { root.filter-changed(); } }
                    Button { text: "Add a drive…"; enabled: !root.busy; clicked => { root.dialog = 1; } }
                }
            }
            HorizontalLayout {
                vertical-stretch: 1;
                // Drives and tags
                Rectangle {
                    width: 210px;
                    background: Tint.side;
                    VerticalLayout {
                        padding: 8px;
                        ScrollView {
                            vertical-stretch: 1;
                            VerticalLayout {
                                alignment: start;
                                spacing: 1px;
                                for n[i] in root.nav: VerticalLayout {
                                    if n.kind == 0: HorizontalLayout { padding-left: 10px; Text { text: n.text; color: Tint.muted; font-size: 12px; height: 32px; vertical-alignment: bottom; overflow: elide; } }
                                    if n.kind != 0: NavItem { text: n.text; count: n.count; selected: i == root.nav-current; clicked => { root.nav-picked(i); } }
                                }
                            }
                        }
                        Button { text: "Tutorial"; enabled: root.tour-step < 0; clicked => { root.show-step(0); } }
                    }
                }
                // Map or file list
                VerticalLayout {
                    horizontal-stretch: 1;
                    padding: 14px;
                    spacing: 10px;
                    if root.is-drive: HorizontalLayout {
                        spacing: 8px;
                        vertical-stretch: 0;
                        Button { text: "Rescan"; enabled: !root.busy; clicked => { root.rescan(root.scan-hidden); } }
                        CheckBox { text: "Include hidden files"; checked <=> root.scan-hidden; enabled: !root.busy; }
                        Button { text: "Verify"; enabled: !root.busy; clicked => { root.verify(); } }
                        Button { text: "Export CSV…"; clicked => { root.export(); } }
                        Button { text: "Forget…"; enabled: !root.busy; clicked => { root.forget(); } }
                        Rectangle { horizontal-stretch: 1; }
                    }
                    if root.is-drive: HorizontalLayout {
                        spacing: 8px;
                        vertical-stretch: 0;
                        Text { text: "Kept at"; vertical-alignment: center; }
                        LineEdit { placeholder-text: "home, offsite…"; text <=> root.location-text; enabled: !root.busy; horizontal-stretch: 1; accepted(s) => { root.set-location(s); } }
                        Button { text: "Set location"; enabled: !root.busy; clicked => { root.set-location(root.location-text); } }
                    }
                    if root.banner-title != "": Banner {
                        kind: root.banner-kind;
                        title: root.banner-title;
                        text: root.banner-text;
                        if root.shared-disk: CheckBox { text: "Whole disk"; checked <=> root.whole-disk; toggled => { root.whole-disk-changed(); } }
                        if root.banner-details: Button { text: "Details…"; clicked => { root.wipe-details(); } }
                        if root.banner-rescan: Button { text: "Rescan"; enabled: !root.busy; clicked => { root.rescan-asked(); } }
                        if root.banner-copy: Button { text: "Copy them…"; primary: true; clicked => { root.dialog = 2; } }
                    }
                    HorizontalLayout {
                        spacing: 8px;
                        vertical-stretch: 0;
                        Button { text: "Up"; enabled: root.can-up; clicked => { root.up(); } }
                        LineEdit { placeholder-text: "/folder on any drive, or DRIVE:/path"; text <=> root.where; accepted(s) => { root.go(s); } }
                    }
                    if root.list-note != "": Text { text: root.list-note; color: Tint.muted; wrap: word-wrap; vertical-stretch: 0; }
                    table := Rows {
                        vertical-stretch: 1;
                        rows: root.rows;
                        is-map: root.is-map;
                        columns: root.columns;
                        current <=> root.entry-row;
                        selected(i) => { root.select(i); }
                        opened(i) => { root.open(i); }
                        up => { if root.can-up { root.up(); } }
                        wipe(i) => { root.wipe(i); }
                    }
                }
                // Selected file or folder
                Rectangle {
                    width: 280px;
                    background: Tint.side;
                    VerticalLayout {
                        padding: 16px;
                        spacing: 12px;
                        if root.sel-name == "": Text { text: "Select a file or folder to see where its copies are."; color: Tint.muted; wrap: word-wrap; }
                        if root.sel-name != "": Text { text: root.sel-name; font-size: 17px; font-weight: 600; wrap: word-wrap; overflow: elide; max-height: 120px; }
                        if root.sel-info != "": Text { text: root.sel-info; color: Tint.muted; wrap: word-wrap; }
                        if root.sel-status != "": Text { text: root.sel-status; font-size: 15px; font-weight: 600; wrap: word-wrap; color: root.sel-kind == 2 ? Tint.short-text : Palette.foreground; }
                        ScrollView {
                            vertical-stretch: 1;
                            content-width: self.visible-width;
                            VerticalLayout {
                                alignment: start;
                                spacing: 12px;
                                padding-right: 10px;
                                for p in root.sel-places: VerticalLayout {
                                    Text { text: p.drive; font-weight: 600; overflow: elide; }
                                    if p.path != "": Text { text: p.path; wrap: char-wrap; }
                                    Text { text: p.note; color: p.bad ? Tint.bad-text : Tint.muted; wrap: word-wrap; }
                                }
                            }
                        }
                        if root.sel-open: Button { text: "Open folder"; clicked => { root.open(root.entry-row); } }
                        if root.sel-name != "": LineEdit { placeholder-text: "Tag every copy (taxes…)"; text <=> root.tag-name; accepted(s) => { root.tag(s, true); } }
                        if root.sel-name != "": HorizontalLayout {
                            spacing: 8px;
                            Button { text: "Tag"; enabled: root.tag-name != ""; clicked => { root.tag(root.tag-name, true); } }
                            Button { text: "Untag"; enabled: root.tag-name != ""; clicked => { root.tag(root.tag-name, false); } }
                        }
                    }
                }
            }
            Rectangle {
                background: Tint.side;
                vertical-stretch: 0;
                HorizontalLayout {
                    padding: 6px; padding-left: 14px; padding-right: 14px;
                    spacing: 8px;
                    min-height: 44px;
                    Text { text: root.status; overflow: elide; vertical-alignment: center; horizontal-stretch: 1; }
                    if root.has-report && !root.busy: Button { text: "Show output"; clicked => { root.show-report(); } }
                    if root.busy: Button { text: "Stop"; clicked => { root.stop(); } }
                    Text { text: root.version; color: Tint.muted; vertical-alignment: center; }
                }
            }
        }

        if root.dialog == 1: Dialog {
            title: "Add a drive";
            cancelled => { root.dialog = 0; }
            Text { text: "Plimsoll reads the drive and lists what is on it. It changes none of your files."; wrap: word-wrap; }
            HorizontalLayout {
                spacing: 8px;
                LineEdit { placeholder-text: "Drive or folder, or rclone REMOTE:path"; text <=> root.scan-path; }
                Button { text: "Choose…"; clicked => { root.pick-folder(); } }
            }
            LineEdit { placeholder-text: "Label (optional)"; text <=> root.scan-label; }
            CheckBox { text: "Include hidden files (needed before a drive can be called safe to wipe)"; checked <=> root.new-hidden; }
            HorizontalLayout {
                spacing: 8px;
                Rectangle { horizontal-stretch: 1; }
                Button { text: "Cancel"; clicked => { root.dialog = 0; } }
                Button { text: "Scan"; primary: true; enabled: root.scan-path != "" && !root.busy; clicked => { root.dialog = 0; root.scan-new(root.scan-path, root.scan-label, root.new-hidden); } }
            }
        }

        if root.dialog == 2: Dialog {
            title: "Copy files below policy";
            card-width: 760px;
            cancelled => { root.dialog = 0; }
            Text { text: "Makes one more copy of each, from drives that are plugged in. Every copy is checked and catalogued; existing files are never overwritten."; wrap: word-wrap; }
            HorizontalLayout {
                spacing: 8px;
                LineEdit { placeholder-text: "Folder on another drive"; text <=> root.copy-dest; enabled: !root.busy; edited => { root.copy-previewed = false; } }
                Button { text: "Choose…"; enabled: !root.busy; clicked => { root.pick-copy-dest(); } }
            }
            HorizontalLayout {
                spacing: 8px;
                Text { text: "Ignore files smaller than"; vertical-alignment: center; }
                LineEdit { width: 90px; text <=> root.min-size; enabled: !root.busy; edited => { root.copy-previewed = false; } }
                Text { text: "(e.g. 500K, 1M)"; color: Tint.muted; vertical-alignment: center; horizontal-stretch: 1; }
            }
            if root.copy-report != "": Rectangle {
                background: Tint.side;
                border-radius: 5px;
                height: 260px;
                Report { text: root.copy-report; }
            }
            HorizontalLayout {
                spacing: 8px;
                Text { text: root.busy ? root.status : ""; color: Tint.muted; overflow: elide; vertical-alignment: center; horizontal-stretch: 1; }
                if root.busy: Button { text: "Stop"; clicked => { root.stop(); } }
                Button { text: "Close"; clicked => { root.dialog = 0; } }
                Button { text: "Preview"; enabled: root.copy-dest != "" && !root.busy; clicked => { root.copy-at-risk(root.copy-dest, root.min-size, false); } }
                Button { text: "Copy now"; primary: true; enabled: root.copy-previewed && !root.busy; clicked => { root.copy-previewed = false; root.copy-at-risk(root.copy-dest, root.min-size, true); } }
            }
        }

        if root.dialog == 3: Dialog {
            title: root.report-title;
            card-width: 900px;
            cancelled => { root.dialog = 0; }
            Rectangle {
                background: Tint.side;
                border-radius: 5px;
                height: max(200px, root.height - 200px);
                Report { text: root.report; }
            }
            HorizontalLayout { Rectangle { horizontal-stretch: 1; } Button { text: "Close"; clicked => { root.dialog = 0; } } }
        }

        if root.busy && root.busy-note != "": Dialog {
            card-width: 440px;
            Text { text: root.busy-note; wrap: word-wrap; font-size: 15px; }
            Text { text: root.status; color: Tint.muted; overflow: elide; }
        }

        if root.tour-step >= 0: Dialog {
            title: root.steps[root.tour-step].title;
            cancelled => { root.end-tour(); }
            Text { text: "Step " + (root.tour-step + 1) + " of " + root.steps.length; color: Tint.muted; }
            Text { text: root.steps[root.tour-step].body; wrap: word-wrap; font-size: 15px; }
            HorizontalLayout {
                spacing: 8px;
                Button { text: "Skip tutorial"; clicked => { root.end-tour(); } }
                Rectangle { horizontal-stretch: 1; }
                Button { text: "Back"; enabled: root.tour-step > 0; clicked => { root.show-step(root.tour-step - 1); } }
                Button {
                    text: root.tour-step == root.steps.length - 1 ? "Finish" : "Next";
                    primary: true;
                    clicked => {
                        if root.tour-step == root.steps.length - 1 { root.end-tour(); } else { root.show-step(root.tour-step + 1); }
                    }
                }
            }
        }
    }
}

struct Vol {
    id: i64,
    label: String,
    uuid: String,
    device: i64,
    location: String,
    /// What Rescan/Verify read: the path last scanned (a folder, a remote:path), not the whole mount.
    root: String,
    cloud: bool,
    hidden: bool,
    /// "Scanned today", "Scan incomplete"…
    scanned: String,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum View {
    /// A folder of the tree over all drives.
    Map(Vec<u8>),
    Drive(i64, Vec<u8>),
    Find(String),
    Tag(String),
}

/// What a row stands for.
#[derive(Clone)]
enum Target {
    /// A folder of the map; `true` = only the files directly in it.
    Folder(Vec<u8>, bool),
    At { vol: i64, path: Vec<u8>, dir: bool },
    /// A tagged file with no copy left: (where it was, hash).
    Lost(String, Vec<u8>),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Filter {
    copies: i32,
    places: i32,
    below: bool,
}

impl Filter {
    fn keep(self, copies: u32, places: u32, below: bool) -> bool {
        // Combo index 0 = any; then counts from `first`, and the last one means "or more".
        let pick = |i: i32, first: u32, last: u32, n: u32| {
            let want = first + i.max(1) as u32 - 1;
            i <= 0 || if want == last { n >= last } else { n == want }
        };
        pick(self.copies, 0, 4, copies) && pick(self.places, 1, 3, places) && (below || !self.below)
    }
}

/// A listed file or folder, ready to show.
struct Item {
    target: Target,
    name: String,
    files: Option<u64>,
    size: u64,
    copies: u32,
    places: u32,
    modified: String,
    below: bool,
}

struct State {
    vols: Vec<Vol>,
    nav: Vec<Option<View>>,
    view: View,
    /// "If I wipe it?", on the map.
    wiped: Option<i64>,
    map: Option<Arc<map::Map>>,
    map_rows: Vec<map::Row>,
    targets: Vec<Target>,
    // Slow answers, kept until the ledger changes.
    lists: HashMap<(View, Filter), Arc<Vec<Item>>>,
    checks: HashMap<(i64, bool), Arc<retire::Problems>>,
}

#[derive(Clone)]
struct Paths {
    db: PathBuf,
    policy: PathBuf,
}

impl Paths {
    fn ledger(&self) -> Result<Connection> {
        anyhow::ensure!(self.db.exists(), "no ledger yet: add a drive to start one");
        store::open(&self.db)
    }
    fn policy(&self) -> Result<accounting::Policy> {
        accounting::Policy::load(&self.policy)
    }
}

/// Background jobs by what they fill in; a newer job of the same kind makes older results stale.
#[derive(Clone, Copy)]
enum Slot {
    Map,
    List,
    Check,
    Details,
}

struct Ctx {
    ui: slint::Weak<App>,
    paths: Paths,
    cli: PathBuf,
    st: RefCell<State>,
    latest: [StdCell<u64>; 4],
    /// The CLI child while it runs, so Stop can kill it. Scans are resumable, so killing is safe.
    running: Arc<Mutex<Option<Child>>>,
}

thread_local! {
    /// The app, for results coming back from threads (they run on the UI thread, but must be Send).
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

const RETIRE: retire::Opts = retire::Opts { whole_disk: false, max_age_days: 180, scan_age_days: 7, show_all: true };

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

/// 1234567 → "1,234,567"
fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn n_files(n: u64) -> String {
    if n == 1 { "1 file".into() } else { format!("{} files", num(n)) }
}

fn n_copies(n: u32) -> String {
    if n == 1 { "1 copy".into() } else { format!("{n} copies") }
}

fn n_places(n: u32) -> String {
    if n == 1 { "1 place".into() } else { format!("{n} places") }
}

fn place(location: &str) -> String {
    if location.is_empty() { "No location set".into() } else { location.into() }
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() { name.to_vec() } else { [dir, b"/", name].concat() }
}

fn parent(dir: &[u8]) -> Vec<u8> {
    dir.iter().rposition(|&c| c == b'/').map_or(Vec::new(), |i| dir[..i].to_vec())
}

fn load_vols(db: &Connection) -> Result<Vec<Vol>> {
    let mut st = db.prepare(&format!(
        "SELECT v.id, v.label, v.uuid, v.device_id, coalesce(d.location, ''), {}, v.fstype, v.hidden,
                (SELECT max(finished) FROM scan s WHERE s.volume_id = v.id),
                coalesce((SELECT finished IS NULL FROM scan s WHERE s.volume_id = v.id ORDER BY s.id DESC LIMIT 1), 0)
         FROM volume v JOIN device d ON d.id = v.device_id ORDER BY d.serial, v.label",
        store::RESCAN_ROOT
    ))?;
    let rows = st.query_map([], |r| {
        let days = r.get::<_, Option<i64>>(8)?.map(|t| (store::now() - t) / 86_400);
        Ok(Vol {
            id: r.get(0)?,
            label: r.get(1)?,
            uuid: r.get(2)?,
            device: r.get(3)?,
            location: r.get(4)?,
            root: r.get(5)?,
            cloud: r.get::<_, String>(6)?.starts_with("rclone:"),
            hidden: r.get(7)?,
            scanned: match (r.get(9)?, days) {
                (true, _) => "Scan incomplete".into(),
                (_, None) => "Never scanned".into(),
                (_, Some(0)) => "Scanned today".into(),
                (_, Some(1)) => "Scanned yesterday".into(),
                (_, Some(d)) => format!("Scanned {d} days ago"),
            },
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The rows of a drive folder, a search or a tag.
fn load_list(p: &Paths, view: &View, f: Filter) -> Result<Vec<Item>> {
    const LIMIT: usize = 5000;
    let (db, policy) = (p.ledger()?, p.policy()?);
    // ponytail: judged by the rule for this path; at-risk and the map take the strictest over every
    // copy's path. Look those up too if people write rules that differ between drives.
    let below = |path: &[u8], c: u32, l: u32| {
        let req = policy.require(path);
        c < req.copies || l < req.locations
    };
    let counts = |hash: Option<&[u8]>| hash.map_or(Ok((1, 1)), |h| query::counts(&db, h));
    Ok(match view {
        View::Map(_) => Vec::new(),
        View::Drive(vol, dir) => query::ls_rows(&db, *vol, dir, |path, c, l| {
            // Empty files can't be lost, but their size isn't known here; ls has always listed them.
            let b = below(path, c, l);
            f.keep(c, l, b).then_some(b)
        })?
        .into_iter()
        .map(|e| Item {
            target: Target::At { vol: *vol, path: join(dir, &e.name), dir: e.files.is_some() },
            name: if e.files.is_some() { format!("{}/", lossy(&e.name)) } else { lossy(&e.name) },
            files: e.files,
            size: e.size,
            copies: e.copies,
            places: e.places,
            modified: e.mtime,
            below: e.marked > 0,
        })
        .collect(),
        View::Find(pattern) => query::find_rows(&db, pattern, None, LIMIT, |path, hash| {
            let (c, l) = counts(hash)?;
            let b = below(path, c, l);
            Ok(f.keep(c, l, b).then(|| (path.to_vec(), c, l, b)))
        })?
        .into_iter()
        .map(|(file, (path, copies, places, below))| {
            let (vol, _, _) = query::resolve_location(&db, &file.loc)?;
            Ok(Item { target: Target::At { vol, path, dir: false }, name: file.loc, files: None, size: file.size, copies, places, modified: file.mtime, below })
        })
        .collect::<Result<_>>()?,
        View::Tag(name) => {
            let mut out = Vec::new();
            for i in tags::items(&db, name)? {
                let (c, l) = counts(Some(&i.hash))?;
                let (target, b) = match i.size {
                    Some(_) => {
                        let (vol, _, path) = query::resolve_location(&db, &i.loc)?;
                        let b = below(&path, c, l);
                        (Target::At { vol, path, dir: false }, b)
                    }
                    None => (Target::Lost(i.loc.clone(), i.hash), true),
                };
                if f.keep(c, l, b) {
                    let name = match (i.size, i.corrupt) {
                        (None, _) => format!("No copy left: {}", i.loc),
                        (_, true) => format!("Corrupt: {}", i.loc),
                        _ => i.loc,
                    };
                    out.push(Item { target, name, files: None, size: i.size.unwrap_or(0), copies: c, places: l, modified: String::new(), below: b });
                }
            }
            out
        }
    })
}

/// What the side panel says about the selection.
struct Details {
    status: String,
    kind: i32,
    places: Vec<(String, String, String, bool)>, // drive, path, note, bad
}

fn load_details(p: &Paths, vol: i64, path: &[u8], dir: bool) -> Result<Details> {
    let (db, policy) = (p.ledger()?, p.policy()?);
    if dir {
        const SHOWN: usize = 20;
        let r = accounting::folder_copies_of(&db, &policy, vol, path)?;
        if r.files == 0 {
            return Ok(Details { status: "Nothing to copy in this folder".into(), kind: 0, places: Vec::new() });
        }
        let mut status = if r.below > 0 {
            format!("{} of {} below policy", num(r.below), n_files(r.files))
        } else {
            format!("Meets policy: at least {}", n_copies(r.fewest.0))
        };
        if r.unhashed > 0 {
            status += &format!("; {} not hashed yet, rescan to match", n_files(r.unhashed));
        }
        let more = r.list.len().saturating_sub(SHOWN);
        let mut places: Vec<_> = r
            .list
            .into_iter()
            .take(SHOWN)
            .map(|c| {
                let held = if c.matched == r.files { "whole folder".to_string() } else { format!("{} of {}", num(c.matched), n_files(r.files)) };
                (c.label, format!("/{}", lossy(&c.path)), format!("{}, {held}", place(&c.location)), false)
            })
            .collect();
        if more > 0 {
            places.push((format!("{more} more partial copies"), String::new(), String::new(), false));
        }
        return Ok(Details { status, kind: if r.below > 0 { 2 } else { 1 }, places });
    }
    let hash: Option<Vec<u8>> = db
        .query_row("SELECT hash FROM file WHERE volume_id = ?1 AND path = ?2", params![vol, path], |r| r.get(0))
        .optional()?
        .flatten();
    load_copies(&db, &policy, &hash.context("not hashed yet; rescan its drive")?)
}

fn load_copies(db: &Connection, policy: &accounting::Policy, hash: &[u8]) -> Result<Details> {
    let r = accounting::copies_of(db, policy, hash)?;
    let ok = r.meets();
    let verdict = if ok { "meets policy".to_string() } else { format!("policy asks for {} in {}", n_copies(r.req.copies), n_places(r.req.locations)) };
    let mut places: Vec<_> = r
        .rows
        .into_iter()
        .map(|c| {
            let note = match c.state.as_str() {
                "ok" => format!("{}, verified {}", place(&c.location), c.verified),
                "gone" => "No longer there".into(),
                s => format!("{}, {s}", place(&c.location)),
            };
            (c.label, format!("/{}", lossy(&c.path)), note, c.state != "ok")
        })
        .collect();
    places.extend(r.near.into_iter().map(|n| ("Same size, different content".into(), n, "Not counted as a copy".into(), false)));
    Ok(Details { status: format!("{} in {}, {verdict}", n_copies(r.copies), n_places(r.places)), kind: if ok { 1 } else { 2 }, places })
}

impl Ctx {
    fn ui(&self) -> App {
        self.ui.unwrap()
    }

    fn status(&self, s: impl Into<SharedString>) {
        self.ui().set_status(s.into());
    }

    /// Run `work` on a thread, then `done` back here, unless a newer job took the slot meanwhile.
    fn bg<T: Send + 'static>(
        &self,
        slot: Slot,
        work: impl FnOnce(&Paths) -> Result<T> + Send + 'static,
        done: impl FnOnce(&Rc<Ctx>, Result<T>) + Send + 'static,
    ) {
        let mine = self.cancel(slot);
        let (paths, ui) = (self.paths.clone(), self.ui.clone());
        std::thread::spawn(move || {
            let r = work(&paths);
            let _ = ui.upgrade_in_event_loop(move |_| {
                let ctx = CTX.with_borrow(|c| c.clone()).expect("set before the event loop");
                if ctx.latest[slot as usize].get() == mine {
                    done(&ctx, r);
                }
            });
        });
    }

    /// Drop the result of whatever still runs for `slot`.
    fn cancel(&self, slot: Slot) -> u64 {
        let c = &self.latest[slot as usize];
        c.set(c.get() + 1);
        c.get()
    }

    /// The ledger changed (or the app started): read everything again.
    fn reload(&self) {
        let ui = self.ui();
        let vols = self.paths.ledger().and_then(|db| load_vols(&db));
        {
            let mut st = self.st.borrow_mut();
            st.lists.clear();
            st.checks.clear();
            match vols {
                Ok(v) => {
                    ui.set_status(format!("{} drive{} in {}", v.len(), if v.len() == 1 { "" } else { "s" }, self.paths.db.display()).into());
                    st.vols = v;
                }
                Err(e) => {
                    st.vols.clear();
                    st.map = None;
                    ui.set_status(format!("{e:#}").into());
                }
            }
            // The drive on screen may just have been forgotten.
            if matches!(st.view, View::Drive(id, _) if !st.vols.iter().any(|v| v.id == id)) {
                st.view = View::Map(Vec::new());
            }
            if st.wiped.is_some_and(|id| !st.vols.iter().any(|v| v.id == id)) {
                st.wiped = None;
            }
        }
        self.show_nav();
        self.show();
        if self.st.borrow().vols.is_empty() {
            self.cancel(Slot::Map);
            return;
        }
        self.bg(
            Slot::Map,
            |p| map::Map::build(&p.ledger()?, &p.policy()?),
            |ctx, r| match r {
                Ok(m) => {
                    ctx.st.borrow_mut().map = Some(Arc::new(m));
                    ctx.show_nav();
                    if matches!(ctx.st.borrow().view, View::Map(_)) {
                        ctx.show();
                    }
                }
                Err(e) => ctx.banner(3, "Can't read the ledger", &format!("{e:#}")),
            },
        );
    }

    fn show_nav(&self) {
        let names: Vec<String> = self
            .paths
            .ledger()
            .and_then(|db| {
                let mut st = db.prepare("SELECT DISTINCT name FROM tag ORDER BY name COLLATE NOCASE")?;
                Ok(st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
            })
            .unwrap_or_default();
        let mut st = self.st.borrow_mut();
        let mut items: Vec<(Nav, Option<View>)> = Vec::new();
        let mut add = |text: &str, count: String, kind: i32, view: Option<View>| {
            items.push((Nav { text: text.into(), count: count.into(), kind, index: 0 }, view));
        };
        add("All drives", String::new(), 1, Some(View::Map(Vec::new())));
        let mut locations: Vec<&str> = Vec::new();
        for v in &st.vols {
            if !locations.contains(&v.location.as_str()) {
                locations.push(&v.location);
            }
        }
        for l in locations {
            add(&place(l), String::new(), 0, None);
            for v in st.vols.iter().filter(|v| v.location == l) {
                let files = st.map.as_ref().and_then(|m| m.vols.iter().find(|m| m.id == v.id)).map(|m| num(m.files));
                add(&v.label, files.unwrap_or_default(), 2, Some(View::Drive(v.id, Vec::new())));
            }
        }
        if !names.is_empty() {
            add("Tags", String::new(), 0, None);
        }
        for n in names {
            add(&n, String::new(), 3, Some(View::Tag(n.clone())));
        }
        let (nav, views): (Vec<_>, Vec<_>) = items.into_iter().unzip();
        st.nav = views;
        self.ui().set_nav(model(nav));
        drop(st);
        self.mark_nav();
    }

    fn mark_nav(&self) {
        let st = self.st.borrow();
        let at = st.nav.iter().position(|n| match (n, &st.view) {
            (Some(View::Drive(a, _)), View::Drive(b, _)) => a == b,
            (Some(View::Map(_)), View::Map(_)) => true,
            (Some(a), b) => a == b,
            _ => false,
        });
        self.ui().set_nav_current(at.map_or(-1, |i| i as i32));
    }

    fn filter(&self) -> Filter {
        let ui = self.ui();
        Filter { copies: ui.get_copies_filter(), places: ui.get_places_filter(), below: ui.get_below_only() }
    }

    fn banner(&self, kind: i32, title: &str, text: &str) {
        let ui = self.ui();
        ui.set_banner_kind(kind);
        ui.set_banner_title(title.into());
        ui.set_banner_text(text.into());
        ui.set_banner_copy(false);
        ui.set_banner_details(false);
        ui.set_banner_rescan(false);
        ui.set_shared_disk(false);
    }

    fn go(&self, view: View) {
        if let View::Drive(id, _) = view
            && !matches!(self.st.borrow().view, View::Drive(old, _) if old == id)
            && let Some(v) = self.st.borrow().vols.iter().find(|v| v.id == id)
        {
            let ui = self.ui();
            ui.set_location_text(v.location.as_str().into());
            ui.set_scan_hidden(v.hidden);
        }
        {
            let mut st = self.st.borrow_mut();
            if !matches!(view, View::Map(_)) {
                st.wiped = None;
            }
            st.view = view;
        }
        self.mark_nav();
        self.ui().set_scroll(0.);
        self.show();
        self.ui().invoke_focus_rows(); // arrows work at once in the new list
    }

    /// Fill the main pane for the current view.
    fn show(&self) {
        let ui = self.ui();
        self.cancel(Slot::List);
        self.cancel(Slot::Check);
        self.clear_selection();
        let view = self.st.borrow().view.clone();
        ui.set_is_map(matches!(view, View::Map(_)));
        ui.set_is_drive(matches!(view, View::Drive(..)));
        ui.set_can_up(matches!(&view, View::Map(d) | View::Drive(_, d) if !d.is_empty()));
        match &view {
            View::Map(dir) => {
                ui.set_where(format!("/{}", lossy(dir)).into());
                return self.show_map(dir);
            }
            View::Drive(id, dir) => {
                let label = self.st.borrow().vols.iter().find(|v| v.id == *id).map(|v| v.label.clone()).unwrap_or_default();
                ui.set_where(format!("{label}:/{}", lossy(dir)).into());
                self.show_verdict(*id);
            }
            View::Find(p) => {
                ui.set_where("".into());
                self.banner(0, &format!("Files matching {p}"), "");
            }
            View::Tag(t) => {
                ui.set_where("".into());
                self.banner(0, &format!("Tagged {t}"), "The tag belongs to the content, so every copy on every drive is listed.");
            }
        }
        let key = (view, self.filter());
        let known = self.st.borrow().lists.get(&key).cloned();
        if let Some(l) = known {
            return self.show_list(&l);
        }
        self.st.borrow_mut().targets.clear();
        ui.set_rows(model(Vec::new()));
        ui.set_list_note("Reading the ledger…".into());
        let (view, f) = key.clone();
        self.bg(Slot::List, move |p| load_list(p, &view, f), move |ctx, r| match r {
            Ok(l) => {
                let l = Arc::new(l);
                ctx.st.borrow_mut().lists.insert(key, l.clone());
                ctx.show_list(&l);
            }
            Err(e) => ctx.ui().set_list_note(format!("{e:#}").into()),
        });
    }

    fn show_list(&self, items: &[Item]) {
        let ui = self.ui();
        self.st.borrow_mut().targets = items.iter().map(|i| i.target.clone()).collect();
        let note = match (items.len(), &self.st.borrow().view) {
            (0, _) => "Nothing here matches.".to_string(),
            (n, View::Find(_)) if n >= 5000 => "Showing the first 5,000 matches.".into(),
            (n, View::Find(_) | View::Tag(_)) => format!("{} listed", n_files(n as u64)),
            _ => String::new(),
        };
        ui.set_list_note(note.into());
        let rows = items
            .iter()
            .map(|i| Row {
                name: i.name.as_str().into(),
                files: i.files.map(num).unwrap_or_default().into(),
                size: if matches!(i.target, Target::Lost(..)) { "".into() } else { human(i.size).into() },
                copies: i.copies.to_string().into(),
                places: i.places.to_string().into(),
                modified: i.modified.as_str().into(),
                below: i.below,
                cells: Default::default(),
            })
            .collect();
        ui.set_rows(model(rows));
    }

    /// The volumes gone from the map in "If I wipe it?".
    fn wiped(&self) -> Vec<i64> {
        let st = self.st.borrow();
        let Some(id) = st.wiped else { return Vec::new() };
        let device = st.vols.iter().find(|v| v.id == id).map(|v| v.device);
        let whole = self.ui().get_whole_disk();
        st.vols.iter().filter(|v| v.id == id || (whole && Some(v.device) == device)).map(|v| v.id).collect()
    }

    fn show_map(&self, dir: &[u8]) {
        let ui = self.ui();
        ui.set_list_note("".into());
        let (map, wiped, what_if) = (self.st.borrow().map.clone(), self.wiped(), self.st.borrow().wiped);
        let Some(map) = map else {
            self.st.borrow_mut().targets.clear();
            ui.set_rows(model(Vec::new()));
            ui.set_columns(model(Vec::new()));
            if self.st.borrow().vols.is_empty() {
                self.banner(0, "No drives yet", "Click \"Add a drive…\" to catalog your first one.");
            } else {
                self.banner(0, "Reading the ledger…", "");
            }
            return;
        };
        match what_if {
            Some(id) => self.show_verdict(id),
            None => {
                let t = map.totals();
                let mut text = format!("{} of {} are below your copy policy.", num(t.below), n_files(t.files));
                if t.corrupt > 0 {
                    text += &format!(" {} corrupt with no good copy left.", num(t.corrupt));
                }
                if t.below == 0 {
                    self.banner(1, "Every file has enough copies", &format!("{} checked against your copy policy.", n_files(t.files)));
                } else if t.once > 0 {
                    let exist = if t.once == 1 { "exists" } else { "exist" };
                    self.banner(2, &format!("{} {exist} only once", n_files(t.once)), &text);
                } else {
                    self.banner(2, &format!("{} below policy", n_files(t.below)), &text);
                }
                ui.set_banner_copy(t.below > 0);
            }
        }
        {
            let st = self.st.borrow();
            let columns = map
                .vols
                .iter()
                .map(|v| Column {
                    name: v.label.as_str().into(),
                    note: st.vols.iter().find(|o| o.id == v.id).map(|o| o.scanned.as_str()).unwrap_or_default().into(),
                    wiped: wiped.contains(&v.id),
                })
                .collect();
            ui.set_columns(model(columns));
        }
        let f = self.filter();
        let rows = map.rows(dir, &wiped, |c, l, b| f.keep(c, l, b));
        if rows.is_empty() {
            ui.set_list_note("Nothing here matches.".into());
        }
        let shown = rows
            .iter()
            .map(|r| Row {
                name: if r.name.is_empty() { "Files in this folder".into() } else { format!("{}/", lossy(&r.name)).into() },
                files: num(r.files).into(),
                size: human(r.bytes).into(),
                copies: r.copies.to_string().into(),
                places: r.places.to_string().into(),
                modified: "".into(),
                below: r.below > 0,
                cells: model(r.cells.iter().zip(&map.vols).map(|(c, v)| cell(c, r.files, wiped.contains(&v.id))).collect()),
            })
            .collect();
        ui.set_rows(model(shown));
        let mut st = self.st.borrow_mut();
        st.targets = rows.iter().map(|r| if r.name.is_empty() { Target::Folder(dir.to_vec(), true) } else { Target::Folder(join(dir, &r.name), false) }).collect();
        st.map_rows = rows;
    }

    /// Can this drive be wiped? Only `retire` decides; until it has, say so.
    fn show_verdict(&self, id: i64) {
        let ui = self.ui();
        let (label, shared, hidden) = {
            let st = self.st.borrow();
            let Some(v) = st.vols.iter().find(|v| v.id == id) else { return };
            (v.label.clone(), st.vols.iter().any(|o| o.device == v.device && o.id != id), v.hidden)
        };
        let whole = shared && ui.get_whole_disk();
        let what = if whole { format!("the whole disk of {label}") } else { label };
        let known = self.st.borrow().checks.get(&(id, whole)).cloned();
        let Some(p) = known else {
            self.banner(0, &format!("Checking whether {what} can be wiped…"), "Looking up every file's other copies.");
            ui.set_shared_disk(shared);
            self.bg(
                Slot::Check,
                move |p| retire::check(&p.ledger()?, &p.policy()?, id, &retire::Opts { whole_disk: whole, ..RETIRE }),
                move |ctx, r| match r {
                    Ok(p) => {
                        ctx.st.borrow_mut().checks.insert((id, whole), Arc::new(p));
                        ctx.show_verdict(id);
                    }
                    Err(e) => ctx.banner(3, "Can't check this drive", &format!("{e:#}")),
                },
            );
            return;
        };
        let (kind, title, text) = verdict(&p, &what);
        self.banner(kind, &title, &text);
        ui.set_shared_disk(shared);
        ui.set_banner_details(kind != 1);
        // Offered on the map; the drive's own page has the button already. A drive catalogued
        // without hidden files needs that changed first, which is done there too.
        ui.set_banner_rescan(!p.stale_volumes.is_empty() && hidden && ui.get_is_map());
    }

    fn clear_selection(&self) {
        let ui = self.ui();
        self.cancel(Slot::Details);
        ui.set_entry_row(-1);
        self.show_details("", "", None);
    }

    fn show_details(&self, name: &str, info: &str, d: Option<Details>) {
        let ui = self.ui();
        let d = d.unwrap_or(Details { status: String::new(), kind: 0, places: Vec::new() });
        ui.set_sel_name(name.into());
        ui.set_sel_info(info.into());
        ui.set_sel_status(d.status.into());
        ui.set_sel_kind(d.kind);
        ui.set_sel_places(model(d.places.into_iter().map(|(drive, path, note, bad)| Place { drive: drive.into(), path: path.into(), note: note.into(), bad }).collect()));
        ui.set_sel_open(false);
    }

    fn select(&self, row: i32) {
        self.cancel(Slot::Details);
        let Some(target) = self.st.borrow().targets.get(row as usize).cloned() else { return };
        let ui = self.ui();
        match target {
            Target::Folder(dir, loose) => {
                let st = self.st.borrow();
                let (Some(r), Some(map)) = (st.map_rows.get(row as usize), &st.map) else { return };
                let places = map
                    .vols
                    .iter()
                    .zip(&r.cells)
                    .filter(|(_, c)| c.files > 0)
                    .map(|(v, c)| {
                        let held = if c.files == r.files { format!("all {}", n_files(r.files)) } else { format!("{} of {}", num(c.files), n_files(r.files)) };
                        let bad = if c.corrupt > 0 { format!(", {} corrupt", num(c.corrupt)) } else { String::new() };
                        (v.label.clone(), String::new(), format!("{}, {held}{bad}", place(&v.location)), c.corrupt > 0)
                    })
                    .collect();
                let status = if r.below > 0 { format!("{} of {} below policy", num(r.below), n_files(r.files)) } else { format!("Meets policy: at least {}", n_copies(r.copies)) };
                let status = if st.wiped.is_some() { format!("After wiping: {}{}", status[..1].to_lowercase(), &status[1..]) } else { status };
                let info = format!("{}, {}", n_files(r.files), human(r.bytes));
                let name = if loose { format!("Files in /{}", lossy(&dir)) } else { format!("/{}", lossy(&dir)) };
                self.show_details(&name, &info, Some(Details { status, kind: if r.below > 0 { 2 } else { 1 }, places }));
                ui.set_sel_open(true);
            }
            Target::At { vol, path, dir } => {
                let label = self.st.borrow().vols.iter().find(|v| v.id == vol).map(|v| v.label.clone()).unwrap_or_default();
                let name = lossy(path.rsplit(|&c| c == b'/').next().unwrap_or(&path));
                let info = format!("{label}:/{}", lossy(&path));
                self.show_details(&name, &info, Some(Details { status: "Looking for copies…".into(), kind: 0, places: Vec::new() }));
                ui.set_sel_open(dir);
                self.bg(
                    Slot::Details,
                    move |p| load_details(p, vol, &path, dir),
                    move |ctx, r| {
                        let d = r.unwrap_or_else(|e| Details { status: format!("{e:#}"), kind: 2, places: Vec::new() });
                        ctx.show_details(&name, &info, Some(d));
                        ctx.ui().set_sel_open(dir);
                    },
                );
            }
            Target::Lost(seen, hash) => {
                let r = self.paths.ledger().and_then(|db| load_copies(&db, &self.paths.policy()?, &hash));
                let mut d = r.unwrap_or_else(|e| Details { status: format!("{e:#}"), kind: 2, places: Vec::new() });
                d.status = "No copy left on any drive".into();
                self.show_details(&seen, "Where it was when it was tagged", Some(d));
            }
        }
    }

    fn open(&self, row: i32) {
        let Some(target) = self.st.borrow().targets.get(row as usize).cloned() else { return };
        match target {
            Target::Folder(dir, false) => self.go(View::Map(dir)),
            Target::Folder(dir, true) => match self.holder(&dir) {
                Ok(Some(id)) => self.go(View::Drive(id, dir)),
                Ok(None) => {}
                Err(e) => self.status(format!("{e:#}")),
            },
            Target::At { vol, path, dir: true } => self.go(View::Drive(vol, path)),
            _ => {}
        }
    }

    /// The biggest volume with files directly in `dir`: the one that named the folder on the map.
    fn holder(&self, dir: &[u8]) -> Result<Option<i64>> {
        let Some(map) = self.st.borrow().map.clone() else { return Ok(None) };
        let mut vols: Vec<_> = map.vols.iter().collect();
        vols.sort_by_key(|v| std::cmp::Reverse(v.files));
        let db = self.paths.ledger()?;
        for v in vols {
            if query::ls_rows(&db, v.id, dir, |p, _, _| (parent(p) == dir).then_some(false)).is_ok_and(|r| !r.is_empty()) {
                return Ok(Some(v.id));
            }
        }
        Ok(None)
    }

    fn up(&self) {
        let view = self.st.borrow().view.clone();
        match view {
            View::Map(d) => self.go(View::Map(parent(&d))),
            View::Drive(id, d) => self.go(View::Drive(id, parent(&d))),
            _ => {}
        }
    }

    /// The drive on screen, or the one in "If I wipe it?".
    fn drive(&self) -> Option<i64> {
        let st = self.st.borrow();
        if let View::Drive(id, _) = st.view { Some(id) } else { st.wiped }
    }

    /// A field of the drive in question.
    fn of_drive<T>(&self, f: impl Fn(&Vol) -> T) -> Option<T> {
        let id = self.drive()?;
        self.st.borrow().vols.iter().find(|v| v.id == id).map(f)
    }

    fn rescan(&self, hidden: bool) {
        let Some((root, cloud)) = self.of_drive(|v| (v.root.clone(), v.cloud)) else { return };
        if !cloud && !Path::new(&root).is_dir() {
            return self.status(format!("{root} is not mounted; plug the drive in first"));
        }
        // The checkbox mirrors the volume's setting (see `go`), so unticking it turns hidden
        // files off: already-catalogued ones are marked gone.
        self.run(vec!["scan".into(), root, if hidden { "--hidden" } else { "--no-hidden" }.into()]);
    }

    /// Runs `plimsoll ARGS…` in the background; stderr's last line is the status, the rest the report.
    fn run(&self, args: Vec<String>) {
        let ui = self.ui();
        let copying = args[0] == "copy-at-risk";
        let changes = !args.iter().any(|a| a == "--dry-run");
        ui.set_busy(true);
        ui.set_has_report(false);
        let title = format!("plimsoll {}", args.join(" "));
        ui.set_report_title(title.into());
        if copying {
            ui.set_copy_report("Working…".into());
        }
        let (handle, cli, running, paths) = (self.ui.clone(), self.cli.clone(), self.running.clone(), self.paths.clone());
        std::thread::spawn(move || {
            let status = |s: String| {
                let _ = handle.upgrade_in_event_loop(move |ui| ui.set_status(s.into()));
            };
            let finish = |verdict: String, report: String, look: bool| {
                let _ = handle.upgrade_in_event_loop(move |ui| {
                    ui.set_busy(false);
                    ui.set_busy_note("".into());
                    if changes {
                        CTX.with_borrow(|c| c.clone()).expect("set before the event loop").reload();
                    }
                    ui.set_status(verdict.into());
                    if copying {
                        ui.set_copy_report(report.into());
                    } else {
                        ui.set_report(report.into());
                        ui.set_has_report(true);
                        if look && ui.get_dialog() == 0 {
                            ui.set_dialog(3);
                        }
                    }
                });
            };
            // The same ledger and policy as this window, however it was told about them.
            let child = Command::new(&cli)
                .args(&args)
                .env("PLIMSOLL_DB", &paths.db)
                .env("PLIMSOLL_POLICY", &paths.policy)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => {
                    let e = format!("cannot run {}: {e}", cli.display());
                    return finish(e.clone(), e, true);
                }
            };
            let mut out = child.stdout.take().expect("piped");
            let out = std::thread::spawn(move || {
                let mut s = String::new();
                let _ = out.read_to_string(&mut s);
                s
            });
            let (mut err, mut log, mut line) = (child.stderr.take().expect("piped"), String::new(), Vec::new());
            *running.lock().unwrap() = Some(child);
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = err.read(&mut buf) {
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        let l = String::from_utf8_lossy(&line).replace("\x1b[K", "");
                        if !l.trim().is_empty() {
                            if b == b'\n' {
                                log.push_str(&l);
                                log.push('\n');
                            }
                            status(l);
                        }
                        line.clear();
                    } else {
                        line.push(b);
                    }
                }
            }
            let child = running.lock().unwrap().take();
            let code = match child.map(|mut c| c.wait()) {
                Some(Ok(s)) if s.code().is_none() => -2, // killed by a signal: Stop
                Some(Ok(s)) => s.code().unwrap_or(-1),
                _ => -1,
            };
            let verdict = match code {
                -2 => "Stopped. The next run picks up where it left off.".to_string(),
                0 => "Done".to_string(),
                1 => "Done: problems found".to_string(),
                3 => "Failed".to_string(),
                c => format!("Finished with errors (exit {c})"),
            };
            finish(verdict, format!("{log}{}", out.join().unwrap_or_default()), !matches!(code, 0 | -2));
        });
    }

    fn tag(&self, name: SharedString, add: bool) {
        let Some(target) = self.st.borrow().targets.get(self.ui().get_entry_row() as usize).cloned() else { return };
        let vols: Vec<i64> = self.st.borrow().vols.iter().map(|v| v.id).collect();
        let r = self.paths.ledger().and_then(|mut db| {
            let (hashes, unhashed) = match target {
                Target::At { vol, path, .. } => tags::hashes_at(&db, vol, &path)?,
                // The same folder on every drive that has it.
                Target::Folder(dir, loose) => {
                    let (mut all, mut skipped) = (Vec::new(), 0);
                    for v in vols {
                        let Ok((h, u)) = tags::hashes_at(&db, v, &dir) else { continue }; // not on this drive
                        all.extend(h);
                        skipped += u;
                    }
                    if loose {
                        let here = lossy(&dir);
                        all.retain(|(_, seen)| seen.split_once(":/").is_some_and(|(_, p)| p.rsplit_once('/').map_or("", |(d, _)| d) == here));
                    }
                    (all, skipped)
                }
                Target::Lost(seen, hash) => (vec![(hash, seen)], 0),
            };
            Ok((tags::set(&mut db, &name, &hashes, add)?, unhashed))
        });
        let verb = if add { "Tagged" } else { "Untagged" };
        let done = match r {
            Ok((n, 0)) => format!("{verb} {} as \"{name}\"", n_files(n as u64)),
            Ok((n, u)) => format!("{verb} {} as \"{name}\"; {u} not hashed yet were skipped", n_files(n as u64)),
            Err(e) => format!("{e:#}"),
        };
        self.st.borrow_mut().lists.retain(|(v, _), _| !matches!(v, View::Tag(_)));
        self.show_nav();
        if matches!(self.st.borrow().view, View::Tag(_)) {
            self.show();
        }
        self.status(done);
    }

    fn forget(&self) {
        let Some((label, uuid)) = self.of_drive(|v| (v.label.clone(), v.uuid.clone())) else { return };
        let yes = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Forget drive")
            .set_description(format!(
                "Remove \"{label}\" and its catalogued files from the ledger?\n\n\
                 Files on the drive are not touched. Its copies stop counting \
                 towards other files' policies until you scan it again."
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if yes != rfd::MessageDialogResult::Yes {
            return;
        }
        // By UUID: labels needn't be unique. Run by the CLI in the background so the
        // window stays responsive (big volumes take a while to delete).
        self.ui().set_busy_note(format!("Forgetting \"{label}\"…\n\nThis can take a while for large drives.").into());
        self.run(vec!["forget".into(), uuid]);
    }

    fn export(&self) {
        let Some((id, label)) = self.of_drive(|v| (v.id, v.label.clone())) else { return };
        let Some(file) = rfd::FileDialog::new().set_file_name(format!("{label}.csv")).save_file() else { return };
        let r = self.paths.ledger().and_then(|db| {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&file)?);
            query::export(&db, Some(id), &mut w)?;
            Ok(std::io::Write::flush(&mut w)?)
        });
        self.status(match r {
            Ok(()) => format!("Exported {label} to {}", file.display()),
            Err(e) => format!("{e:#}"),
        });
    }

    fn set_location(&self, loc: &str) {
        let Some(id) = self.drive() else { return };
        let loc = Some(loc.trim()).filter(|s| !s.is_empty());
        let r = self.paths.ledger().and_then(|db| {
            Ok(db.execute("UPDATE device SET location = ?2 WHERE id = (SELECT device_id FROM volume WHERE id = ?1)", params![id, loc])?)
        });
        match r {
            Ok(_) => self.reload(),
            Err(e) => self.status(format!("{e:#}")),
        }
    }
}

/// One drive's share of a map row.
fn cell(c: &map::Cell, files: u64, wiped: bool) -> Cell {
    let (kind, text) = if c.files == 0 {
        (0, String::new())
    } else if wiped {
        (3, "Wiped".into())
    } else if c.corrupt > 0 {
        (4, format!("{} corrupt", num(c.corrupt)))
    } else {
        let text = if c.only == files {
            "Only copy".into()
        } else if c.only > 0 {
            format!("{} only here", num(c.only))
        } else if c.files == files {
            format!("All {}", num(files))
        } else {
            format!("{} of {}", num(c.files), num(files))
        };
        (if c.below > 0 { 2 } else { 1 }, text)
    };
    Cell { text: text.into(), kind }
}

/// (banner kind, title, text). "Can't say yet" when nothing would be lost as far as the
/// ledger knows, but it doesn't know enough.
fn verdict(p: &retire::Problems, what: &str) -> (i32, String, String) {
    if p.safe() {
        return (1, format!("{what} is safe to wipe"), "Every file keeps its required copies elsewhere, recently verified.".into());
    }
    let (gone, short) = (p.gone as u64, (p.short.len() - p.gone) as u64);
    let mut why = Vec::new();
    if gone > 0 {
        why.push(format!("{} would be lost.", n_files(gone)));
    }
    if short > 0 {
        why.push(format!("{} would have too few copies.", n_files(short)));
    }
    if !p.lost.is_empty() {
        why.push(format!("{} corrupt with no good copy anywhere.", n_files(p.lost.len() as u64)));
    }
    if !why.is_empty() {
        return (3, format!("Don't wipe {what}"), why.join(" "));
    }
    why.extend(p.stale_volumes.iter().map(|s| format!("{s}.")));
    if !p.unhashed.is_empty() {
        why.push(format!("{} not hashed yet.", n_files(p.unhashed.len() as u64)));
    }
    if !p.stale.is_empty() {
        why.push(format!("{} rely on copies not verified in {} days.", n_files(p.stale.len() as u64), RETIRE.max_age_days));
    }
    (2, format!("Can't say yet if {what} can be wiped"), why.join(" "))
}

fn main() -> Result<()> {
    let ui = App::new()?;
    let commit = env!("PLIMSOLL_COMMIT");
    ui.set_version(if commit.is_empty() { concat!("v", env!("CARGO_PKG_VERSION")).into() } else { format!("v{} ({commit})", env!("CARGO_PKG_VERSION")).into() });
    // The renderer doesn't resolve the generic "monospace"; name a font each OS ships.
    let mono = if cfg!(target_os = "macos") { "Menlo" } else if cfg!(windows) { "Consolas" } else { "DejaVu Sans Mono" };
    ui.global::<Mono>().set_family(mono.into());

    let env = |var: &str, default: fn() -> PathBuf| std::env::var_os(var).map(PathBuf::from).unwrap_or_else(default);
    let ctx = Rc::new(Ctx {
        ui: ui.as_weak(),
        paths: Paths { db: env("PLIMSOLL_DB", store::default_path), policy: env("PLIMSOLL_POLICY", accounting::default_policy_path) },
        cli: std::env::current_exe()?.with_file_name("plimsoll"),
        st: RefCell::new(State {
            vols: Vec::new(),
            nav: Vec::new(),
            view: View::Map(Vec::new()),
            wiped: None,
            map: None,
            map_rows: Vec::new(),
            targets: Vec::new(),
            lists: HashMap::new(),
            checks: HashMap::new(),
        }),
        latest: Default::default(),
        running: Default::default(),
    });
    CTX.set(Some(ctx.clone()));
    ctx.reload();

    // `on!(callback(args) => |ctx| body)`: every handler starts from the same context.
    macro_rules! on {
        ($on:ident, |$c:ident $(, $arg:ident)*| $body:expr) => {{
            let $c = ctx.clone();
            ui.$on(move |$($arg),*| { $body; });
        }};
    }
    on!(on_nav_picked, |c, i| {
        let view = c.st.borrow().nav.get(i as usize).cloned().flatten();
        if let Some(v) = view {
            c.st.borrow_mut().wiped = None;
            c.go(v);
        }
    });
    on!(on_find, |c, pattern| {
        let p = pattern.trim();
        c.go(if p.is_empty() { View::Map(Vec::new()) } else { View::Find(p.into()) })
    });
    on!(on_filter_changed, |c| c.show());
    on!(on_go, |c, loc| {
        let loc = loc.trim();
        if loc.is_empty() || loc.starts_with('/') {
            c.go(View::Map(loc.trim_matches('/').as_bytes().to_vec()));
        } else {
            match c.paths.ledger().and_then(|db| query::resolve_location(&db, loc)) {
                Ok((id, _, dir)) => c.go(View::Drive(id, dir)),
                Err(e) => c.status(format!("{e:#}")),
            }
        }
    });
    on!(on_up, |c| c.up());
    on!(on_open, |c, row| c.open(row));
    on!(on_select, |c, row| c.select(row));
    on!(on_wipe, |c, i| {
        let id = c.st.borrow().map.as_ref().and_then(|m| m.vols.get(i as usize)).map(|v| v.id);
        let on = c.wiped().contains(&id.unwrap_or(-1));
        c.st.borrow_mut().wiped = if on { None } else { id };
        c.show();
    });
    on!(on_whole_disk_changed, |c| {
        if c.ui().get_is_map() { c.show() } else if let Some(id) = c.drive() { c.show_verdict(id) }
    });
    on!(on_wipe_details, |c| {
        let Some(id) = c.drive() else { return };
        let ui = c.ui();
        let whole = ui.get_shared_disk() && ui.get_whole_disk();
        let Some(p) = c.st.borrow().checks.get(&(id, whole)).cloned() else { return };
        let mut out = Vec::new();
        if let Err(e) = retire::report(&p, &RETIRE, &mut out) {
            out.extend(format!("\nerror: {e:#}").into_bytes());
        }
        ui.set_report_title("Can this drive be wiped?".into());
        ui.set_report(lossy(&out).into());
        ui.set_has_report(false); // the last run's output is gone from the dialog
        ui.set_dialog(3);
    });
    on!(on_rescan_asked, |c| {
        let hidden = c.of_drive(|v| v.hidden).unwrap_or(false);
        c.rescan(hidden)
    });
    on!(on_rescan, |c, hidden| c.rescan(hidden));
    on!(on_verify, |c| {
        let Some((root, cloud)) = c.of_drive(|v| (v.root.clone(), v.cloud)) else { return };
        if cloud {
            c.status("Cloud copies are checked by rescanning (provider hashes)")
        } else if !Path::new(&root).is_dir() {
            c.status(format!("{root} is not mounted; plug the drive in first"))
        } else {
            c.run(vec!["verify".into(), root])
        }
    });
    on!(on_set_location, |c, loc| c.set_location(&loc));
    on!(on_export, |c| c.export());
    on!(on_forget, |c| c.forget());
    on!(on_tag, |c, name, add| c.tag(name, add));
    on!(on_show_report, |c| c.ui().set_dialog(3));
    on!(on_stop, |c| {
        if let Some(child) = c.running.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    });
    on!(on_pick_folder, |c| {
        if let Some(dir) = rfd::FileDialog::new().set_title("Drive or folder to catalog").pick_folder() {
            c.ui().set_scan_path(dir.to_string_lossy().into_owned().into());
        }
    });
    on!(on_scan_new, |c, path, label, hidden| {
        // Unticked sends nothing: new volumes skip hidden files, known ones keep their setting.
        let mut a = vec!["scan".to_string(), path.to_string()];
        if hidden {
            a.push("--hidden".into());
        }
        if !label.trim().is_empty() {
            a.extend(["--label".into(), label.trim().to_string()]);
        }
        c.run(a)
    });
    on!(on_pick_copy_dest, |c| {
        if let Some(dir) = rfd::FileDialog::new().set_title("Folder on another drive for the copies").pick_folder() {
            let ui = c.ui();
            ui.set_copy_dest(dir.to_string_lossy().into_owned().into());
            ui.set_copy_previewed(false);
        }
    });
    on!(on_copy_at_risk, |c, dest, min, really| {
        // The confirmation is the preview: Copy now is enabled only after one, for this folder.
        c.ui().set_copy_previewed(!really);
        let mut a = vec!["copy-at-risk".to_string(), dest.to_string(), "--min-size".into(), min.to_string()];
        a.push(if really { "--yes" } else { "--dry-run" }.into());
        c.run(a)
    });

    // --- Tutorial: shown until finished or skipped once ---
    let tour_marker = store::xdg("XDG_CONFIG_HOME", ".config").join("plimsoll/tutorial-done");
    if !tour_marker.exists() {
        ui.invoke_show_step(0);
    }
    ui.on_tour_done(move || {
        // ponytail: a failed write just means the tutorial shows again next launch
        let _ = tour_marker.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(&tour_marker, "");
    });

    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_is_safe_only_when_retire_is() {
        let s = |n: usize| vec!["x".to_string(); n];
        assert_eq!(verdict(&retire::Problems::default(), "A").0, 1);
        let p = retire::Problems { short: s(3), gone: 1, stale_volumes: s(1), ..Default::default() };
        assert_eq!(verdict(&p, "A"), (3, "Don't wipe A".into(), "1 file would be lost. 2 files would have too few copies.".into()));
        for p in [
            retire::Problems { stale_volumes: s(1), ..Default::default() },
            retire::Problems { stale: s(1), ..Default::default() },
            retire::Problems { unhashed: s(1), ..Default::default() },
        ] {
            assert_eq!(verdict(&p, "A").0, 2);
        }
        assert_eq!(verdict(&retire::Problems { lost: s(1), ..Default::default() }, "A").0, 3);
    }

    #[test]
    fn filters_and_numbers() {
        let f = |copies, places, below| Filter { copies, places, below };
        assert!(f(0, 0, false).keep(9, 9, false));
        assert!(f(1, 0, false).keep(0, 0, true) && !f(1, 0, false).keep(1, 1, true));
        assert!(f(5, 0, false).keep(7, 1, false) && !f(5, 0, false).keep(3, 1, false));
        assert!(f(0, 3, false).keep(4, 5, false) && !f(0, 1, false).keep(4, 2, false));
        assert!(!f(0, 0, true).keep(2, 1, false));
        assert_eq!((num(999), num(1000), num(1234567)), ("999".into(), "1,000".into(), "1,234,567".into()));
        assert_eq!((parent(b"a/b/c"), parent(b"a")), (b"a/b".to_vec(), Vec::new()));
    }
}
