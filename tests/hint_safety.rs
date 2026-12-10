//! What a hint may never get deleted (#34): tracked files, nested checkouts, children that
//! are items of their own, and data. Each case was reproduced against 0ffdfb7 before the fix.
//! Throwaway HOME, TMPDIR and POO_HOME; only the sandbox is cleaned. One test: env vars are
//! process-wide.
#![cfg(unix)]

use poo::catalog;
use poo::config::Config;
use poo::model::*;
use poo::providers::git::git;
use poo::scan::{self, ScanOptions};
use std::path::Path;
use std::time::{Duration, SystemTime};

fn age(p: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86400);
    let md = std::fs::symlink_metadata(p).unwrap();
    if md.is_dir() {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            age(&e.path(), days);
        }
    }
    if !md.file_type().is_symlink() {
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    }
}

fn write(p: &Path, bytes: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![7u8; bytes]).unwrap();
}

fn json(p: &Path, v: serde_json::Value) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, v.to_string()).unwrap();
}

fn derived_data(dir: &Path, workspace: &Path) {
    for d in ["Build/Products/Debug", "Logs/Build", "Index.noindex", "ModuleCache.noindex"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    write(&dir.join("Build/Products/Debug/App"), 400_000);
    std::fs::write(
        dir.join("info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>WorkspacePath</key><string>{}</string></dict></plist>"#,
            workspace.display()
        ),
    )
    .unwrap();
}

const CONFIG: &str = "[scan]\nmin_item_bytes = 1\nlanded_idle_hours = 1\n";

#[test]
fn hints_never_get_tracked_files_nested_checkouts_or_children_deleted() {
    let base = std::env::temp_dir().join(format!("poo-hint-safety-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let dev = home.join("dev");
    let repo = dev.join("app");
    let poo_home = base.join("poo");
    for d in [&repo, &base.join("tmp"), &poo_home.join("config")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let run = |args: &[&str]| assert!(git(&repo, args, 20).is_some(), "git {:?}", args);
    run(&["init", "--quiet", "-b", "main"]);
    write(&repo.join("src/main.rs"), 10);
    // 2: tracked source a registry entry points at.
    write(&repo.join("lib/core.rs"), 300_000);
    // 3: a tracked folder with a committed .poo.json.
    write(&repo.join("gen/data.txt"), 300_000);
    json(&repo.join("gen/.poo.json"), serde_json::json!({"kind": "generated"}));
    // 7: a tracked folder whose name git would read as pathspec magic.
    write(&repo.join(":x/f.txt"), 10);
    // A tracked folder a hint names in another case (the disk ignores case, git does not).
    write(&repo.join("build/icon.txt"), 300_000);
    run(&["add", "--", "src", "lib", "gen", "build", ":(literal):x"]);
    run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "init"]);
    // 4: declared output holding a nested repo with work in it.
    let out = repo.join("out");
    write(&out.join("bin"), 300_000);
    let nested = out.join("vendor/lib");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(git(&nested, &["init", "--quiet", "-b", "main"], 20).is_some());
    write(&nested.join("work.rs"), 100);
    std::fs::write(repo.join(".git/info/exclude"), "out/\n").unwrap();
    json(&repo.join(".git/poo.json"), serde_json::json!({"by": "claude", "outputs": ["out", "Build", ".GIT"]}));
    json(&poo_home.join("config/hints/agent.json"), serde_json::json!([{"path": repo.join("lib"), "expires": "2020-01-01"}, {"path": repo.join(".git"), "expires": "2020-01-01"}]));
    // A toolchain version with a cache listed inside it: removing the version takes all of it.
    let ruby = home.join(".rbenv/versions/3.2.0");
    write(&ruby.join("bin/ruby"), 300_000);
    write(&ruby.join("lib/ruby/gems/3.2.0/cache/rake.gem"), 300_000);
    // 8: a landed worktree whose agent asks to keep it after the scan.
    run(&["worktree", "add", "--quiet", "-b", "wt-keep", "../wt-keep"]);
    let wt = dev.join("wt-keep");

    // 1 and 5: a tool cache with hinted output inside, and a DerivedData folder still in use.
    let cache = home.join(".cache/check");
    write(&cache.join("history.jsonl"), 2000);
    let lab = cache.join("lab");
    write(&lab.join("out-data/blob"), 300_000);
    json(&lab.join("out-data/.poo.json"), serde_json::json!({"cost": "data"}));
    write(&lab.join("out-keep/blob"), 300_000);
    json(&lab.join("out-keep/.poo.json"), serde_json::json!({"cost": "data", "keep": true}));
    let live = home.join("work/live/App.xcodeproj");
    std::fs::create_dir_all(&live).unwrap();
    let dd = cache.join("derived-data/aaaa1111-ios");
    derived_data(&dd, &live);
    age(&home, 30);
    age(&dd, 1);

    std::fs::write(poo_home.join("config/config.toml"), format!("{}[hints]\nenabled = true\n", CONFIG)).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::env::set_var("POO_HOME", &poo_home);
    let cfg = Config::load().unwrap();
    let cat = catalog::load(&cfg);
    assert!(cat.errors.is_empty(), "{:?}", cat.errors);
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let dump = report.items.iter().map(|i| format!("{} {} {:?} {:?}", i.rule, i.path, i.tier, i.reasons)).collect::<Vec<_>>().join("\n");
    eprintln!("{}", dump);
    let at = |p: &Path| report.items.iter().find(|i| Path::new(&i.path) == p).cloned();
    let o = poo::clean::CleanOptions::default();
    let clean = |i: &Item| {
        let r = poo::clean::clean(std::slice::from_ref(i), &cat, &o);
        eprintln!("clean {} -> {:?}", i.path, r.results.iter().map(|x| (&x.status, &x.reason)).collect::<Vec<_>>());
    };
    let mut failed: Vec<String> = vec![];

    // 5: keep never makes data less protected.
    if let Some(k) = at(&lab.join("out-keep")) {
        if k.tier != Tier::Protected {
            failed.push(format!("5: keep + cost data is {:?}", k.tier));
        }
    }
    // 6: a folder whose hint says data is not explained build output.
    if poo::ignored::Explainer::new(&cat).explains(&lab.join("out-data")) {
        failed.push("6: Explainer explains a cost:data folder".into());
    }
    // 7: a tracked folder named :x is tracked.
    if !poo::hints::tracked(&repo, &repo.join(":x")) {
        failed.push("7: tracked(:x) is false".into());
    }
    // 4: a declared output holding a checkout is refused.
    let o4 = poo::hints::Output { path: out.clone(), ..Default::default() };
    if poo::hints::verify_output(&repo, &o4).is_ok() {
        failed.push("4: verify_output accepts output with a nested repo".into());
    }
    if let Some(i) = at(&out) {
        clean(&i);
    }
    if !nested.join("work.rs").exists() {
        failed.push("4: the nested repo inside declared output was deleted".into());
    }
    // 2: a registry entry pointing at tracked source.
    if let Some(i) = at(&repo.join("lib")) {
        clean(&i);
    }
    if !repo.join("lib/core.rs").exists() {
        failed.push("2: tracked lib/core.rs was deleted through a registry entry".into());
    }
    // 3: a tracked folder with a .poo.json.
    if let Some(i) = at(&repo.join("gen")) {
        clean(&i);
    }
    if !repo.join("gen/data.txt").exists() {
        failed.push("3: tracked gen/data.txt was deleted through hint.folder".into());
    }
    // 1: cleaning the cache folder leaves the items inside it that are listed on their own.
    if let Some(p) = at(&cache) {
        eprintln!("parent {:?} {:?}", p.tier, p.reasons);
        clean(&p);
    }
    if !lab.join("out-data/blob").exists() {
        failed.push("1: cleaning the parent deleted a cost:data child".into());
    }
    if !dd.join("Build/Products/Debug/App").exists() {
        failed.push("1: cleaning the parent deleted a DerivedData folder listed on its own".into());
    }

    // A hint never reaches a repo's git dir, by its own path or in another case.
    for p in [repo.join("Build"), repo.join(".GIT"), repo.join(".git")] {
        if let Some(i) = at(&p) {
            clean(&i);
        }
    }
    if !repo.join(".git/HEAD").is_file() {
        failed.push("hints: a repo's .git was deleted".into());
    }
    if !repo.join("build/icon.txt").is_file() {
        failed.push("hints: tracked build/icon.txt was deleted through \"Build\"".into());
    }
    // 8: the clean reads the checkout hint again.
    match at(&wt) {
        Some(w) => {
            json(&repo.join(".git/worktrees/wt-keep/poo.json"), serde_json::json!({"by": "claude", "status": "keep"}));
            match poo::clean::admit(&w, &cat, &o, &poo::procs::list()) {
                Ok(_) => failed.push(format!("8: a keep hint written after the scan is ignored ({:?})", w.tier)),
                Err(e) if !e.contains("asks to keep") => failed.push(format!("8: refused, but not for the hint: {}", e)),
                Err(_) => {}
            }
        }
        None => failed.push("8: no item for the worktree".into()),
    }

    // Off (the default): poo reads no hint, and what a hint declared is not cleaned.
    std::fs::write(poo_home.join("config/config.toml"), CONFIG).unwrap();
    let off_cfg = Config::load().unwrap();
    assert!(!off_cfg.hints.enabled, "hints are off by default");
    if !poo::safety::loosens(&off_cfg, &cfg).iter().any(|l| l.contains("hints.enabled")) {
        failed.push("turning hints on does not need approval".into());
    }
    let off_cat = catalog::load(&off_cfg);
    let off = scan::scan(&off_cfg, &off_cat, &opts);
    if let Some(i) = off.items.iter().find(|i| i.rule.starts_with("hint.") || i.meta.contains_key("hint")) {
        failed.push(format!("off: {} still comes from a hint ({})", i.path, i.rule));
    }
    if let Some(i) = at(&lab.join("out-gone")).or_else(|| at(&repo.join("lib"))) {
        if poo::clean::admit(&i, &off_cat, &poo::clean::CleanOptions { mode: RiskLevel::Danger, ..Default::default() }, &[]).is_ok() {
            failed.push(format!("off: {} from an older report is admitted", i.path));
        }
    }
    if poo::hints::registry().len() + poo::hints::folder_hint(&lab.join("out-data")).iter().count() > 0 {
        failed.push("off: hints are still read".into());
    }

    // A toolchain version goes whole, cache included.
    if let Some(i) = at(&ruby) {
        let force = poo::clean::CleanOptions { mode: RiskLevel::Force, ..Default::default() };
        let r = poo::clean::clean(std::slice::from_ref(&i), &cat, &force);
        eprintln!("clean {} -> {:?}", i.path, r.results.iter().map(|x| (&x.status, &x.reason)).collect::<Vec<_>>());
        if ruby.exists() {
            failed.push(format!("inner: removing a Ruby version left {:?}", std::fs::read_dir(&ruby).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())));
        }
    } else {
        eprintln!("no ruby.versions item (ruby not installed?)");
    }

    // Smaller ones.
    if std::panic::catch_unwind(|| poo::hints::parse_time(&serde_json::json!("2026-12-09T00:00+1é234"))).is_err() {
        failed.push("parse_time panics on a multibyte offset".into());
    }
    let (a, b) = (base.join("reg/a/b_c"), base.join("reg/a_b/c"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let (fa, _) = poo::hints::write_artifact(&a, &mut Default::default(), true).unwrap();
    let (fb, _) = poo::hints::write_artifact(&b, &mut Default::default(), true).unwrap();
    if fa == fb {
        failed.push("registry slugs collide".into());
    }
    let bad = base.join("reg/bad");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join(".poo.json"), "{\"owner\": \"/x\",}").unwrap();
    if poo::hints::write_artifact(&bad, &mut Default::default(), false).is_ok() {
        failed.push("poo hint overwrote a hint it could not parse".into());
    }

    let _ = std::fs::remove_dir_all(&base);
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}
