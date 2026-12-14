//! A paused agent has no live process and a clean, landed checkout. All scans and
//! removals here are restricted to a throwaway repository. One test owns the env.
#![cfg(unix)]

use poo::clean::{self, CleanOptions};
use poo::model::*;
use poo::ops::{self, Ctx};
use poo::plan::Admission;
use poo::providers::git::git;
use poo::scan::{self, ScanOptions};
use serde_json::json;
use std::fs;
use std::path::Path;

fn at<'a>(r: &'a Report, p: &Path) -> &'a Item {
    ops::find_item(r, p.to_str().unwrap()).unwrap_or_else(|| panic!("missing {}", p.display()))
}

#[test]
fn paused_sessions_keep_their_checkout_until_released() {
    let base = std::env::temp_dir().join(format!("poo-sessions-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    let repo = dev.join("app");
    let poo = base.join("poo");
    for dir in [&repo, &base.join("tmp"), &poo.join("config")] {
        fs::create_dir_all(dir).unwrap();
    }
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::env::set_var("POO_HOME", &poo);
    std::env::set_var("POO_CONFIG_DIR", poo.join("config"));
    std::env::set_var("POO_STATE_DIR", poo.join("state"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &dev);

    let run = |args: &[&str]| assert!(git(&repo, args, 20).is_some(), "git {:?}", args);
    run(&["init", "-q", "-b", "main"]);
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::write(repo.join("Cargo.toml"), "[package]").unwrap();
    run(&["add", ".gitignore", "Cargo.toml"]);
    run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    for name in ["a", "b", "c"] {
        run(&["worktree", "add", "-q", "-b", name, &format!("../{}", name)]);
    }
    let (a, b, c) = (dev.join("a"), dev.join("b"), dev.join("c"));
    let file = poo.join("config/sessions.json");
    let config = poo.join("config/config.toml");
    let settings = "[scan]\nhot_minutes = 0\nlanded_idle_hours = 0\npr_lookup = false\n";
    fs::write(&config, settings).unwrap();
    let scan = |ctx: &Ctx| scan::scan(&ctx.cfg, &ctx.cat, &ScanOptions {
        roots: Some(vec![dev.clone()]), roots_only: true, no_providers: true, ..Default::default()
    });
    let planned = |ctx: &Ctx, r: &Report, p: &Path, mode| {
        let plan = ops::make_plan(ctx, r, "stale", None, &Default::default(), Admission::mode(mode)).unwrap();
        assert!(!plan.items.iter().flat_map(|i| &i.reasons).any(|s| s.contains("held by review")));
        plan.items.iter().any(|i| Path::new(&i.path) == p)
    };
    let ctx = Ctx::load().unwrap();
    let old = scan(&ctx);
    assert_eq!(at(&old, &a).tier, Tier::Cold, "{:?}", at(&old, &a).reasons);
    assert!(planned(&ctx, &old, &a, RiskLevel::Standard));

    // Naming a session list opts in independently of checkout hints.
    let cfg = ops::edit_config_list(&ctx.cfg, &ctx.cat, "hints.claims", &[file.to_string_lossy().into()], true).unwrap();
    cfg.save().unwrap();
    let original = ctx;
    let mut ctx = Ctx::load().unwrap();
    let expires = poo::util::now() + 3600;
    let claim = |path: &Path| json!({"path": path, "holder": "review"});
    let publish = |claims| {
        fs::write(&file, json!({"expires": expires, "coverage_roots": [dev], "claims": claims}).to_string()).unwrap()
    };
    publish(json!([claim(&a)]));
    // A confirmation or lock wait can outlive the list of configured managers.
    let dry = CleanOptions { dry_run: true, hot_minutes: 0, ..Default::default() };
    let changed = clean::clean(std::slice::from_ref(at(&old, &a)), &original.cat, &dry);
    assert!(changed.results[0].reason.as_deref().unwrap().contains("held by review"));
    let unrelated = clean::clean(std::slice::from_ref(at(&old, &b)), &original.cat, &dry);
    assert_eq!(unrelated.cleaned, 1);
    fs::write(&config, "[").unwrap();
    assert_eq!(clean::clean(std::slice::from_ref(at(&old, &b)), &original.cat, &dry).cleaned, 1);
    assert!(clean::admit(at(&old, &a), &ctx.cat, &dry, &[]).unwrap_err().contains("held by review"));

    // A new manager between items must protect the next checkout.
    let batch = [at(&old, &a).clone(), at(&old, &b).clone()];
    fs::write(&config, settings).unwrap();
    publish(json!([claim(&a), claim(&b)]));
    let progress = |p: &clean::CleanProgress| {
        if p.done == 1 && p.status == "working" {
            cfg.save().unwrap();
        }
    };
    let changed = clean::clean_with(&batch, &original.cat, &dry, Some(&progress));
    assert_eq!((changed.cleaned, changed.skipped), (1, 1), "manager added between items");
    publish(json!([claim(&a)]));
    let held = scan(&ctx);
    let first = at(&held, &a);
    assert_eq!(first.tier, Tier::Cold);
    assert!(first.reasons[0].contains("held by review"));
    assert_eq!(first.risks, at(&old, &a).risks);
    assert_eq!(at(&held, &b).tier, Tier::Cold);
    for mode in [RiskLevel::Standard, RiskLevel::Force, RiskLevel::Danger] {
        assert!(!planned(&ctx, &held, &a, mode));
        assert!(!planned(&ctx, &old, &a, mode));
        assert!(!Admission::mode(mode).admits(&ctx.cat, at(&old, &a)));
        assert!(planned(&ctx, &old, &b, mode));
    }

    publish(json!([claim(&a), claim(&b)]));
    for mode in [RiskLevel::Standard, RiskLevel::Force, RiskLevel::Danger] {
        for actor in ["cli", "schedule:x", "hook:claude", "mcp"] {
            let mut opts = CleanOptions::from_config(&ctx.cfg, mode, true, actor);
            opts.unattended = actor == "mcp";
            let err = clean::admit(at(&held, &b), &ctx.cat, &opts, &[]).unwrap_err();
            assert!(err.contains("held by review"), "{actor} {mode:?}: {err}");
        }
    }

    ctx.cfg.projects.entry(a.to_string_lossy().into()).or_default().policy = Some(ProjectPolicy::Protected);
    ctx.cfg.scan.hot_minutes = 60;
    let r = scan(&ctx);
    assert_eq!(at(&r, &a).tier, Tier::Protected);
    assert!(at(&r, &a).risks.iter().any(|r| r.tag == "protected-project" && r.level == RiskLevel::Danger));
    assert_eq!(at(&r, &b).tier, Tier::Hot);
    for p in [&a, &b] {
        assert!(at(&r, p).reasons[0].contains("held by review"));
    }
    ctx.cfg.projects.clear();
    ctx.cfg.scan.hot_minutes = 0;

    fs::write(&file, json!({"expires": 1, "coverage_roots": [c], "claims": []}).to_string()).unwrap();
    let stale = scan(&ctx);
    assert!(at(&stale, &c).reasons[0].contains("expired"));
    assert!(clean::admit(at(&stale, &c), &ctx.cat, &Default::default(), &[]).unwrap_err().contains("expired"));
    assert!(planned(&ctx, &old, &a, RiskLevel::Danger));
    assert!(!planned(&ctx, &old, &c, RiskLevel::Danger));

    let stale_plan = ops::make_plan(&ctx, &old, "stale", None, &Default::default(), Admission::default()).unwrap();
    assert!(stale_plan.session_warning.unwrap().contains("expired"));
    scan::save_report(&stale).unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "plan", "arguments": {"plan": "stale"}}});
    let input = poo.join("request");
    fs::write(&input, request.to_string()).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_poo")).arg("mcp")
        .env("POO_NO_UPDATE_CHECK", "1").stdin(fs::File::open(input).unwrap()).output().unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(reply["result"]["structuredContent"]["session_warning"].as_str().unwrap().contains("expired"));
    let only_a = poo::plan::Filter { project: Some(a.to_string_lossy().into()), ..Default::default() };
    assert!(ops::make_plan(&ctx, &old, "stale", None, &only_a, Admission::default()).unwrap().session_warning.is_none());
    ctx.cfg.roots = vec![dev.to_string_lossy().into()];
    let nightly = poo::schedule::presets().remove(0).2;
    let record = poo::schedule::run(&ctx, &nightly, true).unwrap();
    assert!(record.message.contains("expired"), "{}", record.message);

    let cache = c.join("target/debug/cache");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, "build").unwrap();
    ctx.cfg.scan.min_item_bytes = 1;
    ctx.cfg.hooks.remove_landed_worktrees = true;
    ctx.cfg.hooks.notify = false;
    ctx.cfg.save().unwrap();
    poo::hooks::agent_done("codex", Some(c.to_string_lossy().into()), true).unwrap();
    assert!(c.join(".git").exists());
    assert!(cache.is_file(), "expired list");
    assert!(fs::read_to_string(poo.join("state/hooks.log")).unwrap().contains("expired"));

    fs::remove_file(&file).unwrap();
    poo::hooks::agent_done("codex", Some(c.to_string_lossy().into()), true).unwrap();
    assert!(cache.is_file(), "missing list");
    fs::remove_dir_all(c.join("target")).unwrap();
    assert!(!planned(&ctx, &old, &b, RiskLevel::Danger));
    for doc in [
        r#"{"expires":4000000000,"coverage_roots":[],"claims":[{"path":"/x","holder":"test"}],"claims":[]}"#,
        r#"{"expires":4000000000,"coverage_roots":[],"claims":[{"path":"/x","path":"/y","holder":"test"}]}"#,
    ] {
        fs::write(&file, doc).unwrap();
        assert!(!planned(&ctx, &old, &b, RiskLevel::Danger));
    }
    for (case, doc) in [
        ("positional list", json!([expires, [dev], []])),
        ("positional claim", json!({"expires": expires, "coverage_roots": [], "claims": [[a, "review"]]})),
    ] {
        fs::write(&file, doc.to_string()).unwrap();
        assert!(!planned(&ctx, &old, &b, RiskLevel::Danger), "{case}");
    }
    for doc in [
        json!({"expires": expires, "coverage_roots": []}),
        json!({"version": 2, "expires": expires, "coverage_roots": [], "claims": [], "reservations": [b]}),
        json!({"expires": expires, "coverage_roots": [], "claims": [{"path": a, "holder": "test", "state": "active"}]}),
        json!({"expires": expires.to_string(), "coverage_roots": [], "claims": []}),
        json!({"expires": "2099-01-01", "coverage_roots": [], "claims": []}),
        json!({"expires": 1.5, "coverage_roots": [], "claims": []}),
        json!({"expires": expires, "coverage_roots": ["/w/../a"], "claims": []}),
        json!({"expires": expires, "coverage_roots": [], "claims": [claim(&a), claim(Path::new("a"))]}),
        json!({"expires": expires, "coverage_roots": [], "claims": [claim(Path::new("~/dev/a"))]}),
    ] {
        fs::write(&file, doc.to_string()).unwrap();
        assert!(!planned(&ctx, &old, &b, RiskLevel::Danger), "{doc}");
    }
    publish(json!([]));
    assert_eq!(at(&scan(&ctx), &a).tier, Tier::Cold);
    assert!(planned(&ctx, &held, &a, RiskLevel::Standard));
    let released = CleanOptions::from_config(&ctx.cfg, RiskLevel::Standard, true, "cli");
    clean::admit(first, &ctx.cat, &released, &[]).unwrap();

    // Even a valid list in the current directory must not release worktrees.
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(file.parent().unwrap()).unwrap();
    ctx.cat.claims = vec!["sessions.json".into()];
    assert!(!planned(&ctx, &old, &a, RiskLevel::Danger));
    std::env::set_current_dir(cwd).unwrap();

    fs::write(repo.join(".git/worktrees/a/poo.json"), r#"{"status":"keep"}"#).unwrap();
    ctx.cfg.hints.enabled = true;
    ctx.cat = poo::catalog::load(&ctx.cfg);
    let r = scan(&ctx);
    assert_eq!(at(&r, &a).tier, Tier::Review);
    assert!(at(&r, &a).reasons.iter().any(|s| s.contains("asks to keep this checkout")));
    assert!(!at(&r, &a).risks.iter().any(|r| r.tag == "kept-by-hint"));

    // An orphan uses Delete, and a parent artifact can hide a nested worktree.
    let orphan = dev.join("orphan");
    let target = dev.join("crate/target");
    fs::create_dir(&orphan).unwrap();
    fs::write(orphan.join(".git"), format!("gitdir: {}/gone\n", dev.display())).unwrap();
    fs::create_dir_all(target.join("debug")).unwrap();
    fs::write(dev.join("crate/Cargo.toml"), "[package]").unwrap();
    fs::write(target.join("debug/artifact"), "test").unwrap();
    ctx.cfg.scan.min_item_bytes = 1;
    publish(json!([claim(&orphan), claim(&target.join("checkout"))]));
    let r = scan(&ctx);
    let danger = CleanOptions { mode: RiskLevel::Danger, hot_minutes: 0, ..Default::default() };
    for p in [&orphan, &target] {
        let i = at(&r, p);
        assert_eq!(i.action.kind, ActionKind::Delete);
        assert!(i.reasons[0].contains("held by review"));
        assert!(!Admission::mode(RiskLevel::Danger).admits(&ctx.cat, i));
        assert!(clean::admit(i, &ctx.cat, &danger, &[]).unwrap_err().contains("held by review"));
    }
    let artifact = at(&r, &target);
    let mut command = artifact.clone();
    command.action = Action { kind: ActionKind::Command, command: Some(vec!["echo".into(), "{path}".into()]) };
    assert!(clean::admit(&command, &ctx.cat, &danger, &[]).unwrap_err().contains("held by review"));
    publish(json!([]));
    command.action.command = Some(vec!["/bin/sh".into(), "-c".into(), "echo kept by its session manager >&2; exit 1".into()]);
    let result = clean::clean(&[command], &ctx.cat, &danger);
    assert_eq!((result.failed, result.skipped), (1, 0), "{:?}", result.results);
    publish(json!([claim(&dev.join("crate"))]));
    assert!(!Admission::mode(RiskLevel::Danger).admits(&ctx.cat, artifact));
    fs::write(&file, json!({"expires": 1, "coverage_roots": [dev], "claims": []}).to_string()).unwrap();
    assert!(Admission::mode(RiskLevel::Danger).admits(&ctx.cat, artifact));
    fs::write(target.join("debug/.GIT"), "gitdir: ../missing").unwrap();
    assert!(!Admission::mode(RiskLevel::Danger).admits(&ctx.cat, artifact), "mixed case Git marker");
    fs::remove_file(target.join("debug/.GIT")).unwrap();
    run(&["worktree", "add", "-q", "--detach", "../crate/target/checkout"]);
    assert!(!Admission::mode(RiskLevel::Danger).admits(&ctx.cat, artifact));
    fs::remove_file(&file).unwrap();
    assert!(!Admission::mode(RiskLevel::Danger).admits(&ctx.cat, artifact));
    let result = clean::clean(std::slice::from_ref(artifact), &ctx.cat, &danger);
    assert_eq!(result.skipped, 1);
    assert!(target.join("checkout/.git").is_file());
    publish(json!([]));

    // Force a late refusal without racing git: staging the ignored directory
    // makes the list unreadable. Removal must stop and undo that move.
    let staged = b.join("target/sessions.json");
    fs::create_dir(b.join("target")).unwrap();
    fs::copy(&file, &staged).unwrap();
    ctx.cat.claims = vec![file.to_string_lossy().into(), staged.to_string_lossy().into()];
    run(&["worktree", "lock", "../b"]);
    let locked = scan(&ctx);
    assert!(at(&locked, &b).risks.iter().any(|r| r.tag == "locked"));
    let result = clean::clean(std::slice::from_ref(at(&locked, &b)), &ctx.cat, &danger);
    assert_eq!((result.skipped, result.failed), (1, 0), "{:?}", result.results);
    assert!(result.results[0].reason.as_deref().unwrap_or_default().contains("could not read session list"), "{:?}", result.results);
    assert!(b.join(".git").exists());
    assert_eq!(fs::read(&staged).unwrap(), fs::read(&file).unwrap());
    assert!(git(&repo, &["worktree", "list", "--porcelain"], 20).unwrap().contains("locked"));

    // Use the lock itself as an empty list. When git unlocks the checkout
    // the list disappears, so the last check must restore the lock and reason.
    run(&["worktree", "unlock", "../b"]);
    let reason = fs::read_to_string(&file).unwrap();
    run(&["worktree", "lock", "--reason", &reason, "../b"]);
    let lock = repo.join(".git/worktrees/b/locked");
    ctx.cat.claims = vec![file.to_string_lossy().into(), lock.to_string_lossy().into()];
    let result = clean::clean(std::slice::from_ref(at(&locked, &b)), &ctx.cat, &danger);
    assert_eq!((result.skipped, result.failed), (1, 0), "{:?}", result.results);
    assert_eq!(fs::read_to_string(lock).unwrap().trim(), reason);
    assert!(staged.is_file());

    // Publish while git status reads an edit, after the ignored file backup.
    // A resumed session must find the edit in place, not in a stash.
    fs::write(repo.join(".git/info/exclude"), "local.cfg\n").unwrap();
    fs::write(c.join("local.cfg"), "test").unwrap();
    fs::write(repo.join(".git/info/attributes"), ".gitignore filter=session\n").unwrap();
    fs::write(c.join(".gitignore"), "output/\n").unwrap();
    fs::File::open(c.join(".gitignore")).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    fs::write(poo.join("next.json"), json!({"expires": expires, "coverage_roots": [dev], "claims": [claim(&c)]}).to_string()).unwrap();
    run(&["config", "filter.session.clean", r#"if test -s "$POO_HOME/state/backups/index.jsonl"; then cp "$POO_HOME/next.json" "$POO_HOME/config/sessions.json"; fi; cat"#]);
    ctx.cat.claims = vec![file.to_string_lossy().into()];
    let result = clean::clean(std::slice::from_ref(at(&old, &c)), &ctx.cat, &danger);
    assert_eq!((result.skipped, result.failed), (1, 0), "{:?}", result.results);
    assert!(result.results[0].reason.as_deref().unwrap_or_default().contains("held by review"), "{:?}", result.results);
    assert_eq!(fs::read_to_string(c.join(".gitignore")).unwrap(), "output/\n");
    assert!(git(&repo, &["stash", "list"], 20).unwrap().is_empty());
    assert!(poo::backup::list().is_empty());

    // If a session starts during the stash itself, leave the shared stash
    // alone and report the exact recovery entry to the caller.
    publish(json!([]));
    fs::remove_file(repo.join(".git/info/attributes")).unwrap();
    run(&["config", "user.name", "test"]);
    run(&["config", "user.email", "test@example.com"]);
    let hook = repo.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, r#"#!/bin/sh
if test "$1" = committed && grep -q ' refs/stash$'; then
    cp "$POO_HOME/next.json" "$POO_HOME/config/sessions.json"
fi
"#).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let result = clean::clean(std::slice::from_ref(at(&old, &c)), &ctx.cat, &danger);
    assert_eq!((result.skipped, result.failed), (1, 0), "{:?}", result.results);
    let stash = poo::backup::list().into_iter().find(|b| b.kind == "stash").unwrap();
    assert!(result.results[0].notes.iter().any(|n| n.contains(&stash.id) && n.contains(stash.r#ref.as_deref().unwrap())));
    assert!(c.join(".git").exists());
    fs::remove_dir_all(&base).unwrap();
}
