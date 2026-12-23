//! A worktree with another volume mounted inside it stays, in every mode: `git worktree
//! remove` erases what is on the mounted volume before it fails on the mount point (#70).
//! Once unmounted, the same clean removes it. Throwaway HOME and POO_HOME. macOS only: it
//! mounts a disk image with hdiutil.
#![cfg(target_os = "macos")]

use poo::catalog;
use poo::config::Config;
use poo::model::*;
use poo::providers::git::git;
use poo::scan::{self, ScanOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Detaches the disk image however the test ends.
struct Mounted(PathBuf);

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").args(["detach", "-force", "-quiet"]).arg(&self.0).status();
    }
}

#[test]
fn a_volume_mounted_inside_a_worktree_keeps_it() {
    let base = std::env::temp_dir().join(format!("poo-wt-mount-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    let repo = dev.join("app");
    let poo_home = base.join("poo");
    for d in [&repo, &poo_home.join("config"), &base.join("tmp")] {
        std::fs::create_dir_all(d).unwrap();
    }

    let run = |dir: &Path, args: &[&str]| assert!(git(dir, args, 20).is_some(), "git {:?}", args);
    run(&repo, &["init", "--quiet", "-b", "main"]);
    std::fs::write(repo.join("main.rs"), "fn main() {}").unwrap();
    std::fs::write(repo.join(".gitignore"), "cache/\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "init"]);
    run(&repo, &["worktree", "add", "--quiet", "-b", "wt", "../wt"]);
    let wt = dev.join("wt");

    // A small volume mounted at the worktree's ignored cache/, holding a file.
    let img = base.join("small.dmg");
    let made = Command::new("hdiutil").args(["create", "-quiet", "-size", "4m", "-fs", "HFS+", "-volname", "poo-wt-mount", "-layout", "NONE"]).arg(&img).status().unwrap();
    assert!(made.success(), "hdiutil create");
    let mnt = wt.join("cache");
    std::fs::create_dir_all(&mnt).unwrap();
    let att = Command::new("hdiutil").args(["attach", "-quiet", "-nobrowse", "-mountpoint"]).arg(&mnt).arg(&img).status().unwrap();
    assert!(att.success(), "hdiutil attach");
    let mounted = Mounted(mnt.clone());
    std::fs::write(mnt.join("data.txt"), "precious").unwrap();
    assert_eq!(poo::clean::mounts_inside(&wt).unwrap(), vec![mnt.clone()], "the mount table lists it");
    assert!(poo::clean::mounts_inside(&mnt).unwrap().is_empty(), "a mount point is not inside itself");

    std::fs::write(poo_home.join("config/config.toml"), "[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::env::set_var("POO_HOME", &poo_home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    let item = || {
        let report = scan::scan(&cfg, &cat, &ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() });
        report
            .items
            .iter()
            .find(|i| Path::new(&i.path) == wt && i.action.kind == ActionKind::WorktreeRemove)
            .cloned()
            .unwrap_or_else(|| panic!("no worktree item: {:?}", report.items.iter().map(|i| &i.path).collect::<Vec<_>>()))
    };
    let clean = |item: &Item| {
        // The strongest mode: no flag lets the removal cross into another volume.
        let mut opts = poo::clean::CleanOptions::from_config(&cfg, RiskLevel::Danger, false, "cli");
        opts.hot_minutes = 0;
        poo::clean::clean(std::slice::from_ref(item), &cat, &opts).results.remove(0)
    };

    let r = clean(&item());
    let reason = r.reason.clone().unwrap_or_default();
    assert_ne!(r.status, "cleaned", "the worktree was removed: {:?}", r);
    assert!(reason.contains("another volume is mounted at cache/"), "names the mount: {}", reason);
    assert_eq!(std::fs::read_to_string(mnt.join("data.txt")).unwrap(), "precious", "the mounted volume's file is untouched");
    assert!(wt.join("main.rs").is_file() && wt.join(".git").is_file(), "the checkout is intact");
    let list = git(&repo, &["worktree", "list", "--porcelain"], 20).unwrap();
    assert!(list.contains(&wt.to_string_lossy().to_string()), "git still knows the worktree: {}", list);

    // Unmounted, the same clean goes ahead: the mount was what kept it.
    drop(mounted);
    let r = clean(&item());
    assert_eq!(r.status, "cleaned", "{:?}", r);
    assert!(!wt.exists(), "the worktree is gone");
    let _ = std::fs::remove_dir_all(&base);
}
