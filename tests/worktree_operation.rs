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
    let paused = |i: &Item| i.risks.iter().any(|r| r.tag == "git-operation" && r.level == RiskLevel::Danger);
    assert!(!item.report_only && item.bucket == "worktrees");
    assert!(item.tier == Tier::Protected && paused(&item));
    assert!(cat.plans.iter().all(|plan| !poo::plan::eligible(plan, &item)));
    assert!(item.reasons[0].contains("bisect"));
    assert_eq!(item.risks[0].tag, "git-operation");
    assert!(item.risks.iter().any(|r| r.tag == "recent"));
    assert!(!paused(&worktree_item(&report, &sibling)));
    assert!(clean::admit(&item, &cat, &danger, &[]).unwrap_err().contains("bisect"));

    git(&wt, &["bisect", "reset"]);
    assert!(clean::admit(&item, &cat, &danger, &[]).is_ok());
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
        if marker == "rebase-apply" {
            std::fs::write(gd.join("rebase-apply/applying"), "").unwrap();
            check("am");
            std::fs::remove_file(gd.join("rebase-apply/applying")).unwrap();
        }
        std::fs::remove_dir(gd.join(marker)).unwrap();
    }
    std::fs::create_dir(gd.join("sequencer")).unwrap();
    for (todo, op) in [("pick abcdef0 fix", "cherry-pick"), ("revert abcdef0 fix", "revert")] {
        std::fs::write(gd.join("sequencer/todo"), todo).unwrap();
        check(op);
    }
    std::fs::remove_dir_all(gd.join("sequencer")).unwrap();

    let finished = worktree_item(&scan::scan(&cfg, &cat, &opts), &wt);
    assert!(!paused(&finished));
    let res = clean::clean(&[finished], &cat, &danger);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);

    // A single --no-commit cherry-pick can leave conflicts without CHERRY_PICK_HEAD.
    let out = Command::new("git").current_dir(&sibling).args(["cherry-pick", "-n", "main~1"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(git(&sibling, &["status", "--porcelain"]), "UU file");
    let mut no_stash = danger;
    no_stash.backup.stash_dirty = false;
    let res = clean::clean(&[worktree_item(&report, &sibling)], &cat, &no_stash);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    assert!(res.results[0].reason.as_deref().unwrap().contains("cherry-pick"));
    git(&sibling, &["add", "file"]);
    assert!(poo::providers::git::check_no_operation(&sibling).is_ok());
    std::fs::remove_dir_all(&base).unwrap();
}
