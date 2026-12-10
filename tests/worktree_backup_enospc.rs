//! A worktree whose ignored config files cannot be backed up stays: on a full disk (a real
//! ENOSPC from a tiny mounted disk image holding the backups) the copy fails and the clean
//! stops before stashing, staging or `git worktree remove`. Throwaway HOME and POO_HOME.
//! macOS only: it mounts the image with hdiutil.
#![cfg(target_os = "macos")]

use poo::catalog;
use poo::config::Config;
use poo::model::*;
use poo::providers::git::git;
use poo::scan::{self, ScanOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Detaches the disk image however the test ends.
struct Mounted(PathBuf);

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").args(["detach", "-force", "-quiet"]).arg(&self.0).status();
    }
}

/// Fills the volume, then frees `leave` bytes, so a small write still fits and a larger one
/// does not.
fn fill(vol: &Path, leave: u64) {
    let f = vol.join("filler");
    let mut out = std::fs::File::create(&f).unwrap();
    let chunk = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        match out.write(&chunk) {
            Ok(0) => break,
            Ok(n) => written += n as u64,
            Err(_) => break,
        }
        if out.flush().is_err() {
            break;
        }
    }
    drop(out);
    let _ = std::fs::OpenOptions::new().write(true).open(&f).unwrap().set_len(written.saturating_sub(leave));
}

#[test]
fn a_full_disk_during_the_config_backup_keeps_the_worktree() {
    let base = std::env::temp_dir().join(format!("poo-enospc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    let repo = dev.join("app");
    let poo_home = base.join("poo");
    let vol = base.join("vol");
    for d in [&repo, &poo_home.join("config"), &poo_home.join("state"), &vol] {
        std::fs::create_dir_all(d).unwrap();
    }

    // A 4 MB volume for the backups.
    let img = base.join("small.dmg");
    let made = Command::new("hdiutil").args(["create", "-quiet", "-size", "4m", "-fs", "HFS+", "-volname", "poo-enospc", "-layout", "NONE"]).arg(&img).status().unwrap();
    assert!(made.success(), "hdiutil create");
    let att = Command::new("hdiutil").args(["attach", "-quiet", "-nobrowse", "-mountpoint"]).arg(&vol).arg(&img).status().unwrap();
    assert!(att.success(), "hdiutil attach");
    let _mounted = Mounted(vol.clone());
    std::os::unix::fs::symlink(&vol, poo_home.join("state/backups")).unwrap();

    let run = |dir: &Path, args: &[&str]| assert!(git(dir, args, 20).is_some(), "git {:?}", args);
    run(&repo, &["init", "--quiet", "-b", "main"]);
    std::fs::write(repo.join("main.rs"), "fn main() {}").unwrap();
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "init"]);
    run(&repo, &["worktree", "add", "--quiet", "-b", "wt", "../wt"]);
    let wt = dev.join("wt");
    // An ignored config file under backup.max_file_bytes (1 MB) and bigger than what is free.
    let env = vec![b'k'; 600_000];
    std::fs::write(wt.join(".env"), &env).unwrap();
    fill(&vol, 128 * 1024);

    std::fs::write(poo_home.join("config/config.toml"), "[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::fs::create_dir_all(base.join("tmp")).unwrap();
    std::env::set_var("POO_HOME", &poo_home);
    let cfg = Config::load().unwrap();
    assert!(cfg.backup.config_files, "the config backup is on by default");
    let cat = catalog::load(&cfg);
    let report = scan::scan(&cfg, &cat, &ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() });
    let item = report
        .items
        .iter()
        .find(|i| Path::new(&i.path) == wt && i.action.kind == ActionKind::WorktreeRemove)
        .cloned()
        .unwrap_or_else(|| panic!("no worktree item: {:?}", report.items.iter().map(|i| &i.path).collect::<Vec<_>>()));

    // Picked by the user with --include-in-use: the backup is all that stands in the way.
    let mut opts = poo::clean::CleanOptions::from_config(&cfg, RiskLevel::Force, false, "cli");
    opts.hot_minutes = 0;
    let res = poo::clean::clean(std::slice::from_ref(&item), &cat, &opts);
    let r = &res.results[0];
    let reason = r.reason.clone().unwrap_or_default();

    assert_ne!(r.status, "cleaned", "the worktree was removed: {:?}", r);
    assert!(reason.contains("could not back up ignored files") && reason.contains("No space left on device"), "the copy itself failed with ENOSPC: {}", reason);
    assert_eq!(std::fs::read(wt.join(".env")).unwrap(), env, "the config file is untouched");
    assert!(wt.join("main.rs").is_file() && wt.join(".git").is_file(), "the checkout is intact");
    let list = git(&repo, &["worktree", "list", "--porcelain"], 20).unwrap();
    assert!(list.contains(&wt.to_string_lossy().to_string()), "git still knows the worktree: {}", list);
    // No half-copied backup, and no record of one (the clean's auto-prune may write an empty
    // index).
    let left: Vec<_> = walk(&vol).into_iter().filter(|p| p.file_name().is_some_and(|n| n != "filler" && n != "index.jsonl")).filter(|p| p.is_file()).collect();
    assert!(left.is_empty(), "no partial backup is left behind: {:?}", left);
    assert!(poo::backup::list().is_empty(), "no backup is recorded: {:?}", poo::backup::list());

    drop(_mounted);
    let _ = std::fs::remove_dir_all(&base);
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            out.extend(walk(&p));
        }
        out.push(p);
    }
    out
}
