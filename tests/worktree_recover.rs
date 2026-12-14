#![cfg(unix)]
use poo::{
    backup, catalog,
    clean::{self, CleanOptions},
    config::Config,
    model::*,
};
use std::{path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn recover_saved_worktree_and_refuse_missing_pieces() {
    let base = std::env::temp_dir().join(format!("poo-recover-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home/dev/repo")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let home = base.join("home");
    let repo = home.join("dev/repo");
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_READ_ONLY");
    let cat = catalog::load(&Config::load().unwrap());
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), ".env\nlocal.env\n").unwrap();
    std::fs::write(repo.join("tracked"), "before\n").unwrap();
    git(&repo, &["add", ".gitignore", "tracked"]);
    git(&repo, &["commit", "-qm", "base"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let wt = home.join("dev/task");
    git(
        &repo,
        &["worktree", "add", "-qb", "feat", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("tracked"), "changed\n").unwrap();
    std::fs::write(wt.join(".env"), "synthetic\n").unwrap();
    std::fs::write(wt.join("local.env"), "another synthetic file\n").unwrap();
    let item: Item = serde_json::from_value(serde_json::json!({"id": "recovery-test", "path": wt, "name": "task", "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "files": 1, "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo})).unwrap();
    let res = clean::clean(
        &[item],
        &cat,
        &CleanOptions {
            mode: RiskLevel::Force,
            ..Default::default()
        },
    );
    assert_eq!(res.results[0].status, "cleaned", "{:?}", res.results[0]);
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args([
            "backups",
            "recover",
            "nope",
            "--to",
            base.join("unknown").to_str().unwrap(),
            "--text",
        ])
        .env("HOME", &home)
        .env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .output()
        .unwrap();
    assert_eq!(cli.status.code(), Some(3));
    let records = backup::recoveries();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.head, head);
    assert_eq!(r.branch.as_deref(), Some("feat"));
    assert_eq!(r.parts.len(), 2);
    assert!(r.parts.iter().all(|p| p.available));
    let target = home.join("dev/restored");
    assert!(backup::recover(&r.id, &target, true).unwrap().ok);
    assert!(!target.exists());
    let occupied = home.join("dev/occupied");
    std::fs::create_dir(&occupied).unwrap();
    assert!(!backup::recover(&r.id, &occupied, false).unwrap().ok);
    let dangling = home.join("dev/dangling");
    std::os::unix::fs::symlink(home.join("dev/nonexistent"), &dangling).unwrap();
    assert!(!backup::recover(&r.id, &dangling, false).unwrap().ok);
    assert!(std::fs::symlink_metadata(&dangling).unwrap().file_type().is_symlink());
    let caller = home.join("caller");
    std::fs::create_dir(&caller).unwrap();
    let target = caller.join("restored");
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .current_dir(&caller)
        .args(["backups", "recover", &r.id, "--to", "restored", "--yes", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    assert!(!repo.join("restored").exists());
    assert_eq!(
        std::fs::read_to_string(target.join("tracked")).unwrap(),
        "changed\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join(".env")).unwrap(),
        "synthetic\n"
    );
    assert_eq!(git(&target, &["rev-parse", "HEAD"]), head);
    let stash = r.parts.iter().find(|p| p.kind == "stash").unwrap();
    assert!(git(&repo, &["stash", "list", "--format=%H"])
        .lines()
        .any(|s| Some(s) == stash.stash_oid.as_deref()));
    // A stash made against another commit conflicts but remains available.
    std::fs::write(repo.join("tracked"), "stash change\n").unwrap();
    git(&repo, &["stash", "push", "-qm", "same synthetic message"]);
    let oid = git(&repo, &["rev-parse", "refs/stash"]);
    std::fs::write(repo.join("tracked"), "commit change\n").unwrap();
    git(&repo, &["add", "tracked"]);
    git(&repo, &["commit", "-qm", "conflicting change"]);
    let changed_head = git(&repo, &["rev-parse", "HEAD"]);
    let b = backup::record(backup::Backup { id: String::new(), at: 1, kind: "stash".into(), label: "conflict".into(), source: wt.to_string_lossy().into(), item: None, path: None, repo: Some(repo.to_string_lossy().into()), r#ref: Some("same synthetic message".into()), files: 1, bytes: 0, exists: true }).unwrap();
    let conflict = backup::record_recovery(backup::Recovery { id: String::new(), at: 1, label: "conflict".into(), source: wt.to_string_lossy().into(), repo: repo.to_string_lossy().into(), head: changed_head, branch: None, parts: vec![backup::RecoveryPart::from_backup(&b, Some(oid.clone()), vec![])], omitted: vec![] }).unwrap();
    // A newer stash with the same subject must not replace the recorded object.
    std::fs::write(repo.join("tracked"), "newer change\n").unwrap();
    git(&repo, &["stash", "push", "-qm", "same synthetic message"]);
    assert_ne!(git(&repo, &["rev-parse", "refs/stash"]), oid);
    let conflict_to = home.join("dev/conflict");
    let error = backup::recover(&conflict.id, &conflict_to, false).unwrap_err().to_string();
    assert!(error.contains("stash and backups are unchanged"), "{}", error);
    assert!(conflict_to.exists());
    assert!(git(&repo, &["stash", "list", "--format=%H"]).lines().any(|s| s == oid));
    let files = r.parts.iter().find(|p| p.kind == "files").unwrap();
    std::fs::remove_file(Path::new(files.r#ref.as_ref().unwrap()).join(".env")).unwrap();
    let missing = home.join("dev/missing");
    assert!(!backup::recover(&r.id, &missing, false).unwrap().ok);
    assert!(!missing.exists());
    assert!(Path::new(files.r#ref.as_ref().unwrap()).join("local.env").exists());
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "recover", &r.id, "--to", missing.to_str().unwrap(), "--dry-run", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(!cli.status.success());
    assert!(cli.stdout.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&cli.stderr).expect("one JSON document");
    assert!(json.to_string().contains("missing"));
    assert!(!missing.exists());
    // Dropping the exact stash leaves its index record but makes the part unavailable.
    let stash_list = git(&repo, &["stash", "list", "--format=%H"]);
    let position = stash_list.lines().position(|s| Some(s) == stash.stash_oid.as_deref()).unwrap();
    git(&repo, &["stash", "drop", &format!("stash@{{{}}}", position)]);
    let unavailable = backup::recoveries().into_iter().find(|v| v.id == r.id).unwrap();
    assert!(!unavailable.parts.iter().find(|p| p.kind == "stash").unwrap().available);
    let preview = backup::recover(&r.id, &missing, true).unwrap();
    assert!(preview.missing.iter().any(|m| m.contains("stash")));
    assert!(!missing.exists());
    let ids: Vec<_> = r.parts.iter().map(|p| p.backup_id.clone()).collect();
    let pruned = backup::prune(&ids, None, false, false);
    assert!(pruned.failed.is_empty(), "{:?}", pruned.failed);
    assert_eq!(pruned.pruned.len(), 2);
    let pruned_record = backup::recoveries().into_iter().find(|v| v.id == r.id).unwrap();
    assert_eq!(pruned_record.parts.len(), 2);
    assert!(pruned_record.parts.iter().all(|p| !p.available && p.r#ref.is_some()));
    assert!(!backup::recover(&r.id, &missing, false).unwrap().ok);
    assert!(!missing.exists());
    std::fs::remove_dir_all(base).unwrap();
}
