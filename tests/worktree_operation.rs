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
    let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
    // Like every risk, it names the mode that removes it anyway: only the dangerous one.
    let res = clean::clean(&[stale], &cat, &force);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    let why = res.results[0].reason.as_deref().unwrap();
    assert!(why.contains("bisect") && why.contains("--dangerously-include-protected"), "{}", why);

    let report = scan::scan(&cfg, &cat, &opts);
    let item = worktree_item(&report, &wt);
    let paused = |i: &Item| i.risks.iter().any(|r| r.tag == "git-operation" && r.level == RiskLevel::Danger);
    assert!(!item.report_only && item.bucket == "worktrees");
    assert!(item.tier == Tier::Protected && paused(&item));
    assert!(item.reasons.iter().any(|reason| reason.contains("bisect")));
    assert!(item.risks.iter().any(|r| r.tag == "recent"));
    assert!(!paused(&worktree_item(&report, &sibling)));

    // The dangerous mode can override the operation on the checkout
    // that was actually reviewed. Reset returns to a different commit,
    // so the old approval must not carry over to that checkout.
    assert!(clean::admit(&item, &cat, &danger, &[]).is_ok());
    git(&wt, &["bisect", "reset"]);
    assert_ne!(item.meta["checkout_head"], git(&wt, &["rev-parse", "HEAD"]));
    let changed = clean::admit(&item, &cat, &danger, &[]).unwrap_err();
    assert!(changed.contains("branch or commit changed"), "{changed}");
    // Outside a bisect, Git can pause with a single head file, a rebase
    // directory, or a sequence whose next commit hasn't started yet.
    let gd = poo::providers::git::git_dir(&wt).unwrap();
    let check = |operation: &str| {
        let why = poo::providers::git::check_no_operation(&wt).unwrap_err();
        assert!(why.contains(&format!("git {} in progress", operation)), "{}", why);
    };
    let head = format!("{}\n", git(&wt, &["rev-parse", "HEAD"]));
    for (marker, op) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert")] {
        std::fs::write(gd.join(marker), &head).unwrap();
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
    assert!(clean::admit(&finished, &cat, &danger, &[]).is_ok());
    let res = clean::clean(&[finished], &cat, &danger);
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);

    // A single --no-commit cherry-pick can leave conflicts without CHERRY_PICK_HEAD.
    let out = Command::new("git").current_dir(&sibling).args(["cherry-pick", "-n", "main~1"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(git(&sibling, &["status", "--porcelain"]), "UU file");
    let res = clean::clean(&[worktree_item(&report, &sibling)], &cat, &force);
    assert_eq!(res.results[0].status, "skipped", "{:?}", res.results[0]);
    assert!(res.results[0].reason.as_deref().unwrap().contains("cherry-pick"));
    git(&sibling, &["add", "file"]);
    assert!(poo::providers::git::check_no_operation(&sibling).is_ok());
    std::fs::remove_dir_all(&base).unwrap();
}
