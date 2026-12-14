#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::scan::{self, ScanOptions};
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

fn worktree_item(report: &Report, wt: &Path) -> Item {
    let p = wt.to_string_lossy();
    report.items.iter().find(|i| i.path == p).unwrap_or_else(|| panic!("no item for {}", p)).clone()
}

#[test]
fn unfinished_git_operations_keep_only_their_own_worktree() {
    let base = std::env::temp_dir().join(format!("poo-operation-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    for d in [&dev, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(base.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    assert!(cat.errors.is_empty(), "{:?}", cat.errors);

    git(&dev, &["init", "-q", "repo"]);
    let repo = dev.join("repo");
    for n in ["one", "two", "three"] {
        std::fs::write(repo.join("file"), n).unwrap();
        git(&repo, &["add", "file"]);
        git(&repo, &["commit", "-qm", n]);
    }
    let wt = dev.join("bisecting");
    let sibling = dev.join("sibling");
    for path in [&wt, &sibling] {
        git(&repo, &["worktree", "add", "-q", "--detach", &path.to_string_lossy(), "main"]);
    }
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() };
    let stale = worktree_item(&scan::scan(&cfg, &cat, &opts), &wt);
    git(&wt, &["bisect", "start", "main", "main~2"]);
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    let danger = CleanOptions { mode: RiskLevel::Danger, ..Default::default() };
    let res = clean::clean(&[stale], &cat, &danger);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    assert!(res.results[0].reason.as_deref().unwrap().contains("bisect"));

    let report = scan::scan(&cfg, &cat, &opts);
    let item = worktree_item(&report, &wt);
    assert!(item.report_only && item.tier == Tier::Protected);
    assert!(item.reasons.iter().any(|r| r.contains("bisect")));
    assert!(!worktree_item(&report, &sibling).report_only);

    git(&wt, &["bisect", "reset"]);
    // Outside a bisect, Git can pause with a single head file, a rebase
    // directory, or a sequence whose next commit hasn't started yet.
    let gd = poo::providers::git::git_dir(&wt).unwrap();
    let check = |operation: &str| {
        let why = poo::providers::git::check_no_operation(&wt).unwrap_err();
        assert!(why.contains(&format!("git {} in progress", operation)), "{}", why);
    };
    for (marker, op) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert")] {
        std::fs::write(gd.join(marker), "").unwrap();
        check(op);
        std::fs::remove_file(gd.join(marker)).unwrap();
    }
    for marker in ["rebase-merge", "rebase-apply"] {
        std::fs::create_dir(gd.join(marker)).unwrap();
        check("rebase");
        std::fs::remove_dir(gd.join(marker)).unwrap();
    }
    std::fs::create_dir(gd.join("sequencer")).unwrap();
    for (todo, op) in [("pick abcdef0 fix", "cherry-pick"), ("revert abcdef0 fix", "revert")] {
        std::fs::write(gd.join("sequencer/todo"), todo).unwrap();
        check(op);
    }
    std::fs::remove_dir_all(gd.join("sequencer")).unwrap();

    let finished = worktree_item(&scan::scan(&cfg, &cat, &opts), &wt);
    assert!(!finished.report_only);
    let res = clean::clean(&[finished], &cat, &danger);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    std::fs::remove_dir_all(&base).unwrap();
}
