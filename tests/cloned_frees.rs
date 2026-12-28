//! APFS clones share blocks with a store that stays on disk.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("poo-clones-{case}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let home = dir.canonicalize().unwrap();
        fs::create_dir_all(home.join(".poo/config")).unwrap();
        fs::write(home.join(".poo/config/config.toml"), "roots = [\"~/dev\"]\n").unwrap();
        fs::write(home.join("store"), vec![1; 3 << 20]).unwrap();
        Self(home)
    }

    fn clone_to(&self, path: &Path) -> bool {
        if Command::new("/bin/cp").arg("-c").arg(self.0.join("store")).arg(path).status().is_ok_and(|s| s.success()) {
            return true;
        }
        eprintln!("skipped: this volume cannot clone");
        false
    }

    fn poo(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_poo")).args(args)
            .env("HOME", &self.0).env("POO_HOME", self.0.join(".poo"))
            .env("POO_ISOLATED", "1").env("POO_CLEAN_ONLY_UNDER", &self.0)
            .env("POO_NO_TELEMETRY", "1").env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_TRACE", "1").env("NO_COLOR", "1").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        if args == ["scan", "--json"] {
            assert!(err.contains("ms  replay") && !err.contains("full walk:"), "{err}");
        }
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.poo(args)).unwrap()
    }
}

#[test]
fn free_skips_clones_but_explicit_cleans_report_both_sizes() {
    let home = Home::new("free");
    for name in ["a", "b", "c", "d", "e"] {
        let dir = home.0.join("dev").join(name);
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::write(dir.join("package.json"), r#"{"name":"fixture"}"#).unwrap();
        fs::write(dir.join("package-lock.json"), r#"{"lockfileVersion":3}"#).unwrap();
        fs::write(dir.join(".gitignore"), "node_modules\n").unwrap();
        for args in [&["init", "-q"][..], &["add", "."], &["-c", "user.name=test", "-c", "user.email=t@example.com", "commit", "-qm", "init"]] {
            assert!(Command::new("git").env("HOME", &home.0).current_dir(&dir).args(args).status().unwrap().success());
        }
        let file = dir.join("node_modules/pkg/file.js");
        if name >= "d" {
            fs::write(file, vec![2; 2 << 20]).unwrap();
        } else if !home.clone_to(&file) {
            return;
        }
    }
    assert!(Command::new("find").arg(home.0.join("dev")).args(["-exec", "touch", "-t", "202001010000", "{}", "+"]).status().unwrap().success());
    home.poo(&["scan", "--full", "--json"]);
    // A same-version report from an older build needs a rescan before picking.
    let report = home.0.join(".poo/state/report.json");
    let mut old: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    for item in old["items"].as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("total_frees");
    }
    fs::write(report, serde_json::to_vec(&old).unwrap()).unwrap();
    // A version 3 index can still count shared files as fully reclaimable.
    let index = home.0.join(".poo/state/index.json");
    let mut idx: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    idx["version"] = 3.into();
    for raw in idx["raws"].as_array_mut().unwrap() {
        if let Some(sized) = raw["sized"].get_mut(0) {
            sized["frees"] = sized["bytes"].clone();
        }
    }
    fs::write(index, idx.to_string()).unwrap();
    let dry = home.json(&["free", "4M", "--dry-run", "--json"]);
    let mut names: Vec<_> = dry["results"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["d/node_modules", "e/node_modules"]);
    assert_eq!(dry["frees"], 4 << 20);
    let plan = home.json(&["plan", "stale", "--json"]);
    assert_eq!(plan["bytes"], 13 << 20);
    assert_eq!(plan["frees"], 4 << 20);
    let ids: Vec<_> = plan["items"].as_array().unwrap().iter().filter(|i| i["frees"] == 0).map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 3);
    let text = home.poo(&["clean", ids[0], ids[1], ids[2], "--dry-run", "--text"]);
    assert!(text.contains("Would free at least 0 B of 9.44 MB"), "{text}");
    // Shared blocks never come back as free space, so none is promised while they erase.
    let text = home.poo(&["clean", ids[0], "--yes", "--text"]);
    assert!(text.contains("Freed at least 0 B of 3.15 MB"), "{text}");
    assert!(!text.contains(" erasing)") && !text.contains("catches up"), "{text}");
    let history = home.json(&["history", "--json"]);
    let entry = &history["history"][0];
    let text = home.poo(&["history", "--text"]);
    assert_eq!(entry["bytes"], 3 << 20);
    assert_eq!(entry["frees"], 0, "{text}");
    assert!(text.contains("at least 0 B of 3.15 MB"), "{text}");
    // A plain file is gone immediately. Only the cloned folder is still erasing.
    fs::create_dir_all(home.0.join(".poo/config/mods")).unwrap();
    fs::write(home.0.join(".poo/config/mods/plain.toml"), r#"
[[rule]]
id = "fake.plain"
name = "Plain file"
bucket = "caches"
kind = "path"
paths = ["~/tools/plain"]
cost = "none"
"#).unwrap();
    fs::create_dir(home.0.join("tools")).unwrap();
    fs::write(home.0.join("tools/plain"), vec![3; 2 << 20]).unwrap();
    home.poo(&["scan", "--full", "--json"]);
    let ls = home.json(&["ls", "--json"]);
    let file = ls["items"].as_array().unwrap().iter().find(|i| i["rule"] == "fake.plain").unwrap();
    let text = home.poo(&["clean", ids[1], file["id"].as_str().unwrap(), "--force", "--yes", "--text"]);
    assert!(text.contains("Freed at least 2.10 MB of 5.24 MB"), "{text}");
    assert!(!text.contains(" erasing)"), "{text}");
    let cleaned = home.json(&["clean", ids[2], "--yes", "--json"]);
    assert_eq!(cleaned["freed_bytes"], 3 << 20);
    assert_eq!(cleaned["frees"], 0);
    assert_eq!(cleaned["erasing_frees"], 0);
}

#[test]
fn worktree_counts_nested_private_bytes_once() {
    let home = Home::new("nested");
    let wt = home.0.join("dev/orphan");
    fs::create_dir_all(wt.join("target/debug")).unwrap();
    fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
    fs::write(wt.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan\n").unwrap();
    fs::write(wt.join("Cargo.toml"), "[package]\n").unwrap();
    fs::write(wt.join("package.json"), "{}").unwrap();
    fs::write(wt.join("target/debug/app"), vec![2; 2 << 20]).unwrap();
    if !home.clone_to(&wt.join("node_modules/pkg/file.js")) {
        return;
    }
    let repo = home.0.join("dev/repo");
    let linked = home.0.join("dev/linked");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join(".gitignore"), "scratch/\n").unwrap();
    for args in [
        &["init", "-q"][..], &["add", ".gitignore"],
        &["-c", "user.name=test", "-c", "user.email=t@example.com", "commit", "-qm", "init"],
        &["worktree", "add", "-q", "../linked"],
    ] {
        assert!(Command::new("git").env("HOME", &home.0).current_dir(&repo).args(args).status().unwrap().success());
    }
    let scratch = linked.join("scratch");
    fs::create_dir_all(scratch.join("node_modules")).unwrap();
    fs::write(scratch.join("package.json"), "").unwrap();
    fs::write(linked.join("shared"), vec![4; 1 << 20]).unwrap();
    fs::hard_link(linked.join("shared"), scratch.join("shared")).unwrap();
    fs::write(scratch.join("node_modules/file"), vec![3; 2 << 20]).unwrap();
    for i in 0..32 {
        assert!(home.clone_to(&scratch.join(i.to_string())));
    }
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let item = |path: &Path| {
        let ls = home.json(&["ls", "--json"]);
        ls["items"].as_array().unwrap().iter().find(|i| i["path"] == path.to_str().unwrap()).unwrap_or_else(|| panic!("{ls}")).clone()
    };
    home.poo(&["scan", "--full", "--json"]);
    let tree = item(&linked);
    let ignored = item(&scratch);
    assert_eq!(ignored["rule"], "git.ignored");
    assert_eq!(tree["total_frees"], tree["frees"].as_u64().unwrap() + (2 << 20));
    assert_eq!(ignored["frees"], 0);
    assert_eq!(ignored["bytes"], 97 << 20);
    assert_eq!(tree["bytes"], tree["frees"].as_u64().unwrap() + (1 << 20));
    assert_eq!(tree["total_bytes"], tree["bytes"].as_u64().unwrap() + (99 << 20));
    let folder = item(&wt);
    let child = item(&wt.join("target"));
    assert_eq!(folder["total_bytes"], folder["bytes"].as_u64().unwrap() + (5 << 20));
    assert_eq!(folder["total_frees"], folder["frees"].as_u64().unwrap() + (2 << 20));
    home.poo(&["scan", "--json"]);
    assert_eq!(item(&wt)["total_frees"], folder["total_frees"]);
    let id = child["id"].as_str().unwrap();
    let dry = home.json(&["clean", id, id, child["path"].as_str().unwrap(), "--force", "--dry-run", "--json"]);
    assert_eq!(dry["frees"], child["total_frees"]);
    assert_eq!(dry["cleaned"], 1);
    let dry = home.json(&["clean", folder["id"].as_str().unwrap(), id, "--force", "--max-tier", "review", "--dry-run", "--json"]);
    assert_eq!(dry["cleaned"], 2, "{dry}");
    assert_eq!(dry["frees"], folder["total_frees"]);
    assert_eq!(dry["freed_bytes"], folder["total_bytes"]);
    let cleaned = home.json(&["clean", id, "--force", "--max-tier", "review", "--yes", "--json"]);
    assert_eq!(cleaned["frees"], 2 << 20, "{cleaned}");
    let left = item(&wt);
    assert_eq!(left["total_frees"], left["frees"]);
    assert_eq!(left["total_bytes"], left["bytes"].as_u64().unwrap() + (3 << 20));
}
