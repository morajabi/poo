//! `poo suggest --untracked`: names the biggest folders no cleanable item covers, without
//! counting anything twice, and says what it could not read.

use poo::model::Report;
use poo::untracked::{measure, text, Untracked};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const MB: usize = 1_000_000;
/// Just above the smallest folder the walk remembers, so the sandboxes stay small.
const MIN: u64 = 33_000_000;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("poo-untracked-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Sandbox(poo::util::canonicalize(&d).unwrap())
    }
    /// A real file of `mb` megabytes: a sparse one would take no space.
    fn file(&self, path: &str, mb: usize) {
        let p = self.0.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![7u8; mb * MB]).unwrap();
    }
    fn path(&self, p: &str) -> String {
        self.0.join(p).to_string_lossy().into_owned()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn item(path: &str, mb: usize, report_only: bool) -> Value {
    json!({
        "id": path, "path": path, "name": "An item", "rule": "r", "bucket": "b", "group": "g", "bytes": mb * MB,
        "total_bytes": mb * MB, "files": 1, "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "delete"},
        "report_only": report_only,
    })
}

fn report(items: Vec<Value>) -> Report {
    serde_json::from_value(json!({
        "schema": 2, "version": "t", "scanned_at": 0, "duration_ms": 0, "disk": {"total": 0, "free": 0, "used": 0},
        "roots": [], "total_bytes": 0, "buckets": [], "plans": [], "projects": [], "items": items, "warnings": [],
    }))
    .unwrap()
}

fn find(u: &Untracked, path: &str) -> Option<u64> {
    // As paths: Windows lists them with its own separator.
    u.folders.iter().find(|f| Path::new(&f.path) == Path::new(path)).map(|f| f.bytes / MB as u64)
}

#[test]
fn names_the_folders_that_hold_the_space_and_leaves_tracked_items_out() {
    let s = Sandbox::new("names");
    s.file("Movies/Raw/take one.mov", 45);
    s.file("Movies/Raw/notes.txt", 0);
    s.file("dev/app/target/debug.bin", 34);
    s.file("dev/app/assets/big.psd", 36);
    s.file("small/a.bin", 5);
    let u = measure(&report(vec![item(&s.path("dev/app/target"), 34, false)]), &[s.0.clone()], MIN);

    // The folder that holds the files, not the home folder above it.
    assert_eq!(find(&u, &s.path("Movies/Raw")), Some(45));
    assert_eq!(find(&u, &s.path("dev/app/assets")), Some(36));
    assert_eq!(u.folders.len(), 2, "{:?}", u.folders);
    assert_eq!(u.folders[0].largest[0].name, "take one.mov");
    // What is below the minimum still counts, and the tracked folder does not.
    let all: u64 = u.folders.iter().map(|f| f.bytes).sum::<u64>() + u.smaller_bytes;
    assert!((86..88).contains(&(all / MB as u64)), "{all}");
}

#[test]
fn loose_files_beside_a_big_folder_are_their_own_row() {
    let s = Sandbox::new("loose");
    s.file("Library/Big/a.bin", 45);
    s.file("Library/loose.db", 35);
    let u = measure(&report(vec![]), &[s.path("Library").into()], MIN);
    assert_eq!(find(&u, &s.path("Library/Big")), Some(45));
    assert_eq!(find(&u, &s.path("Library")), Some(35), "only what is not listed on its own");
    let library = u.folders.iter().find(|f| f.partial).unwrap();
    assert_eq!(library.largest.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["loose.db"]);
}

#[test]
fn apps_and_report_only_items_stay_whole() {
    let s = Sandbox::new("whole");
    s.file("Applications/Studio.app/Contents/Resources/model.bin", 40);
    s.file("games/Chess/data/pak0", 35);
    let u = measure(&report(vec![item(&s.path("games/Chess"), 35, true)]), &[s.0.clone()], MIN);
    assert_eq!(find(&u, &s.path("Applications/Studio.app")), Some(40));
    assert!(u.folders[0].largest.is_empty(), "`Contents` says nothing about an app");
    assert_eq!(find(&u, &s.path("games/Chess")), Some(35), "report-only space is not tracked space");
    assert_eq!(u.folders.iter().find(|f| f.path.ends_with("Chess")).unwrap().item.as_deref(), Some("An item"));
}

/// Chrome keeps dozens of clones of itself: gigabytes each by their file sizes, next to
/// nothing on disk. A list by file size would put them first.
#[cfg(target_os = "macos")]
#[test]
fn clones_do_not_count_as_space() {
    let s = Sandbox::new("clones");
    s.file("app/binary", 40);
    std::fs::create_dir_all(s.0.join("clones")).unwrap();
    for n in 0..3 {
        let ok = std::process::Command::new("cp").arg("-c").arg(s.path("app/binary")).arg(s.path(&format!("clones/{n}"))).status().unwrap();
        if !ok.success() {
            return; // not APFS
        }
    }
    s.file("real/data.bin", 36);
    let u = measure(&report(vec![]), &[s.0.clone()], MIN);
    assert_eq!(u.folders.len(), 1, "{:?}", u.folders);
    assert_eq!(find(&u, &s.path("real")), Some(36));
}

/// A simulator runtime is tracked as `simruntime://...`; its disk image is the same space.
#[test]
fn a_disk_image_poo_tracks_by_another_name_is_left_out() {
    let s = Sandbox::new("image");
    s.file("assets/runtime.asset/image.dmg", 70);
    s.file("assets/voices/a.bin", 35);
    let mut runtime = item("simruntime://1", 70, false);
    runtime["meta"] = json!({"image": s.path("assets/runtime.asset")});
    let u = measure(&report(vec![runtime.clone()]), &[s.0.clone()], MIN);
    assert_eq!(u.folders.len(), 1, "{:?}", u.folders);
    assert_eq!(find(&u, &s.path("assets/voices")), Some(35));

    // Only what it accounts for: the rest of the image still shows.
    runtime["bytes"] = json!(20 * MB);
    let u = measure(&report(vec![runtime]), &[s.0.clone()], MIN);
    assert_eq!(find(&u, &s.path("assets/runtime.asset")), Some(50));
}

#[cfg(unix)]
#[test]
fn says_which_folders_it_could_not_read() {
    use std::os::unix::fs::PermissionsExt;
    let s = Sandbox::new("denied");
    s.file("open/a.bin", 35);
    s.file("locked/b.bin", 1);
    let locked = s.0.join("locked");
    let mode = |m| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let as_root = std::fs::read_dir(&locked).is_ok();
    let u = measure(&report(vec![]), &[s.0.clone()], MIN);
    mode(0o755);
    if as_root {
        return;
    }
    assert_eq!(u.unreadable, [s.path("locked")]);
    assert_eq!(find(&u, &s.path("open")), Some(35));
}

#[test]
fn text_accounts_for_the_whole_gap_and_fits() {
    let mut u = Untracked { used_bytes: 400_000_000_000, untracked_bytes: 100_000_000_000, min_bytes: 1_000_000_000, smaller_bytes: 9_000_000_000, ..Default::default() };
    for n in 0..4u64 {
        u.folders.push(poo::untracked::Folder {
            path: format!("/Users/someone/Movies/A project with a long name, take {n}/Original recordings from the camera"),
            bytes: (20 - n) * 1_000_000_000,
            partial: n == 1,
            largest: vec![poo::model::Child { name: "clip.mov".into(), bytes: 8_000_000_000 }],
            item: (n == 2).then(|| "Steam games".into()),
        });
    }
    u.volumes = vec![poo::untracked::Volume { name: "VM".into(), bytes: 14_000_000_000 }];
    u.unseen_bytes = 3_000_000_000;
    u.unreadable = (0..5).map(|n| format!("/private/var/db/{n}")).collect();
    let t = text(&u, 3, 80, &poo::render::Style::plain());
    for part in [
        "100 GB of the 400 GB in use", "20.0 GB  ", "clip.mov 8.00 GB", "the smaller things in it: clip.mov", "poo shows it as \"Steam games\"",
        "17.0 GB  in 1 more folder over 1.00 GB", "9.00 GB  in folders under 1.00 GB each", "VM 14.0 GB", "5 folders poo may not read: /private/var/db/0", "never cleans them",
    ] {
        assert!(t.contains(part), "no `{part}` in:\n{t}");
    }
    assert!(t.lines().all(|l| l.chars().count() <= 80), "wider than 80 columns:\n{t}");

    // Nothing left to measure is not "0 B": the folders are still unread.
    u.unseen_bytes = 0;
    u.overlaps = true;
    let t = text(&u, 3, 80, &poo::render::Style::plain());
    assert!(t.contains("not visible to poo") && !t.contains(" 0 B"), "{t}");
    assert!(t.contains("copies on this disk share space"), "{t}");
}

/// The command itself, in an empty isolated home: it answers from the report, adds to the JSON
/// under its own key and leaves the report as it was.
#[test]
fn command_reports_json_and_changes_nothing() {
    let s = Sandbox::new("cli");
    s.file("home/renders/a.mov", 35);
    s.file("home/Movies/b.mov", 1);
    let state = s.0.join("poo/state");
    std::fs::create_dir_all(&state).unwrap();
    let saved = serde_json::to_vec(&report(vec![])).unwrap();
    std::fs::write(state.join("report.json"), &saved).unwrap();
    let run = |args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_poo"))
            .args(args)
            .env("HOME", s.0.join("home"))
            .env("POO_HOME", s.0.join("poo"))
            .env("POO_ISOLATED", "1")
            .env("POO_NO_UPDATE_CHECK", "1")
            .output()
            .unwrap();
        (o.status.code(), String::from_utf8(o.stdout).unwrap())
    };
    let (code, out) = run(&["suggest", "--untracked", "--min", "33M", "--json"]);
    assert_eq!(code, Some(0));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(Path::new(v["untracked"]["folders"][0]["path"].as_str().unwrap()), Path::new(&s.path("home/renders")));
    assert!(v["untracked"]["used_bytes"].as_u64().unwrap() > 0);
    assert_eq!(std::fs::read(state.join("report.json")).unwrap(), saved);
    assert!(Path::new(&s.path("home/renders/a.mov")).exists());
    // macOS asks before an app reads Movies. poo leaves it alone without Full Disk Access, and
    // says so.
    #[cfg(target_os = "macos")]
    assert_eq!(v["untracked"]["unreadable"], json!([s.path("home/Movies")]));

    // Drafts are about rules; the two do not mix.
    assert_eq!(run(&["suggest", "--untracked", "--write", "mine"]).0, Some(2));
}
