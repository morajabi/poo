//! Removing a worktree with backup.ignored_data on: data folders a rule knows (archives,
//! notebook checkpoints, local databases) are backed up like any other data; a removal that
//! is refused leaves no backup behind; a backup the budget could not keep refuses the removal
//! instead of vanishing; and restore --to never writes through a link.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::scan::{self, ScanOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(p: &Path, bytes: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![7u8; bytes]).unwrap();
}

#[test]
fn worktree_backups_keep_what_they_promise() {
    let base = std::env::temp_dir().join(format!("poo-wt-data-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    for d in [&dev, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        base.join("poo/config/config.toml"),
        "[scan]\nmin_item_bytes = 1\n\n[backup]\nignored_data = true\nmax_file_bytes = 10000\nmax_total_bytes = 50000000\n",
    )
    .unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    let mut failed: Vec<String> = vec![];

    let repo = dev.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), "*.xcarchive\n.ipynb_checkpoints/\n.wrangler/\nnotes/\n").unwrap();
    std::fs::write(repo.join("wrangler.toml"), "name='x'\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() };
    let force = |b: &poo::config::BackupConfig| CleanOptions { mode: RiskLevel::Force, backup: b.clone(), ..Default::default() };
    let item = |p: &Path| scan::scan(&cfg, &cat, &opts).items.into_iter().find(|i| Path::new(&i.path) == p).expect("worktree item");

    // A: folders rules call data are backed up with the rest.
    let a = dev.join("repo-a");
    git(&repo, &["worktree", "add", "-q", "-b", "a", &a.to_string_lossy()]);
    let data = ["Release.xcarchive/dSYMs/App.app.dSYM/blob", ".ipynb_checkpoints/analysis-checkpoint.ipynb", ".wrangler/state/v3/d1/db.sqlite", "notes/n.md"];
    for f in data {
        write(&a.join(f), 20_000);
    }
    let res = clean::clean(&[item(&a)], &cat, &force(&cfg.backup));
    if res.results[0].status != "cleaned" {
        failed.push(format!("A was not removed: {:?}", res.results[0].reason));
    }
    let saved = poo::backup::list().into_iter().find(|b| b.source == a.to_string_lossy()).and_then(|b| b.path).map(PathBuf::from);
    for f in data {
        if !saved.as_ref().is_some_and(|p| p.join(f).exists()) {
            failed.push(format!("A: {} was erased without a backup", f));
        }
    }

    // restore --to never follows a link out of the folder.
    if let Some(b) = poo::backup::list().into_iter().find(|b| b.source == a.to_string_lossy()) {
        let to = base.join("recreated");
        let outside = base.join("outside");
        std::fs::create_dir_all(&to).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, to.join("notes")).unwrap();
        let r = poo::backup::restore(&b.id, Some(&to)).map(|x| x.0).unwrap_or_else(|e| e.to_string());
        if outside.join("n.md").exists() {
            failed.push("restore --to wrote through a link outside the folder".into());
        }
        if !to.join(".wrangler/state/v3/d1/db.sqlite").exists() || !r.contains("skipped 1 file") {
            failed.push(format!("restore --to: {}", r));
        }
    }

    // B: dirty after the scan; each refused removal leaves no backup.
    let bw = dev.join("repo-b");
    git(&repo, &["worktree", "add", "-q", "-b", "b", &bw.to_string_lossy()]);
    write(&bw.join("notes/big.bin"), 40_000);
    let ib = item(&bw);
    std::fs::write(bw.join("wrangler.toml"), "changed\n").unwrap();
    let mut b2 = cfg.backup.clone();
    b2.stash_dirty = false;
    let before = poo::backup::list().len();
    for _ in 0..3 {
        let res = clean::clean(&[ib.clone()], &cat, &force(&b2));
        if res.results[0].status == "cleaned" || res.results[0].notes.iter().any(|n| n.contains("backed up")) {
            failed.push(format!("B: {} {:?}", res.results[0].status, res.results[0].notes));
        }
    }
    if poo::backup::list().len() != before {
        failed.push(format!("B: refused removals left {} backups", poo::backup::list().len() - before));
    }

    // C: more than the whole budget keeps: the worktree stays, no backup to lose.
    let cw = dev.join("repo-c");
    git(&repo, &["worktree", "add", "-q", "-b", "c", &cw.to_string_lossy()]);
    write(&cw.join("notes/results.bin"), 3_000_000);
    let mut b3 = cfg.backup.clone();
    b3.max_total_bytes = 10_000_000;
    b3.max_backup_bytes = 2_000_000;
    let res = clean::clean(&[item(&cw)], &cat, &force(&b3));
    let reason = res.results[0].reason.clone().unwrap_or_default();
    if res.results[0].status == "cleaned" || !reason.contains("backup.max_backup_bytes") || !cw.join("notes/results.bin").exists() {
        failed.push(format!("C: {} {:?}", res.results[0].status, reason));
    }

    // D: two worktrees in one clean, each within the budget, both together over it: the clean
    // keeps both backups it reports (older ones may go, never these).
    let mut ids = vec![];
    for name in ["repo-d1", "repo-d2"] {
        let w = dev.join(name);
        git(&repo, &["worktree", "add", "-q", "-b", name, &w.to_string_lossy()]);
        write(&w.join("notes/results.bin"), 1_200_000);
        ids.push(w);
    }
    let items: Vec<_> = ids.iter().map(|w| item(w)).collect();
    let res = clean::clean(&items, &cat, &force(&b3));
    for (w, r) in ids.iter().zip(&res.results) {
        let kept = poo::backup::list().into_iter().find(|b| b.source == w.to_string_lossy());
        if r.status != "cleaned" || !kept.and_then(|b| b.path).is_some_and(|p| Path::new(&p).join("notes/results.bin").exists()) {
            failed.push(format!("D: the backup this clean reported for {} is gone ({} {:?})", w.display(), r.status, r.notes));
        }
    }

    let _ = std::fs::remove_dir_all(&base);
    assert!(failed.is_empty(), "{:#?}", failed);
}
