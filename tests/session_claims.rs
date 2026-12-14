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
    r.items.iter().find(|i| Path::new(&i.path) == p).unwrap_or_else(|| panic!("missing {}", p.display()))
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
    run(&["add", ".gitignore"]);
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
        plan.items.iter().any(|i| Path::new(&i.path) == p)
    };
    let ctx = Ctx::load().unwrap();
    let old = scan(&ctx);
    assert_eq!(at(&old, &a).tier, Tier::Cold, "{:?}", at(&old, &a).reasons);
    assert!(planned(&ctx, &old, &a, RiskLevel::Standard));

    // Naming a session list opts in independently of checkout hints.
    let cfg = ops::edit_config_list(&ctx.cfg, &ctx.cat, "hints.claims", &[file.to_string_lossy().into()], true).unwrap();
    cfg.save().unwrap();
    let mut ctx = Ctx::load().unwrap();
    let expires = poo::util::now() + 3600;
    let claim = |path: &Path| json!({"path": path, "holder": "review"});
    let publish = |claims| {
        fs::write(&file, json!({"expires": expires, "coverage_roots": [dev], "claims": claims}).to_string()).unwrap()
    };
    publish(json!([claim(&a)]));
    let held = scan(&ctx);
    let first = at(&held, &a);
    assert_eq!(first.tier, Tier::Review);
    assert!(first.reasons.iter().any(|s| s.contains("held by review")));
    assert!(first.risks.iter().any(|r| r.tag == "session-claim"));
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
        assert!(at(&r, p).risks.iter().any(|r| r.tag == "session-claim"));
    }
    ctx.cfg.projects.clear();
    ctx.cfg.scan.hot_minutes = 0;

    fs::write(&file, json!({"expires": 1, "coverage_roots": [c], "claims": []}).to_string()).unwrap();
    let stale = scan(&ctx);
    assert!(at(&stale, &c).reasons.iter().any(|s| s.contains("expired")));
    assert!(planned(&ctx, &old, &a, RiskLevel::Danger));
    assert!(!planned(&ctx, &old, &c, RiskLevel::Danger));

    fs::remove_file(&file).unwrap();
    assert!(!planned(&ctx, &old, &b, RiskLevel::Danger));
    for doc in [
        json!({"expires": expires, "coverage_roots": []}),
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
    assert!(planned(&ctx, &old, &a, RiskLevel::Standard));
    fs::write(repo.join(".git/worktrees/a/poo.json"), r#"{"status":"keep"}"#).unwrap();
    ctx.cfg.hints.enabled = true;
    ctx.cat = poo::catalog::load(&ctx.cfg);
    let r = scan(&ctx);
    assert_eq!(at(&r, &a).tier, Tier::Review);
    assert!(at(&r, &a).reasons.iter().any(|s| s.contains("asks to keep this checkout")));
    assert!(!at(&r, &a).risks.iter().any(|r| r.tag == "kept-by-hint" || r.tag == "session-claim"));

    // Force a late refusal without racing git: staging the ignored directory
    // makes the list unreadable. Removal must stop and undo that move.
    let staged = b.join("target/sessions.json");
    fs::create_dir(b.join("target")).unwrap();
    fs::copy(&file, &staged).unwrap();
    ctx.cat.claims = vec![staged.to_string_lossy().into()];
    let opts = CleanOptions { mode: RiskLevel::Danger, hot_minutes: 0, ..Default::default() };
    let result = clean::clean(std::slice::from_ref(at(&old, &b)), &ctx.cat, &opts);
    assert!(result.results[0].reason.as_deref().unwrap_or_default().contains("could not read session list"), "{:?}", result.results);
    assert!(b.join(".git").exists());
    assert_eq!(fs::read(&staged).unwrap(), fs::read(&file).unwrap());
    fs::remove_dir_all(&base).unwrap();
}
