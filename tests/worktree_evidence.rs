//! An ID identifies a path, not a permanent approval of whatever is checked out there.
#![cfg(unix)]

use poo::{catalog, clean::{admit, CleanOptions}, config::Config, model::{Report, RiskLevel, Tier}, providers::git, scan::{self, ScanOptions}};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

fn run(dir: &Path, args: &[&str]) -> String {
    let output = git::command(dir).args(["-c", "user.name=test", "-c", "user.email=t@example.org"]).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[test]
fn old_worktree_ids_cannot_approve_a_different_checkout_or_tracked_edits() {
    let base = std::env::temp_dir().join(format!("poo-evidence-{}", std::process::id()));
    fs::create_dir_all(base.join("home/dev/repo")).unwrap();
    let base = base.canonicalize().unwrap();
    let root = base.join("home/dev");
    let repo = root.join("repo");
    let wt = root.join("wt");
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_ISOLATED", "1");
    std::env::remove_var("POO_STATE_DIR");
    let mut cfg = Config::default();
    cfg.scan.pr_lookup = false;
    cfg.scan.min_item_bytes = 1;
    cfg.backup.stash_dirty = false;
    let cat = catalog::load(&cfg);
    let git = |args: &[&str]| run(&repo, args);
    git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("package.json"), "{}").unwrap();
    fs::write(repo.join(".gitignore"), "/node_modules/\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let base_commit = git(&["rev-parse", "HEAD"]);
    git(&["worktree", "add", "-qb", "feat", "../wt"]);
    fs::write(wt.join("work"), "important").unwrap();
    run(&wt, &["add", "work"]);
    run(&wt, &["commit", "-qm", "feat"]);
    git(&["merge", "--ff-only", "feat"]);
    let modules = wt.join("node_modules");
    fs::create_dir(&modules).unwrap();
    fs::write(modules.join("vendor.js"), "initial").unwrap();

    let opts = ScanOptions { roots: Some(vec![wt.clone()]), roots_only: true, full: true, ..Default::default() };
    let scan = || scan::scan(&cfg, &cat, &opts);
    let at = |report: &Report, path: &Path| report.items.iter().find(|i| Path::new(&i.path) == path).cloned().unwrap();
    let report = scan();
    let folder = at(&report, &wt);
    let output = at(&report, &modules);
    assert_eq!(folder.meta["merged"], true);
    let force = CleanOptions::from_config(&cfg, RiskLevel::Force, true, "cli");
    for i in [&folder, &output] {
        assert!(admit(i, &cat, &force, &[]).is_ok(), "{:?}", admit(i, &cat, &force, &[]));
    }

    // Same exact commit, no worktree files modified.
    run(&wt, &["checkout", "-qb", "different"]);
    for i in [&folder, &output] {
        assert!(admit(i, &cat, &force, &[]).unwrap_err().contains("branch or commit changed"));
    }
    run(&wt, &["checkout", "-q", "feat"]);
    git(&["worktree", "lock", "../wt"]);
    assert!(admit(&folder, &cat, &force, &[]).unwrap_err().contains("locked"));
    git(&["worktree", "unlock", "../wt"]);

    // The local default no longer contains this checkout.
    git(&["update-ref", "refs/heads/main", &base_commit]);
    assert!(admit(&folder, &cat, &force, &[]).unwrap_err().contains("still landed"));

    // The local default lacks this commit. A merged PR for the exact
    // branch can establish that it landed, until the proof expires.
    git(&["remote", "add", "origin", "https://github.com/me/proj.git"]);
    let head = git(&["rev-parse", "feat"]);
    let gh = base.join("gh");
    fs::write(&gh, format!(r#"#!/bin/sh
echo "$*" >> "$HOME/gh.log"
case "$*" in
    *"/pulls"*) echo '[{{"number":7,"merged_at":"2026-03-01T00:00:00Z","head":{{"ref":"feat","sha":"{head}","repo":{{"full_name":"me/proj"}}}},"base":{{"ref":"main","repo":{{"full_name":"me/proj"}}}}}}]' ;;
    *) echo '{{"full_name":"me/proj","default_branch":"main","fork":false}}' ;;
esac
"#)).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", base.display()));
    std::env::remove_var("POO_NO_GH");
    let mut online = cfg.clone();
    online.scan.pr_lookup = true;
    let remote = at(&scan::scan(&online, &cat, &opts), &wt);
    assert_eq!(remote.meta["landed_by"], "pr");
    let allowed = CleanOptions::from_config(&online, RiskLevel::Force, true, "cli");
    let calls = || fs::read(base.join("home/gh.log")).unwrap();
    let before = calls();
    assert!(admit(&remote, &cat, &allowed, &[]).is_ok());
    assert!(admit(&remote, &cat, &force, &[]).unwrap_err().contains("still landed"));
    let cache = poo::config::state_dir().join("prs.json");
    let mut entries: serde_json::Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    for entry in entries.as_object_mut().unwrap().values_mut() {
        entry["checked_at"] = 0.into();
    }
    fs::write(&cache, serde_json::to_vec(&entries).unwrap()).unwrap();
    assert!(admit(&remote, &cat, &allowed, &[]).unwrap_err().contains("still landed"));
    assert_eq!(calls(), before, "cleanup must never query GitHub");

    run(&wt, &["add", "-f", "node_modules/vendor.js"]);
    fs::write(modules.join("vendor.js"), "edited, not committed").unwrap();
    let danger = CleanOptions::from_config(&cfg, RiskLevel::Danger, true, "cli");
    assert!(admit(&output, &cat, &danger, &[]).unwrap_err().contains("Git may track"));
    let fresh = scan();
    let edited = at(&fresh, &modules);
    assert_eq!(edited.tier, Tier::Protected);
    assert!(edited.report_only && edited.action.kind == poo::model::ActionKind::None);
    assert!(poo::ops::resolve_ids(&fresh, std::slice::from_ref(&edited.id)).is_err());
    assert!(admit(&edited, &cat, &danger, &[]).is_err());
    let dirty = at(&fresh, &wt);
    assert!(dirty.risks.iter().any(|r| r.tag == "dirty" && r.level == RiskLevel::Danger && r.message.contains("discards")));
    fs::remove_dir_all(base).unwrap();
}
