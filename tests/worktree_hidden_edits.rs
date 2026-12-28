//! Edits to files flagged `assume-unchanged` or `skip-worktree` never show in `git status`,
//! and `git stash push` skips them ("No local changes to save", exit 0). A worktree holding
//! them must count as dirty, and removing it must stash them first; when it cannot, the
//! flags go back as they were. Everything runs in a throwaway HOME and POO_HOME. One test:
//! env vars are process-wide.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::providers::git;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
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
fn hidden_edits_count_as_work_and_are_stashed_before_removal() {
    let base = std::env::temp_dir().join(format!("poo-hidden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let repo = home.join("dev/repo");
    for d in [&repo, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());

    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    for f in ["local.cfg", "sparse.cfg", "same.cfg", "gone.cfg"] {
        std::fs::write(repo.join(f), "committed\n").unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let wt = home.join("dev/feature");
    git(&repo, &["worktree", "add", "-q", "-b", "feature", &wt.to_string_lossy(), "main"]);
    git(&wt, &["update-index", "--assume-unchanged", "local.cfg", "same.cfg"]);
    git(&wt, &["update-index", "--skip-worktree", "sparse.cfg", "gone.cfg"]);
    std::fs::write(wt.join("local.cfg"), "my local tweak\n").unwrap();
    std::fs::write(wt.join("sparse.cfg"), "edited outside the cone\n").unwrap();
    std::fs::remove_file(wt.join("gone.cfg")).unwrap(); // what a sparse checkout looks like
    assert_eq!(git(&wt, &["status", "--porcelain"]), "", "git itself shows nothing");

    let dirty = git::dirty_state(&wt, &[]).unwrap();
    let mut hidden: Vec<String> = dirty.hidden.iter().map(|h| h.path.to_string_lossy().into_owned()).collect();
    hidden.sort();
    assert_eq!(hidden, ["local.cfg", "sparse.cfg"], "only flagged files whose content changed");
    assert!(dirty.is_dirty() && !dirty.has_stashable());
    let flags = || git(&wt, &["ls-files", "-v"]);
    let before = flags();

    // Safe mode refuses, and touches nothing.
    let res = clean::clean(&[item(&wt, &repo)], &cat, &CleanOptions::default());
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    assert!(wt.exists());
    assert_eq!(flags(), before);

    // In-use mode stashes the edits. When the removal then fails (a lock the report did not
    // know about), the worktree stays and the flags go back as they were.
    git(&repo, &["worktree", "lock", &wt.to_string_lossy()]);
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    let res = clean::clean(&[item(&wt, &repo)], &cat, &force);
    assert_ne!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(wt.exists());
    assert_eq!(flags(), before, "flags restored after a failed removal");
    let stashed = git(&repo, &["stash", "show", "-p", "--include-untracked", "stash@{0}"]);
    assert!(stashed.contains("+my local tweak") && stashed.contains("+edited outside the cone"), "{}", stashed);
    assert!(!stashed.contains("same.cfg") && !stashed.contains("gone.cfg"), "{}", stashed);

    // Unlocked, nothing is left to keep and the worktree goes.
    git(&repo, &["worktree", "unlock", &wt.to_string_lossy()]);
    assert!(!git::dirty_state(&wt, &[]).unwrap().is_dirty());
    let res = clean::clean(&[item(&wt, &repo)], &cat, &force);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    assert!(!wt.exists());

    let _ = std::fs::remove_dir_all(&base);
}
