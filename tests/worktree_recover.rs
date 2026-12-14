#![cfg(unix)]
use poo::{
    backup, catalog,
    clean::{self, CleanOptions},
    config::Config,
    model::*,
};
use std::{path::{Path, PathBuf}, process::Command};

struct FixtureDir(PathBuf);
impl Drop for FixtureDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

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

fn preview(id: &str, to: &Path, skip: bool) -> backup::RecoveryPlan {
    backup::preview_recovery(backup::recovery(id).unwrap().unwrap(), to, skip).unwrap()
}

fn execute(id: &str, to: &Path, skip: bool) -> anyhow::Result<backup::RecoveryPlan> {
    backup::execute_recovery(preview(id, to, skip), skip)
}

#[test]
fn recover_saved_worktree_and_refuse_missing_pieces() {
    let base = std::env::temp_dir().join(format!("poo-recover-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home/dev/repo")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let _cleanup = FixtureDir(base.clone());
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
    std::fs::write(repo.join(".gitignore"), ".env\nlocal.env\nbad-*\nnode_modules/\n").unwrap();
    std::fs::write(repo.join("tracked"), "before\n").unwrap();
    std::fs::write(repo.join("package.json"), "{}\n").unwrap();
    git(&repo, &["add", ".gitignore", "tracked", "package.json"]);
    git(&repo, &["commit", "-qm", "base"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let wt = home.join("dev/task");
    git(
        &repo,
        &["worktree", "add", "-qb", "feat", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("tracked"), "staged\n").unwrap();
    git(&wt, &["add", "tracked"]);
    std::fs::write(wt.join("tracked"), "changed\n").unwrap();
    std::fs::write(wt.join(".env"), "synthetic\n").unwrap();
    std::fs::write(wt.join("local.env"), "another synthetic file\n").unwrap();
    std::os::unix::fs::symlink("outside", wt.join("bad-link")).unwrap();
    use std::os::unix::ffi::OsStrExt;
    let non_utf = std::ffi::OsStr::from_bytes(b"bad-\xff.env");
    let supports_non_utf = std::fs::write(wt.join(non_utf), "synthetic non utf\n").is_ok();
    if !supports_non_utf { eprintln!("skipping non-UTF-8 filename: fixture filesystem does not support it"); }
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
    let records = backup::recoveries().unwrap();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.head, head);
    assert_eq!(r.branch.as_deref(), Some("feat"));
    assert_eq!(r.parts.len(), 2);
    assert!(r.omitted.iter().any(|s| s.contains("symbolic links")));
    assert!(r.parts.iter().all(|p| p.available));
    let manifest = backup::dir().join("recoveries").join(format!("{}.json", r.id));
    manifest_storage(&base, &home, r, &manifest);
    let read_only_target = home.join("dev/read-only");
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "recover", &r.id, "--to", read_only_target.to_str().unwrap(), "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_READ_ONLY", "1").env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&cli.stdout).unwrap()["ok"], true);
    assert!(!read_only_target.exists());
    let target = home.join("dev/restored");
    assert!(preview(&r.id, &target, false).ok);
    assert!(!target.exists());
    assert!(!preview(&r.id, &home.join("no-parent/target"), false).ok);
    let occupied = home.join("dev/occupied");
    std::fs::create_dir(&occupied).unwrap();
    assert!(!execute(&r.id, &occupied, false).unwrap().ok);
    let dangling = home.join("dev/dangling");
    std::os::unix::fs::symlink(home.join("dev/nonexistent"), &dangling).unwrap();
    assert!(!execute(&r.id, &dangling, false).unwrap().ok);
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
    assert_eq!(git(&target, &["show", ":tracked"]), "staged");
    if supports_non_utf { assert_eq!(std::fs::read_to_string(target.join(non_utf)).unwrap(), "synthetic non utf\n"); }
    let stash = r.parts.iter().find(|p| p.kind == "stash").unwrap();
    assert!(git(&repo, &["stash", "list", "--format=%H"])
        .lines()
        .any(|s| Some(s) == stash.stash_oid.as_deref()));
    let (b, conflict, oid) = stash_conflict(&home, &repo, &wt);
    let files = r.parts.iter().find(|p| p.kind == "files").unwrap();
    let files_dir = Path::new(files.r#ref.as_ref().unwrap());
    std::fs::rename(files_dir.join(".env"), files_dir.join("renamed-env")).unwrap();
    assert!(!preview(&r.id, &home.join("dev/swapped"), false).ok);
    std::fs::rename(files_dir.join("renamed-env"), files_dir.join(".env")).unwrap();
    std::fs::remove_file(files_dir.join(".env")).unwrap();
    let missing = home.join("dev/missing");
    assert!(!execute(&r.id, &missing, false).unwrap().ok);
    assert!(!missing.exists());
    assert!(Path::new(files.r#ref.as_ref().unwrap()).join("local.env").exists());
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "recover", &r.id, "--to", missing.to_str().unwrap(), "--dry-run", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success());
    let json: serde_json::Value = serde_json::from_slice(&cli.stdout).expect("one JSON document");
    assert_eq!(json["ok"], false);
    assert!(json["missing"].as_array().unwrap().iter().any(|entry| entry.as_str().unwrap().contains(&files.backup_id)));
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "recover", &r.id, "--to", missing.to_str().unwrap(), "--yes", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert_eq!(cli.status.code(), Some(2));
    let error: serde_json::Value = serde_json::from_slice(&cli.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "missing");
    // Partial loss cannot be skipped, even with explicit opt-in.
    let partial = preview(&r.id, &missing, true);
    assert!(!partial.ok && partial.skipped_files.is_empty());
    let pruned = backup::prune(&[files.backup_id.clone()], None, false, false);
    assert!(pruned.failed.is_empty());
    let plan = preview(&r.id, &missing, true);
    assert!(plan.ok && plan.skipped_files.len() == 1);
    let mut stale_preview = preview(&r.id, &missing, true);
    stale_preview.skipped_files.clear();
    let stale = backup::execute_recovery(stale_preview, true).unwrap();
    assert!(!stale.ok && !missing.exists());
    assert!(!preview(&r.id, &missing, false).ok);
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "recover", &r.id, "--to", missing.to_str().unwrap(), "--skip-missing-files", "--yes", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    let json: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(json["skipped_files"].as_array().unwrap().len(), 1);
    assert!(String::from_utf8_lossy(&cli.stderr).contains("will be skipped"));
    assert_eq!(std::fs::read_to_string(missing.join("tracked")).unwrap(), "changed\n");
    let missing = home.join("dev/missing-stash");
    // Dropping the exact stash leaves its index record but makes the part unavailable.
    let stash_list = git(&repo, &["stash", "list", "--format=%H"]);
    let position = stash_list.lines().position(|s| Some(s) == stash.stash_oid.as_deref()).unwrap();
    git(&repo, &["stash", "drop", &format!("stash@{{{}}}", position)]);
    let unavailable = backup::recoveries().unwrap().into_iter().find(|v| v.id == r.id).unwrap();
    assert!(!unavailable.parts.iter().find(|p| p.kind == "stash").unwrap().available);
    let plan = preview(&r.id, &missing, false);
    assert!(plan.missing.iter().any(|m| m.contains("stash")));
    assert!(!preview(&r.id, &missing, true).ok);
    assert!(!missing.exists());
    // Explicitly forgetting a recovery leaves every component untouched.
    let forgotten_backup = backup::record(backup::Backup { id: String::new(), label: "forgotten".into(), ..b.clone() }).unwrap();
    let forgotten = backup::record_recovery(backup::Recovery { id: String::new(), parts: vec![backup::RecoveryPart::from_backup(&forgotten_backup, Some(oid.clone()))], ..r.clone() }).unwrap();
    let index_before = std::fs::read(backup::dir().join("index.jsonl")).unwrap();
    for extra in ["--dry-run", "--yes"] {
        let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
            .args(["backups", "prune", &forgotten.id, extra, "--json"])
            .env("HOME", &home).env("POO_HOME", base.join("poo"))
            .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
        assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
        assert_eq!(backup::recovery(&forgotten.id).unwrap().is_some(), extra == "--dry-run");
        assert_eq!(std::fs::read(backup::dir().join("index.jsonl")).unwrap(), index_before);
    }
    let ids: Vec<_> = vec![stash.backup_id.clone()];
    let pruned = backup::prune(&ids, None, false, false);
    assert!(pruned.failed.is_empty(), "{:?}", pruned.failed);
    assert!(pruned.pruned.contains(&stash.backup_id));
    assert!(pruned.pruned.contains(&r.id));
    assert!(backup::recovery(&r.id).unwrap().is_none());
    assert!(!missing.exists());
    // Clean removals have distinct records.
    let clean_wt = home.join("dev/clean");
    for branch in ["clean-one", "clean-two"] {
        git(&repo, &["worktree", "add", "-qb", branch, clean_wt.to_str().unwrap()]);
        if branch == "clean-one" {
            std::fs::create_dir(clean_wt.join("node_modules")).unwrap();
            std::fs::write(clean_wt.join("node_modules/dependency"), "synthetic\n").unwrap();
        }
        let item: Item = serde_json::from_value(serde_json::json!({"id": branch, "path": clean_wt, "name": "clean", "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "files": 1, "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo})).unwrap();
        let result = clean::clean(&[item], &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() });
        assert_eq!(result.results[0].status, "cleaned", "{:?}", result.results[0]);
    }
    let clean_records: Vec<_> = backup::recoveries().unwrap().into_iter().filter(|r| r.source == clean_wt.to_string_lossy()).collect();
    assert_eq!(clean_records.len(), 2);
    assert_ne!(clean_records[0].id, clean_records[1].id);
    assert!(clean_records.iter().all(|r| r.parts.is_empty()));
    assert!(clean_records.iter().find(|r| r.branch.as_deref() == Some("clean-one")).unwrap().omitted.iter().any(|s| s.contains("build output")));

    // Age pruning expires old empty manifests, but not current records or records
    // with retained components. Read-only and dry-run do not delete metadata.
    let old = backup::record_recovery(backup::Recovery { id: String::new(), at: 1, ..clean_records[0].clone() }).unwrap();
    let retained_backup = backup::record(backup::Backup { id: String::new(), label: "retained".into(), ..b.clone() }).unwrap();
    let retained = backup::record_recovery(backup::Recovery { id: String::new(), at: 1, parts: vec![backup::RecoveryPart::from_backup(&retained_backup, Some(oid.clone()))], ..conflict.clone() }).unwrap();
    let preview = backup::prune(&[], Some(1), true, true);
    assert!(preview.pruned.contains(&old.id));
    assert!(backup::recovery(&old.id).unwrap().is_some());
    std::env::set_var("POO_READ_ONLY", "1");
    backup::prune(&[old.id.clone()], None, false, false);
    std::env::remove_var("POO_READ_ONLY");
    assert!(backup::recovery(&old.id).unwrap().is_some());
    let result = backup::prune(&[], Some(1), true, false);
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert!(backup::recovery(&old.id).unwrap().is_none());
    assert!(backup::recovery(&retained.id).unwrap().is_some());
    assert!(clean_records.iter().all(|r| backup::recovery(&r.id).unwrap().is_some()));
    let all_old = backup::record_recovery(backup::Recovery { id: String::new(), at: 1, ..clean_records[0].clone() }).unwrap();
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "prune", "--all", "--yes", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    assert!(backup::recovery(&all_old.id).unwrap().is_none());
    let outside = poo::config::state_dir().join("escape.json");
    std::fs::write(&outside, "sentinel").unwrap();
    let malicious = manifest.parent().unwrap().join("abcdef123456.json");
    let mut bad = serde_json::to_value(&retained).unwrap();
    bad["id"] = "../../escape".into();
    std::fs::write(&malicious, serde_json::to_vec(&bad).unwrap()).unwrap();
    backup::prune(&["../../escape".into()], None, false, false);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "sentinel");
    std::fs::remove_file(malicious).unwrap();

    clean_failure_rollbacks(&home, &repo, &cat);
}

fn clean_failure_rollbacks(home: &Path, repo: &Path, cat: &catalog::Catalog) {
    // A record write failure leaves the checkout and prunes its redundant file backup.
    let fail_wt = home.join("dev/fail");
    git(&repo, &["worktree", "add", "-qb", "fail", fail_wt.to_str().unwrap()]);
    std::fs::write(fail_wt.join(".env"), "synthetic failure\n").unwrap();
    let index = backup::dir().join("recoveries");
    let saved = backup::dir().join("saved-recoveries");
    std::fs::rename(&index, &saved).unwrap();
    std::fs::write(&index, "block directory creation").unwrap();
    let item: Item = serde_json::from_value(serde_json::json!({"id": "fail", "path": fail_wt, "name": "fail", "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "files": 1, "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo})).unwrap();
    let result = clean::clean(&[item], cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() });
    assert_eq!(result.results[0].status, "failed", "{:?}", result.results[0]);
    assert!(result.results[0].reason.as_deref().unwrap_or("").contains("could not record recovery"), "{:?}", result.results[0]);
    assert!(fail_wt.join(".env").exists());
    assert!(!backup::list().iter().any(|b| b.source == fail_wt.to_string_lossy() && b.kind == "files"));
    std::fs::remove_file(&index).unwrap();
    std::fs::rename(&saved, &index).unwrap();
    // A later Git removal failure leaves no recovery or redundant file backup.
    let locked = home.join("dev/locked");
    git(&repo, &["worktree", "add", "-qb", "locked", locked.to_str().unwrap()]);
    std::fs::write(locked.join(".env"), "synthetic locked\n").unwrap();
    git(&repo, &["worktree", "lock", locked.to_str().unwrap()]);
    let item: Item = serde_json::from_value(serde_json::json!({"id": "locked", "path": locked, "name": "locked", "rule": "git.worktrees", "bucket": "worktrees", "group": "G", "bytes": 1, "total_bytes": 1, "files": 1, "tier": "cold", "cost": "rebuild", "reasons": [], "action": {"kind": "worktree-remove"}, "repo": repo})).unwrap();
    let result = clean::clean(&[item], cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() });
    assert_eq!(result.results[0].status, "failed", "{:?}", result.results[0]);
    assert!(result.results[0].reason.as_deref().unwrap_or("").contains("lock"), "{:?}", result.results[0]);
    assert!(locked.join(".env").exists());
    assert!(!backup::recoveries().unwrap().iter().any(|r| r.source == locked.to_string_lossy()));
    assert!(!backup::list().iter().any(|b| b.source == locked.to_string_lossy() && b.kind == "files"));
    assert!(!result.results[0].notes.iter().any(|n| n.contains("erased")));
}

fn manifest_storage(base: &Path, home: &Path, r: &backup::Recovery, manifest: &Path) {
    let original = std::fs::read(&manifest).unwrap();
    let mut future: serde_json::Value = serde_json::from_slice(&original).unwrap();
    future["version"] = 2.into();
    std::fs::write(&manifest, serde_json::to_vec(&future).unwrap()).unwrap();
    assert!(backup::recovery(&r.id).unwrap_err().to_string().contains("unsupported recovery version"));
    let sibling = backup::record_recovery(backup::Recovery { id: String::new(), parts: vec![], ..r.clone() }).unwrap();
    let malformed_id = "abcdef123456";
    std::fs::write(manifest.parent().unwrap().join(format!("{malformed_id}.json")), b"{").unwrap();
    assert!(backup::recovery(malformed_id).is_err());
    let listed = backup::recoveries().unwrap();
    assert!(listed.iter().any(|record| record.id == sibling.id));
    assert!(!listed.iter().any(|record| record.id == r.id));
    let cli = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["backups", "ls", "--json"])
        .env("HOME", &home).env("POO_HOME", base.join("poo"))
        .env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").output().unwrap();
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    let listing: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert!(listing["recoveries"].as_array().unwrap().iter().any(|record| record["id"] == sibling.id));
    assert!(String::from_utf8_lossy(&cli.stderr).contains(malformed_id));
    assert!(backup::record_recovery(sibling.clone()).is_err());
    assert_eq!(backup::recovery(&sibling.id).unwrap().unwrap().id, sibling.id);
    std::fs::remove_file(manifest.parent().unwrap().join(format!("{malformed_id}.json"))).unwrap();
    backup::remove_recovery(&sibling.id).unwrap();
    std::fs::write(&manifest, original).unwrap();
    assert!(backup::recovery("../../escape").unwrap().is_none());
}

fn stash_conflict(home: &Path, repo: &Path, wt: &Path) -> (backup::Backup, backup::Recovery, String) {
    // A stash made against another commit conflicts but remains available.
    std::fs::write(repo.join("tracked"), "stash change\n").unwrap();
    git(&repo, &["stash", "push", "-qm", "same synthetic message"]);
    let oid = git(&repo, &["rev-parse", "refs/stash"]);
    std::fs::write(repo.join("tracked"), "commit change\n").unwrap();
    git(&repo, &["add", "tracked"]);
    git(&repo, &["commit", "-qm", "conflicting change"]);
    let changed_head = git(&repo, &["rev-parse", "HEAD"]);
    let b = backup::record(backup::Backup { id: String::new(), at: 1, kind: "stash".into(), label: "conflict".into(), source: wt.to_string_lossy().into(), item: None, path: None, repo: Some(repo.to_string_lossy().into()), r#ref: Some("same synthetic message".into()), files: 1, bytes: 0, exists: true }).unwrap();
    let conflict = backup::record_recovery(backup::Recovery { version: 1, id: String::new(), at: 1, label: "conflict".into(), source: wt.to_string_lossy().into(), repo: repo.to_string_lossy().into(), head: changed_head, branch: None, parts: vec![backup::RecoveryPart::from_backup(&b, Some(oid.clone()))], omitted: vec![] }).unwrap();
    // A newer stash with the same subject must not replace the recorded object.
    std::fs::write(repo.join("package.json"), "{\"newer\":true}\n").unwrap();
    git(&repo, &["stash", "push", "-qm", "same synthetic message"]);
    assert_ne!(git(&repo, &["rev-parse", "refs/stash"]), oid);
    let conflict_to = home.join("dev/conflict");
    let error = execute(&conflict.id, &conflict_to, false).unwrap_err().to_string();
    assert!(error.contains("stash and backups are unchanged"), "{}", error);
    assert!(conflict_to.exists());
    assert!(git(&repo, &["stash", "list", "--format=%H"]).lines().any(|s| s == oid));
    (b, conflict, oid)
}
