//! Worktrees reached through a symlinked folder (/tmp, a linked ~/code) are removed by the
//! path git has on record, and one removed by someone else after the scan is reported as
//! gone, not as a git failure. One test: env vars are process-wide.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use std::path::Path;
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

fn item(wt: &Path, repo: &Path) -> Item {
    serde_json::from_value(serde_json::json!({
        "id": poo::util::short_hash(&wt.to_string_lossy()), "path": wt, "name": wt.file_name().unwrap().to_string_lossy(),
        "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "total_frees": 1, "files": 1,
        "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo,
    }))
    .unwrap()
}

#[test]
fn worktrees_are_removed_by_the_path_git_recorded() {
    let base = std::env::temp_dir().join(format!("poo-wt-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let repo = home.join("dev/repo");
    let real = home.join("real-trees");
    for d in [&repo, &real, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    // ~/trees -> ~/real-trees: the worktree is added through the link.
    std::os::unix::fs::symlink(&real, home.join("trees")).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());

    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "a"]);
    let linked = home.join("trees/feature");
    git(&repo, &["worktree", "add", "-q", "-b", "feature", &linked.to_string_lossy()]);
    let resolved = real.join("feature");
    assert!(resolved.exists());

    // The scan reports the resolved path; git recorded the linked one.
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&[item(&resolved, &repo)], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(!resolved.exists());
    assert!(!git(&repo, &["worktree", "list"]).contains("feature"));

    // Removed by someone else after the scan: reported as gone, not as a git failure.
    let other = home.join("dev/other");
    git(&repo, &["worktree", "add", "-q", "-b", "other", &other.to_string_lossy()]);
    git(&repo, &["worktree", "remove", "--force", &other.to_string_lossy()]);
    let res = clean::clean(&[item(&other, &repo)], &cat, &force);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    assert_eq!(res.results[0].reason.as_deref(), Some("no longer exists"));

    // Still on disk, but git forgot it after the scan: left alone with that reason, before
    // any backup is taken.
    let lost = home.join("dev/lost");
    git(&repo, &["worktree", "add", "-q", "-b", "lost", &lost.to_string_lossy()]);
    std::fs::remove_dir_all(repo.join(".git/worktrees/lost")).unwrap();
    let backups = || std::fs::read_dir(base.join("poo/state/backups")).map(|d| d.count()).unwrap_or(0);
    let before = backups();
    let res = clean::clean(&[item(&lost, &repo)], &cat, &force);
    let reason = res.results[0].reason.clone().unwrap_or_default();
    assert!(reason.contains("git no longer lists this folder"), "{:?}", res.results[0]);
    assert!(lost.join("a.txt").exists());
    assert!(!git(&repo, &["branch", "--list", "poo/*"]).contains("poo/"), "no rescue branch for it");
    assert_eq!(backups(), before, "no backup for it");

    std::fs::remove_dir_all(&base).unwrap();
}
