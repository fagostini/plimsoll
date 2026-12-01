//! Desktop app: the CLI's flows (volumes, scan, verify, browse, find, copies,
//! location, at-risk, retire, export) on top of the same library.
//! Scans and verifies run as `plimsoll` child processes, like `plimsoll watch`.

use anyhow::{Context, Result};
use plimsoll::{accounting, query, retire, store, tags};
use rusqlite::{Connection, OptionalExtension, params};
use slint::{Model, ModelRc, SharedString, StandardListViewItem, VecModel};
use std::cell::RefCell;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;

slint::slint! {
    #[edition = "1.19"]
    import { Button, LineEdit, StandardTableView, TabWidget, ComboBox, CheckBox, ScrollView, StandardListView, HorizontalBox, VerticalBox, Palette } from "std-widgets.slint";

    export global Mono {
        in property <string> family: "monospace";
    }

    component Report inherits ScrollView {
        in property <string> text;
        content-width: max(self.width, t.preferred-width + 16px);
        content-height: max(self.height, t.preferred-height + 16px);
        t := Text { x: 8px; y: 8px; text: root.text; font-family: Mono.family; }
    }

    export component App inherits Window {
        title: "Plimsoll";
        icon: @image-url("../../data/io.github.fagostini.Plimsoll.svg");
        preferred-width: 1100px;
        preferred-height: 720px;

        in property <string> status;
        in property <string> version;
        in property <bool> busy;
        in property <string> busy-note;  // non-empty: modal "please wait" while busy; run() clears it when done
        in property <[string]> volume-names;      // for the combo boxes; index 0 = "All volumes"

        // Volumes
        in property <[[StandardListViewItem]]> volumes;
        in-out property <int> vol-row: -1;
        in property <string> vol-report;
        in-out property <string> location-text;
        in-out property <string> scan-path;
        in-out property <string> scan-label;
        in-out property <bool> scan-hidden;
        callback refresh();
        callback pick-folder();
        callback scan-new(string, string, bool);
        callback rescan(int, bool);
        callback verify(int);
        callback set-location(int, string);
        callback export(int);
        callback forget(int);
        callback stop();
        callback vol-selected(int);

        // Browse
        in-out property <string> where;
        in-out property <string> pattern;
        in property <[[StandardListViewItem]]> entries;
        in-out property <int> entry-row: -1;
        in property <string> details;
        callback go(string);
        callback up();
        callback open(int);
        callback find(string);
        callback entry-selected(int);
        in-out property <int> copies-filter;  // 0 = any, then 0, 1, 2, 3, 4+ copies
        in-out property <int> places-filter;  // 0 = any, then 1, 2, 3+ places
        callback filter-changed();
        in-out property <string> tag-name;
        callback tag(int, string, bool);  // row, tag, add (false = remove)

        // At risk
        in-out property <int> risk-volume: 0;
        in-out property <string> min-size: "1";
        in-out property <bool> per-file;
        in property <string> risk-report;
        callback at-risk(int, string, bool);
        in-out property <string> copy-dest;
        in-out property <bool> copy-previewed;  // Copy now only after a preview of this destination
        callback pick-copy-dest();
        callback copy-at-risk(string, string, bool);  // dest, min size, really copy (false = preview)

        // Tags
        in property <[StandardListViewItem]> tag-names;
        in-out property <int> tag-row: -1;
        in property <string> tag-report;
        callback show-tags();
        callback tag-selected(int);

        // Retire
        in-out property <int> retire-volume: 1;
        in-out property <bool> whole-disk;
        in property <string> retire-verdict;
        in property <bool> retire-safe;
        in property <string> retire-report;
        callback retire(int, bool);

        // Tutorial: -1 = hidden. Each step switches to the tab it talks about.
        in-out property <int> tour-step: -1;
        callback tour-done();
        property <[{title: string, body: string, tab: int}]> steps: [
            { tab: 0, title: "Welcome to Plimsoll",
              body: "Plimsoll keeps a catalog of every file on every drive you own.\n\nIt tells you:\n•  where the copies of a file are\n•  which files exist only once\n•  whether a drive is safe to wipe\n\nIt never changes, moves or deletes your files." },
            { tab: 0, title: "1. Catalog a drive",
              body: "•  Plug in a drive and click Choose…\n•  Optionally give it a label\n•  Tick Include hidden files to catalog dot-files (needed before Retire can call a drive safe)\n•  Click Scan\n\nRepeat for every drive, phone or cloud folder you own." },
            { tab: 0, title: "2. Keep the catalog current",
              body: "Select a drive in the table, then:\n\n•  Rescan: picks up changes\n•  Verify: catches silent corruption\n•  Set location: home, offsite…" },
            { tab: 1, title: "3. Browse and find",
              body: "Works even with the drives unplugged.\n\n•  Double-click a folder to open it\n•  Select a file to see all its copies\n•  Find searches every drive by name\n•  Tag a file or folder: the tag follows every copy (see the Tags tab)" },
            { tab: 2, title: "4. Files at risk",
              body: "Click Check to list files with too few copies.\n\nThe default is 2 copies of everything. Change it in ~/.config/plimsoll/policy.toml.\n\nTo fix them, choose a folder on another drive, click Preview copies, then Copy now." },
            { tab: 3, title: "5. Can I wipe this drive?",
              body: "Pick a drive and click Check.\n\nIt says \"Safe to wipe\" only if every file has enough copies elsewhere." },
            { tab: 0, title: "You're set",
              body: "Start by cataloguing your first drive.\n\nReopen this tutorial any time with the ? button, bottom right." },
        ];
        public function show-step(i: int) {
            root.tour-step = i;
            tabs.current-index = root.steps[i].tab;
        }
        function end-tour() {
            root.tour-step = -1;
            root.tour-done();
        }

        VerticalBox {
            tabs := TabWidget {
                Tab {
                    title: "Volumes";
                    VerticalBox {
                        StandardTableView {
                            vertical-stretch: 2;
                            columns: [{ title: "Label" }, { title: "FS" }, { title: "Files" }, { title: "Size" },
                                      { title: "Last scan" }, { title: "Location" }, { title: "UUID" }, { title: "Device" }];
                            rows: root.volumes;
                            current-row <=> root.vol-row;
                            current-row-changed(i) => { root.vol-selected(i); }
                        }
                        HorizontalBox {
                            Button { text: "Rescan"; enabled: root.vol-row >= 0 && !root.busy; clicked => { root.rescan(root.vol-row, root.scan-hidden); } }
                            Button { text: "Verify"; enabled: root.vol-row >= 0 && !root.busy; clicked => { root.verify(root.vol-row); } }
                            Button { text: "Stop"; enabled: root.busy; clicked => { root.stop(); } }
                            Button { text: "Export CSV…"; enabled: root.vol-row >= 0; clicked => { root.export(root.vol-row); } }
                            Button { text: "Forget…"; enabled: root.vol-row >= 0 && !root.busy; clicked => { root.forget(root.vol-row); } }
                            LineEdit { placeholder-text: "Location (home, offsite…)"; text <=> root.location-text; enabled: !root.busy; }
                            Button { text: "Set location"; enabled: root.vol-row >= 0 && !root.busy; clicked => { root.set-location(root.vol-row, root.location-text); } }
                        }
                        HorizontalBox {
                            LineEdit { placeholder-text: "Drive or folder to catalog, or rclone REMOTE:path"; text <=> root.scan-path; enabled: !root.busy; }
                            Button { text: "Choose…"; enabled: !root.busy; clicked => { root.pick-folder(); } }
                            LineEdit { placeholder-text: "Label (optional)"; text <=> root.scan-label; width: 180px; enabled: !root.busy; }
                            CheckBox { text: "Include hidden files"; checked <=> root.scan-hidden; enabled: !root.busy; }
                            Button { text: "Scan"; primary: true; enabled: root.scan-path != "" && !root.busy; clicked => { root.scan-new(root.scan-path, root.scan-label, root.scan-hidden); } }
                        }
                        Report { text: root.vol-report; vertical-stretch: 1; }
                    }
                }
                Tab {
                    title: "Browse";
                    VerticalBox {
                        HorizontalBox {
                            Button { text: "Up"; clicked => { root.up(); } }
                            LineEdit { placeholder-text: "VOLUME:/path"; text <=> root.where; accepted(s) => { root.go(s); } }
                            LineEdit { placeholder-text: "Find: *.jpg, IMG_2014*, Photos/**/*.cr2"; text <=> root.pattern; accepted(s) => { root.find(s); } width: 320px; }
                            Button { text: "Find"; clicked => { root.find(root.pattern); } }
                            ComboBox { model: ["Any copies", "0 copies", "1 copy", "2 copies", "3 copies", "4+ copies"]; current-index <=> root.copies-filter; selected => { root.filter-changed(); } }
                            ComboBox { model: ["Any places", "1 place", "2 places", "3+ places"]; current-index <=> root.places-filter; selected => { root.filter-changed(); } }
                        }
                        StandardTableView {
                            vertical-stretch: 2;
                            columns: [{ title: "Name", min-width: 420px }, { title: "Size" }, { title: "Files" }, { title: "Copies" }, { title: "Places" }, { title: "Modified", min-width: 160px }];
                            rows: root.entries;
                            current-row <=> root.entry-row;
                            current-row-changed(i) => { root.entry-selected(i); }
                            row-pointer-event(i, e, p) => { if e.kind == PointerEventKind.down && e.button == PointerEventButton.left { root.open(i); } }
                        }
                        HorizontalBox {
                            Text { text: "Double-click a folder to open it; select a file or folder to see its copies. A folder shows the fewest copies among its files."; color: #888; vertical-alignment: center; horizontal-stretch: 1; }
                            LineEdit { placeholder-text: "Tag (taxes, wedding…)"; text <=> root.tag-name; width: 200px; }
                            Button { text: "Tag"; enabled: root.entry-row >= 0 && root.tag-name != ""; clicked => { root.tag(root.entry-row, root.tag-name, true); } }
                            Button { text: "Untag"; enabled: root.entry-row >= 0 && root.tag-name != ""; clicked => { root.tag(root.entry-row, root.tag-name, false); } }
                        }
                        Report { text: root.details; vertical-stretch: 1; }
                    }
                }
                Tab {
                    title: "At risk";
                    VerticalBox {
                        HorizontalBox {
                            ComboBox { model: root.volume-names; current-index <=> root.risk-volume; }
                            Text { text: "Ignore files smaller than"; vertical-alignment: center; }
                            LineEdit { text <=> root.min-size; width: 80px; edited => { root.copy-previewed = false; } }
                            CheckBox { text: "One line per file"; checked <=> root.per-file; }
                            Button { text: "Check"; primary: true; clicked => { root.at-risk(root.risk-volume, root.min-size, root.per-file); } }
                        }
                        HorizontalBox {
                            Text { text: "Make another copy of every file below policy, from plugged-in drives, into"; vertical-alignment: center; }
                            LineEdit { placeholder-text: "Folder on another drive"; text <=> root.copy-dest; enabled: !root.busy; edited => { root.copy-previewed = false; } }
                            Button { text: "Choose…"; enabled: !root.busy; clicked => { root.pick-copy-dest(); } }
                            Button { text: "Preview copies"; enabled: root.copy-dest != "" && !root.busy; clicked => { root.copy-previewed = true; root.copy-at-risk(root.copy-dest, root.min-size, false); } }
                            Button { text: "Copy now"; primary: true; enabled: root.copy-previewed && !root.busy; clicked => { root.copy-previewed = false; root.copy-at-risk(root.copy-dest, root.min-size, true); } }
                            Button { text: "Stop"; enabled: root.busy; clicked => { root.stop(); } }
                        }
                        Report { text: root.risk-report; }
                    }
                }
                Tab {
                    title: "Retire";
                    VerticalBox {
                        Text { text: "Can this drive be wiped? Safe only if every file keeps its required copies elsewhere, recently verified."; wrap: word-wrap; }
                        HorizontalBox {
                            ComboBox { model: root.volume-names; current-index <=> root.retire-volume; }
                            CheckBox { text: "Whole disk (all its partitions)"; checked <=> root.whole-disk; }
                            Button { text: "Check"; primary: true; enabled: root.retire-volume > 0; clicked => { root.retire(root.retire-volume, root.whole-disk); } }
                        }
                        if root.retire-verdict != "": Rectangle {
                            height: 48px;
                            border-radius: 6px;
                            background: root.retire-safe ? #2e7d32 : #c62828;
                            Text { text: root.retire-verdict; color: white; font-size: 18px; font-weight: 700; }
                        }
                        Report { text: root.retire-report; }
                    }
                }
                Tab {
                    title: "Tags";
                    VerticalBox {
                        Text { text: "A tag belongs to the content, so it follows every copy on every drive. Tag files in Browse."; wrap: word-wrap; color: #888; }
                        HorizontalBox {
                            StandardListView {
                                width: 220px;
                                model: root.tag-names;
                                current-item <=> root.tag-row;
                                current-item-changed(i) => { root.tag-selected(i); }
                            }
                            Report { text: root.tag-report; }
                        }
                    }
                }
            }
            HorizontalBox {
                padding: 0;
                Text { text: root.status; color: #888; overflow: elide; vertical-alignment: center; horizontal-stretch: 1; }
                Text { text: root.version; color: #888; vertical-alignment: center; }
                Button { text: "?"; accessible-label: "Tutorial"; enabled: root.tour-step < 0; clicked => { root.show-step(0); } }
            }
        }

        if root.busy && root.busy-note != "": Rectangle {
            x: 0; y: 0; width: root.width; height: root.height;
            background: #000000a0;
            TouchArea { }  // block clicks until the task ends
            Rectangle {
                width: min(440px, parent.width - 32px);
                height: note.preferred-height;
                x: (parent.width - self.width) / 2;
                y: (parent.height - self.height) / 2;
                background: Palette.background;
                border-radius: 8px;
                border-width: 1px;
                border-color: Palette.border;
                note := VerticalBox {
                    padding: 20px;
                    spacing: 12px;
                    Text { text: root.busy-note; wrap: word-wrap; font-size: 15px; }
                    Text { text: root.status; color: #888; overflow: elide; }
                }
            }
        }

        if root.tour-step >= 0: Rectangle {
            x: 0; y: 0; width: root.width; height: root.height;
            background: #000000a0;
            TouchArea { }  // the app underneath stays visible but can't be clicked
            Rectangle {
                width: min(560px, parent.width - 32px);
                height: card.preferred-height;
                x: (parent.width - self.width) / 2;
                y: (parent.height - self.height) / 2;
                background: Palette.background;
                border-radius: 8px;
                border-width: 1px;
                border-color: Palette.border;
                card := VerticalBox {
                    padding: 20px;
                    spacing: 12px;
                    Text { text: "Step " + (root.tour-step + 1) + " of " + root.steps.length; color: #888; }
                    Text { text: root.steps[root.tour-step].title; font-size: 18px; font-weight: 700; }
                    Text { text: root.steps[root.tour-step].body; wrap: word-wrap; font-size: 15px; }
                    HorizontalBox {
                        padding: 0;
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
    }
}

struct Vol {
    id: i64,
    label: String,
    /// What Rescan/Verify read: the path last scanned (a folder, a remote:path), not the whole mount.
    root: String,
    cloud: bool,
}

#[derive(Default)]
struct State {
    vols: Vec<Vol>,
    /// Browsing (volume id, label, dir) — or None while showing find results.
    at: Option<(i64, String, Vec<u8>)>,
    /// Row names: entry names while browsing, full VOLUME:/path for find results.
    names: Vec<String>,
}

fn rows<const N: usize>(rows: impl IntoIterator<Item = [String; N]>) -> ModelRc<ModelRc<StandardListViewItem>> {
    let rows: Vec<_> = rows
        .into_iter()
        .map(|r| ModelRc::new(VecModel::from(r.iter().map(|c| StandardListViewItem::from(c.as_str())).collect::<Vec<_>>())))
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn text(f: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> String {
    let mut out = Vec::new();
    match f(&mut out) {
        Ok(()) => String::from_utf8_lossy(&out).into_owned(),
        Err(e) => format!("{}\nerror: {e:#}", String::from_utf8_lossy(&out)),
    }
}

fn main() -> Result<()> {
    let db_path = std::env::var_os("PLIMSOLL_DB").map(PathBuf::from).unwrap_or_else(store::default_path);
    let policy_path = std::env::var_os("PLIMSOLL_POLICY").map(PathBuf::from).unwrap_or_else(accounting::default_policy_path);
    let cli = std::env::current_exe()?.with_file_name("plimsoll");

    let ui = App::new()?;
    let commit = env!("PLIMSOLL_COMMIT");
    ui.set_version(if commit.is_empty() { concat!("v", env!("CARGO_PKG_VERSION")).into() } else { format!("v{} ({commit})", env!("CARGO_PKG_VERSION")).into() });
    // The renderer doesn't resolve the generic "monospace"; name a font each OS ships.
    let mono = if cfg!(target_os = "macos") { "Menlo" } else if cfg!(windows) { "Consolas" } else { "DejaVu Sans Mono" };
    ui.global::<Mono>().set_family(mono.into());
    let st = Rc::new(RefCell::new(State::default()));
    let ledger = {
        let p = db_path.clone();
        move || -> Result<Connection> {
            anyhow::ensure!(p.exists(), "no ledger yet: catalog a drive with Scan");
            store::open(&p)
        }
    };
    let policy = {
        let p = policy_path.clone();
        move || accounting::Policy::load(&p)
    };

    // --- Volumes ---
    let refresh = {
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move || {
            let ui = ui.unwrap();
            match ledger().and_then(|db| query::volume_rows(&db)) {
                Ok(v) => {
                    let mut s = st.borrow_mut();
                    s.vols = v.iter().map(|(id, r, m)| Vol { id: *id, label: r[0].clone(), root: m.clone(), cloud: r[1].starts_with("rclone:") }).collect();
                    let names: Vec<SharedString> =
                        std::iter::once("All volumes".into()).chain(s.vols.iter().map(|v| v.label.as_str().into())).collect();
                    ui.set_volume_names(ModelRc::new(VecModel::from(names)));
                    ui.set_volumes(rows(v.into_iter().map(|(_, r, _)| r)));
                    ui.set_status(format!("{} volumes in {}", s.vols.len(), db_path.display()).into());
                }
                Err(e) => ui.set_status(format!("{e:#}").into()),
            }
        }
    };
    refresh();
    ui.on_refresh(refresh.clone());

    // Runs `plimsoll ARGS…` in the background; stderr's last line is the status, stdout the report.
    // The CLI child while it runs, so Stop can kill it. Scans are resumable, so killing is safe.
    let running: std::sync::Arc<std::sync::Mutex<Option<std::process::Child>>> = Default::default();
    let run = {
        let (ui, running) = (ui.as_weak(), running.clone());
        move |args: Vec<String>, report: fn(&App, SharedString)| {
            let handle = ui.clone();
            ui.unwrap().set_busy(true);
            report(&ui.unwrap(), format!("plimsoll {}\n", args.join(" ")).into());
            let (cli, running) = (cli.clone(), running.clone());
            std::thread::spawn(move || {
                let set = |status: String, text: Option<String>, done: bool| {
                    let _ = handle.upgrade_in_event_loop(move |ui| {
                        if done {
                            ui.set_busy(false);
                            ui.set_busy_note("".into());
                            ui.invoke_refresh();
                        }
                        ui.set_status(status.into());
                        if let Some(r) = text {
                            report(&ui, r.into());
                        }
                    });
                };
                let child = Command::new(&cli).args(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
                let mut child = match child {
                    Ok(c) => c,
                    Err(e) => return set(format!("cannot run {}: {e}", cli.display()), None, true),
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
                                set(l, None, false);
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
                let report = format!("plimsoll {}\n\n{log}{}", args.join(" "), out.join().unwrap_or_default());
                let verdict = match code {
                    -2 => "stopped; Rescan picks up where it left off".to_string(),
                    0 => "done".to_string(),
                    1 => "done: problems found (see report)".to_string(),
                    3 => "failed (see report)".to_string(),
                    c => format!("finished with errors (exit {c}; see report)"),
                };
                set(verdict, Some(report), true);
            });
        }
    };
    let run = Rc::new(run);
    ui.on_stop(move || {
        if let Some(c) = running.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
    });

    ui.on_pick_folder({
        let ui = ui.as_weak();
        move || {
            if let Some(dir) = rfd::FileDialog::new().set_title("Drive or folder to catalog").pick_folder() {
                ui.unwrap().set_scan_path(dir.to_string_lossy().into_owned().into());
            }
        }
    });
    ui.on_scan_new({
        let run = run.clone();
        move |path, label, hidden| {
            // Unticked sends nothing: new volumes skip hidden files, known ones keep their setting.
            let mut a = vec!["scan".to_string(), path.to_string()];
            if hidden {
                a.push("--hidden".into());
            }
            if !label.trim().is_empty() {
                a.extend(["--label".into(), label.trim().to_string()]);
            }
            run(a, App::set_vol_report);
        }
    });
    let mount_of = {
        let st = st.clone();
        move |row: i32| st.borrow().vols.get(row as usize).map(|v| (v.root.clone(), v.cloud))
    };
    ui.on_rescan({
        let (run, mount_of, ui) = (run.clone(), mount_of.clone(), ui.as_weak());
        move |row, hidden| match mount_of(row) {
            Some((m, false)) if !std::path::Path::new(&m).is_dir() => {
                ui.unwrap().set_status(format!("{m} is not mounted; plug the drive in first").into())
            }
            // The checkbox mirrors the volume's setting (see vol-selected), so unticking it here
            // turns hidden files off: already-catalogued ones are marked gone.
            Some((m, _)) => run(vec!["scan".into(), m, if hidden { "--hidden" } else { "--no-hidden" }.into()], App::set_vol_report),
            None => {}
        }
    });
    ui.on_verify({
        let (run, mount_of, ui) = (run.clone(), mount_of.clone(), ui.as_weak());
        move |row| match mount_of(row) {
            Some((_, true)) => ui.unwrap().set_status("cloud copies are checked by rescanning (provider hashes)".into()),
            Some((m, _)) if !std::path::Path::new(&m).is_dir() => ui.unwrap().set_status(format!("{m} is not mounted").into()),
            Some((m, _)) => run(vec!["verify".into(), m], App::set_vol_report),
            None => {}
        }
    });
    ui.on_vol_selected({
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move |row| {
            let Some(id) = st.borrow().vols.get(row as usize).map(|v| v.id) else { return };
            let (loc, hidden): (Option<String>, bool) = ledger()
                .and_then(|db| {
                    Ok(db.query_row(
                        "SELECT d.location, v.hidden FROM volume v JOIN device d ON d.id = v.device_id WHERE v.id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?)
                })
                .unwrap_or((None, false));
            let ui = ui.unwrap();
            ui.set_location_text(loc.unwrap_or_default().into());
            ui.set_scan_hidden(hidden);
        }
    });
    ui.on_set_location({
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move |row, loc| {
            let Some(id) = st.borrow().vols.get(row as usize).map(|v| v.id) else { return };
            let loc = Some(loc.trim().to_string()).filter(|s| !s.is_empty());
            let r = ledger().and_then(|db| {
                Ok(db.execute(
                    "UPDATE device SET location = ?2 WHERE id = (SELECT device_id FROM volume WHERE id = ?1)",
                    params![id, loc],
                )?)
            });
            let ui = ui.unwrap();
            match r {
                Ok(_) => ui.invoke_refresh(),
                Err(e) => ui.set_status(format!("{e:#}").into()),
            }
        }
    });
    ui.on_export({
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move |row| {
            let Some((id, label)) = st.borrow().vols.get(row as usize).map(|v| (v.id, v.label.clone())) else { return };
            let Some(file) = rfd::FileDialog::new().set_file_name(format!("{label}.csv")).save_file() else { return };
            let r = ledger().and_then(|db| {
                let mut w = std::io::BufWriter::new(std::fs::File::create(&file)?);
                query::export(&db, Some(id), &mut w)
            });
            ui.unwrap().set_status(match r {
                Ok(()) => format!("exported {label} to {}", file.display()).into(),
                Err(e) => format!("{e:#}").into(),
            });
        }
    });
    ui.on_forget({
        let (ui, st, ledger, run) = (ui.as_weak(), st.clone(), ledger.clone(), run.clone());
        move |row| {
            let Some((id, label)) = st.borrow().vols.get(row as usize).map(|v| (v.id, v.label.clone())) else { return };
            let yes = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Warning)
                .set_title("Forget volume")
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
            let uuid = ledger().and_then(|db| Ok(db.query_row("SELECT uuid FROM volume WHERE id = ?1", [id], |r| r.get::<_, String>(0))?));
            let ui = ui.unwrap();
            match uuid {
                Ok(uuid) => {
                    ui.set_vol_row(-1);
                    ui.set_busy_note(format!("Forgetting \"{label}\"…\n\nThis can take a while for large volumes.").into());
                    run(vec!["forget".into(), uuid], App::set_vol_report);
                }
                Err(e) => ui.set_status(format!("{e:#}").into()),
            }
        }
    });

    // --- Browse ---
    let show_dir = {
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move |loc: &str| {
            let ui = ui.unwrap();
            let r = ledger().and_then(|db| {
                let (id, label, dir) = query::resolve_location(&db, loc)?;
                // Combo index 0 = any; then counts from `first`, and the last one means "or more".
                let pick = |i: i32, first: u32, last: u32, n: u32| {
                    let want = first + i.max(1) as u32 - 1;
                    i == 0 || if want == last { n >= last } else { n == want }
                };
                let (cf, pf) = (ui.get_copies_filter(), ui.get_places_filter());
                let entries = query::ls_rows(&db, id, &dir, |c, l| pick(cf, 0, 4, c) && pick(pf, 1, 3, l))?;
                Ok((id, label, dir, entries))
            });
            match r {
                Ok((id, label, dir, entries)) => {
                    let mut s = st.borrow_mut();
                    s.names = entries.iter().map(|e| e[0].clone()).collect();
                    ui.set_where(format!("{label}:/{}", query::lossy(&dir)).into());
                    s.at = Some((id, label, dir));
                    ui.set_entries(rows(entries));
                    ui.set_entry_row(-1);
                    ui.set_details("".into());
                }
                Err(e) => ui.set_status(format!("{e:#}").into()),
            }
        }
    };
    let show_dir = Rc::new(show_dir);
    let first = st.borrow().vols.first().map(|v| format!("{}:/", v.label));
    if let Some(loc) = first {
        show_dir(&loc);
    }
    ui.on_go({
        let show_dir = show_dir.clone();
        move |loc| show_dir(&loc)
    });
    ui.on_filter_changed({
        let (st, show_dir) = (st.clone(), show_dir.clone());
        move || {
            let Some((_, label, dir)) = st.borrow().at.clone() else { return };
            show_dir(&format!("{label}:/{}", query::lossy(&dir)));
        }
    });
    ui.on_up({
        let (st, show_dir) = (st.clone(), show_dir.clone());
        move || {
            let Some((_, label, dir)) = st.borrow().at.clone() else { return };
            let parent = dir.rsplitn(2, |&c| c == b'/').nth(1).unwrap_or_default();
            show_dir(&format!("{label}:/{}", query::lossy(parent)));
        }
    });
    // Selected row → full VOLUME:/path, and whether it is a folder.
    let target = {
        let st = st.clone();
        move |row: i32| -> Option<(String, bool)> {
            let s = st.borrow();
            let name = s.names.get(row as usize)?;
            Some(match &s.at {
                Some((_, label, dir)) => {
                    let sep = if dir.is_empty() { "" } else { "/" };
                    (format!("{label}:/{}{sep}{}", query::lossy(dir), name.trim_end_matches('/')), name.ends_with('/'))
                }
                None => (name.clone(), false),
            })
        }
    };
    ui.on_open({
        let (target, show_dir) = (target.clone(), show_dir.clone());
        let last = RefCell::new((-1, std::time::Instant::now()));
        move |row| {
            // Slint reports single presses (each one twice, from nested rows); a second
            // press on the same row 30–400 ms later is a double-click.
            let (r, t) = *last.borrow();
            let gap = t.elapsed().as_millis();
            if r == row && gap < 30 {
                return;
            }
            let double = r == row && gap < 400;
            *last.borrow_mut() = (row, std::time::Instant::now());
            if double && let Some((loc, true)) = target(row) {
                show_dir(&loc);
            }
        }
    });
    ui.on_entry_selected({
        let (ui, target, ledger, policy) = (ui.as_weak(), target.clone(), ledger.clone(), policy.clone());
        let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        move |row| {
            use std::sync::atomic::Ordering::SeqCst;
            let Some((loc, is_dir)) = target(row) else { return };
            let gen_now = generation.fetch_add(1, SeqCst) + 1;
            if is_dir {
                // Big folders take seconds (every copy of every file is looked up): keep the window live.
                ui.unwrap().set_details(format!("{loc}/\n\nLooking for copies of this folder…").into());
                let (ui, ledger, policy, generation) = (ui.clone(), ledger.clone(), policy.clone(), generation.clone());
                std::thread::spawn(move || {
                    let report = text(|w| {
                        let db = ledger()?;
                        let (id, _, path) = query::resolve_location(&db, &loc)?;
                        use std::io::Write;
                        writeln!(w, "{loc}/\n")?;
                        accounting::folder_copies(&db, &policy()?, id, &path, w)?;
                        Ok(())
                    });
                    let _ = ui.upgrade_in_event_loop(move |ui| {
                        if generation.load(SeqCst) == gen_now {
                            ui.set_details(report.into());
                        }
                    });
                });
                return;
            }
            let report = text(|w| {
                let db = ledger()?;
                let (id, _, path) = query::resolve_location(&db, &loc)?;
                use std::io::Write;
                let hash: Option<Vec<u8>> = db
                    .query_row("SELECT hash FROM file WHERE volume_id = ?1 AND path = ?2", params![id, path], |r| r.get(0))
                    .optional()?
                    .flatten();
                let hash = hash.context("not hashed yet; rescan its volume")?;
                writeln!(w, "{loc}\n")?;
                accounting::copies(&db, &policy()?, &hash, w)?;
                Ok(())
            });
            ui.unwrap().set_details(report.into());
        }
    });
    ui.on_find({
        let (ui, st, ledger) = (ui.as_weak(), st.clone(), ledger.clone());
        move |pat: SharedString| {
            const LIMIT: usize = 5000;
            let ui = ui.unwrap();
            match ledger().and_then(|db| query::find_rows(&db, &pat, None, LIMIT)) {
                Ok(found) => {
                    let mut s = st.borrow_mut();
                    s.at = None;
                    s.names = found.iter().map(|r| r[0].clone()).collect();
                    let more = if found.len() == LIMIT { " (first 5000)" } else { "" };
                    ui.set_status(format!("{} matches{more}", found.len()).into());
                    ui.set_entries(rows(found.into_iter().map(|[a, b, c]| [a, b, String::new(), String::new(), String::new(), c])));
                    ui.set_entry_row(-1);
                    ui.set_details("".into());
                }
                Err(e) => ui.set_status(format!("{e:#}").into()),
            }
        }
    });

    // --- At risk / Retire ---
    let vol_at = {
        let st = st.clone();
        move |i: i32| if i <= 0 { None } else { st.borrow().vols.get(i as usize - 1).map(|v| v.id) }
    };
    ui.on_at_risk({
        let (ui, ledger, policy, vol_at) = (ui.as_weak(), ledger.clone(), policy.clone(), vol_at.clone());
        move |vol, min: SharedString, per_file| {
            let report = text(|w| {
                let f = accounting::Filter { volume: vol_at(vol), min_size: query::parse_size(&min)?, list_files: per_file };
                accounting::at_risk(&ledger()?, &policy()?, &f, w)?;
                Ok(())
            });
            ui.unwrap().set_risk_report(report.into());
        }
    });
    ui.on_retire({
        let (ui, ledger, policy, vol_at) = (ui.as_weak(), ledger.clone(), policy.clone(), vol_at.clone());
        move |vol, whole_disk| {
            let Some(id) = vol_at(vol) else { return };
            let mut safe = false;
            let report = text(|w| {
                let o = retire::Opts { whole_disk, max_age_days: 180, scan_age_days: 7, show_all: true };
                safe = retire::retire(&ledger()?, &policy()?, id, &o, w)?;
                Ok(())
            });
            let ui = ui.unwrap();
            ui.set_retire_safe(safe);
            ui.set_retire_verdict(if safe { "Safe to wipe" } else { "NOT safe to wipe" }.into());
            ui.set_retire_report(report.into());
        }
    });

    ui.on_pick_copy_dest({
        let ui = ui.as_weak();
        move || {
            if let Some(dir) = rfd::FileDialog::new().set_title("Folder on another drive for the copies").pick_folder() {
                let ui = ui.unwrap();
                ui.set_copy_dest(dir.to_string_lossy().into_owned().into());
                ui.set_copy_previewed(false);
            }
        }
    });
    ui.on_copy_at_risk({
        let run = run.clone();
        move |dest, min, really| {
            // The confirmation is the preview: Copy now is enabled only after one, for this folder.
            let mut a = vec!["copy-at-risk".to_string(), dest.to_string(), "--min-size".into(), min.to_string()];
            a.push(if really { "--yes" } else { "--dry-run" }.into());
            run(a, App::set_risk_report)
        }
    });
    // --- Tags ---
    let show_tags = {
        let (ui, ledger) = (ui.as_weak(), ledger.clone());
        move || {
            let ui = ui.unwrap();
            let names: Result<Vec<StandardListViewItem>> = ledger().and_then(|db| {
                let mut st = db.prepare("SELECT DISTINCT name FROM tag ORDER BY name COLLATE NOCASE")?;
                let v = st.query_map([], |r| r.get::<_, String>(0))?.map(|r| r.map(|n| StandardListViewItem::from(n.as_str()))).collect::<Result<_, _>>()?;
                Ok(v)
            });
            match names {
                Ok(n) => {
                    ui.set_tag_report(text(|w| tags::list(&ledger()?, w)).into());
                    ui.set_tag_names(ModelRc::new(VecModel::from(n)));
                    ui.set_tag_row(-1);
                }
                Err(e) => ui.set_tag_report(format!("{e:#}").into()),
            }
        }
    };
    show_tags();
    ui.on_show_tags(show_tags.clone());
    ui.on_tag_selected({
        let (ui, ledger) = (ui.as_weak(), ledger.clone());
        move |i| {
            let ui = ui.unwrap();
            let Some(name) = ui.get_tag_names().row_data(i as usize).map(|it| it.text) else { return };
            ui.set_tag_report(text(|w| {
                use std::io::Write;
                writeln!(w, "{name}\n")?;
                tags::show(&ledger()?, &name, w)?;
                Ok(())
            }).into());
        }
    });
    ui.on_tag({
        let (ui, target, ledger, show_tags) = (ui.as_weak(), target.clone(), ledger.clone(), show_tags.clone());
        move |row, name, add| {
            let Some((loc, _)) = target(row) else { return };
            let r = ledger().and_then(|mut db| {
                let (id, _, path) = query::resolve_location(&db, &loc)?;
                let (hashes, unhashed) = tags::hashes_at(&db, id, &path)?;
                Ok((tags::set(&mut db, &name, &hashes, add)?, unhashed))
            });
            let verb = if add { "tagged" } else { "untagged" };
            ui.unwrap().set_status(match r {
                Ok((n, 0)) => format!("{verb} {n} file(s) as \"{name}\"").into(),
                Ok((n, u)) => format!("{verb} {n} file(s) as \"{name}\"; {u} not hashed yet were skipped").into(),
                Err(e) => format!("{e:#}").into(),
            });
            show_tags();
        }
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
