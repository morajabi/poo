//! Private caches live under arbitrary roots. Only a verified compiler cache
//! with no tracked files is a candidate for unattended cleanup.
#![cfg(unix)]
use poo::{
    catalog,
    clean::{self, CleanOptions},
    config::Config,
    model::*,
    ops, plan,
    scan::{self, ScanOptions},
};
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};

fn build(dir: &Path) {
    for n in 0..256 {
        fs::create_dir_all(dir.join(format!("{n:02x}"))).unwrap();
    }
    fs::write(dir.join("README"), "This directory holds cached build artifacts from the Go build system.\n").unwrap();
    fs::write(dir.join("trim.txt"), "1735689600").unwrap();
    fs::write(dir.join("ab").join(format!("ab{}-d", "0".repeat(62))), vec![1; 2_000_000]).unwrap();
}

fn modules(dir: &Path) {
    fs::create_dir_all(dir.join("example.com/org/mod@v1.2.3")).unwrap();
    fs::write(dir.join("example.com/org/mod@v1.2.3/source.go"), "keep local edits").unwrap();
    let dl = dir.join("cache/download/example.com/org/mod/@v");
    fs::create_dir_all(&dl).unwrap();
    for suffix in ["zip", "mod", "ziphash"] {
        fs::write(dl.join(format!("v1.2.3.{suffix}")), "download").unwrap();
    }
}

fn age(dir: &Path) {
    if dir.is_dir() {
        for child in fs::read_dir(dir).unwrap() {
            age(&child.unwrap().path());
        }
    }
    let old = SystemTime::now() - Duration::from_secs(40 * 86400);
    fs::File::open(dir).unwrap().set_modified(old).unwrap();
}

#[test]
fn private_caches_are_verified_at_scan_and_clean() {
    let base = std::env::temp_dir().join(format!("poo-private-go-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let home = base.canonicalize().unwrap();
    let root = home.join("dev");
    let repo = root.join("repo");
    let plain = root.join("plain/private");
    let ignored = repo.join(".cache/build");
    let tiny = repo.join(".cache/tiny");
    let tracked = repo.join("fixture");
    let nested = repo.join("nested/cache");
    let lost = repo.join("lost/cache");
    let orphan = root.join("orphan");
    let module = root.join("plain/modules");
    let ignored_mod = repo.join(".cache/modules");
    let mixed = root.join("mixed");
    let linked = root.join("linked");
    let corpus = root.join("fuzzing");
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", home.join(".poo"));
    std::env::remove_var("POO_CONFIG_DIR");
    std::env::remove_var("POO_STATE_DIR");
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &root);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_NO_GH", "1");
    for p in [&plain, &ignored, &tiny, &tracked, &nested, &lost, &orphan.join("private"), &mixed, &linked, &corpus] {
        build(p);
    }
    fs::write(tiny.join("ab").join(format!("ab{}-d", "0".repeat(62))), "tiny").unwrap();
    modules(&module);
    modules(&ignored_mod);
    fs::create_dir_all(repo.join(".cache/lint")).unwrap();
    fs::write(repo.join(".cache/lint/lint.bin"), vec![1; 2_000_000]).unwrap();
    fs::write(repo.join("package.json"), "{}").unwrap();
    fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/missing\n").unwrap();
    fs::create_dir_all(orphan.join("target/debug")).unwrap();
    fs::write(orphan.join("target/debug/app"), "might be a fixture").unwrap();
    fs::write(orphan.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
    fs::write(mixed.join("aa/note.txt"), "keep this").unwrap();
    fs::create_dir(corpus.join("fuzz")).unwrap();
    fs::write(corpus.join("fuzz/case"), "keep").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(&repo).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    fs::write(repo.join(".gitignore"), ".cache/\n").unwrap();
    // Both a nested checkout and a broken registration can hide an outer index.
    git(&["add", "fixture/README", "nested/cache/README", "lost/cache/README"]);
    git(&["init", "-q", "nested"]);
    fs::write(repo.join("lost/.git"), "gitdir: /nowhere/.git/worktrees/lost\n").unwrap();
    age(&root);
    fs::remove_dir(linked.join("de")).unwrap();
    symlink(plain.join("de"), linked.join("de")).unwrap();
    let mut cfg = Config::default();
    cfg.scan.min_item_bytes = 1;
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![root.clone()]), roots_only: true, no_providers: true, full: true, ..Default::default() };
    let mut report = scan::scan(&cfg, &cat, &opts);
    let at = |p: &Path| report.items.iter().find(|i| Path::new(&i.path) == p).cloned();
    let output = at(&plain).unwrap();
    let repo_cache = at(&ignored).unwrap();
    assert_eq!(output.rule, "go.private-build-cache");
    assert_eq!(repo_cache.rule, output.rule);
    for p in [&tracked, &nested, &lost] {
        assert_eq!(at(p).unwrap().tier, Tier::Protected, "{}", p.display());
    }
    let in_orphan = at(&orphan.join("private")).unwrap();
    assert_eq!(at(&orphan).unwrap().tier, Tier::Review);
    assert!(at(&mixed).is_none() && at(&linked).is_none() && at(&corpus).is_none());
    let source = at(&module).unwrap();
    assert_eq!(source.rule, "go.private-mod-cache");
    assert!(source.report_only && source.action.kind == ActionKind::None);
    assert!(cat.bucket(&source.bucket).unwrap().report_only);
    assert!(at(&ignored_mod).unwrap().report_only);
    assert!(ops::resolve_ids(&report, &[source.id]).is_err());
    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    assert!(stale.items.iter().any(|i| i.id == output.id), "{:?}", output.reasons);
    assert!(stale.items.iter().any(|i| i.id == repo_cache.id), "{:?}", repo_cache.reasons);
    assert!(stale.items.iter().any(|i| i.id == in_orphan.id), "{:?}", in_orphan.reasons);
    let gitfile = orphan.join(".git");
    let original_gitfile = fs::read(&gitfile).unwrap();
    let danger = CleanOptions::from_config(&cfg, RiskLevel::Danger, false, "cli");
    let mut legacy = at(&orphan).unwrap();
    legacy.meta.remove("orphan_root");
    legacy.meta.remove("orphan_git_dir");
    assert!(clean::admit(&legacy, &cat, &danger, &[]).is_err());
    fs::write(&gitfile, "gitdir: /nowhere/.git/worktrees/replacement\n").unwrap();
    assert!(clean::admit(&in_orphan, &cat, &danger, &[]).is_err());
    fs::write(&gitfile, format!("gitdir: {}\n", repo.join(".git").display())).unwrap();
    assert!(clean::admit(&in_orphan, &cat, &CleanOptions::default(), &[]).is_err());
    assert!(clean::admit(&in_orphan, &cat, &danger, &[]).is_err());
    assert!(clean::admit(&at(&orphan).unwrap(), &cat, &danger, &[]).is_err());
    fs::write(&gitfile, original_gitfile).unwrap();
    let force = CleanOptions::from_config(&cfg, RiskLevel::Force, false, "cli");
    // A broad cache rule keeps unknown Go data even if a more specific rule is
    // disabled, a cache is too deep or new, or it has a fuzz corpus.
    let cache = repo.join(".cache");
    let js = at(&cache).unwrap();
    let mut disabled = cfg.clone();
    disabled.disabled_rules.extend(["git.worktrees".into(), "go.private-mod-cache".into()]);
    let disabled_report = scan::scan(&disabled, &catalog::load(&disabled), &opts);
    let tier = |r: &Report, p: &Path| r.items.iter().find(|i| Path::new(&i.path) == p).unwrap().tier;
    assert_eq!(tier(&disabled_report, &cache), Tier::Protected);
    assert_eq!(tier(&disabled_report, &orphan.join("target")), Tier::Review);
    for (original, added) in [(&module, cache.join("lint/modules")), (&corpus, cache.join("compiler"))] {
        fs::rename(original, &added).unwrap();
        assert!(clean::admit(&js, &cat, &force, &[]).is_err());
        assert_eq!(tier(&scan::scan(&cfg, &cat, &opts), &cache), Tier::Protected);
        fs::rename(&added, original).unwrap();
    }
    // The broader JS cache must leave Go's module sources alone even if the
    // module item is too small to appear in the report.
    // On ext4 the 256 empty cache shards alone occupy just over a megabyte.
    cfg.scan.min_item_bytes = 1_750_000;
    let large = scan::scan(&cfg, &cat, &opts);
    assert!(!large.items.iter().any(|i| Path::new(&i.path) == ignored_mod));
    assert!(!large.items.iter().any(|i| Path::new(&i.path) == tiny));
    let parent = large.items.iter().find(|i| Path::new(&i.path) == repo.join(".cache")).unwrap();
    let selected = ops::resolve_ids(&large, std::slice::from_ref(&parent.id)).unwrap();
    let cleaned = clean::clean(&selected, &cat, &CleanOptions::default());
    assert_eq!(cleaned.cleaned, 1, "{:?}", cleaned.results);
    assert!(!repo.join(".cache/lint").exists());
    assert!(ignored_mod.join("example.com/org/mod@v1.2.3/source.go").is_file() && ignored.join("README").is_file());
    assert!(tiny.join("README").is_file());
    // A personal file, a changed marker or a newly tracked file after the scan blocks deletion.
    fs::write(plain.join("ee/notes.txt"), "precious").unwrap();
    assert!(clean::admit(&output, &cat, &force, &[]).is_err());
    assert!(clean::admit(&output, &cat, &danger, &[]).is_err());
    fs::remove_file(plain.join("ee/notes.txt")).unwrap();
    let marker = plain.join("README");
    let original = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    symlink(tracked.join("README"), &marker).unwrap();
    assert!(clean::admit(&output, &cat, &force, &[]).is_err());
    fs::remove_file(&marker).unwrap();
    fs::write(marker, original).unwrap();
    age(&plain);
    git(&["add", "-f", ".cache/build/README"]);
    assert!(clean::admit(&repo_cache, &cat, &force, &[]).is_err());
    assert!(clean::admit(&repo_cache, &cat, &danger, &[]).is_err());
    let selected = ops::resolve_ids(&report, &[output.id]).unwrap();
    let cleaned = clean::clean(&selected, &cat, &CleanOptions::default());
    assert_eq!(cleaned.cleaned, 1, "{:?}", cleaned.results);
    assert!(!plain.exists() && ignored.exists() && mixed.exists() && corpus.exists());
    assert!(module.join("example.com/org/mod@v1.2.3/source.go").is_file());
    let before = report.total_bytes;
    let report_only = report.report_only_bytes;
    assert!(report_only >= source.bytes && report_only > 0);
    ops::forget_cleaned(&ops::Ctx::load().unwrap(), &mut report, &cleaned);
    assert_eq!(report.total_bytes, before - output.bytes);
    assert_eq!(report.report_only_bytes, report_only);

    // Broad `each` rules also keep mixed or unrecognized caches, even below
    // their discovery depth. A recognized module cache remains a separate item.
    let xdg = home.join(".cache/task");
    let deep = home.join(".cache/deep");
    let fuzz = home.join(".cache/compiler");
    let trimmed = home.join(".cache/trimmed");
    let extracted = home.join(".cache/extracted");
    modules(&xdg.join("modules"));
    fs::write(xdg.join("lint"), "lint").unwrap();
    modules(&deep.join("a/b/c/d/modules"));
    fs::rename(&corpus, &fuzz).unwrap();
    fs::create_dir_all(trimmed.join("fuzz")).unwrap();
    fs::write(trimmed.join("trim.txt"), "1735689600").unwrap();
    fs::write(trimmed.join("fuzz/case"), "keep").unwrap();
    fs::create_dir_all(extracted.join("example.com/mod@v1.0.0")).unwrap();
    fs::write(extracted.join("example.com/mod@v1.0.0/go.mod"), "module example.com/mod").unwrap();
    age(&home.join(".cache"));
    // A shell's private cache must never redirect the default rule's owner command.
    let default_cache = home.join("go/pkg/mod");
    modules(&default_cache);
    age(&default_cache);
    let tool = home.join("bin/go");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, r#"#!/bin/sh
[ "$*" = 'clean -modcache' ] || exit 1
[ "$GOFLAGS" = ' ' ] && [ "$GOENV" = off ] && [ "$GOTOOLCHAIN" = local ] || exit 2
echo "$GOMODCACHE" > "$HOME/selected"
"#).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.join("bin").display()));
    std::env::set_var("GOMODCACHE", &module);
    // Both shell flags and saved defaults can add unrelated clean targets.
    fs::write(home.join("go.env"), "GOFLAGS=-fuzzcache\n").unwrap();
    std::env::set_var("GOENV", home.join("go.env"));
    std::env::set_var("GOFLAGS", "-cache -testcache");
    std::env::set_var("GOTOOLCHAIN", "auto");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    cfg.scan.min_item_bytes = 1;
    let report = scan::scan(&cfg, &cat, &ScanOptions { roots_only: false, ..opts });
    for path in [&deep, &fuzz, &trimmed, &extracted] {
        assert_eq!(tier(&report, path), Tier::Protected);
    }
    let tool_cache = report.items.iter().find(|i| Path::new(&i.path) == xdg).unwrap();
    assert!(clean::admit(tool_cache, &cat, &force, &[]).is_ok());
    modules(&xdg.join("another"));
    assert!(clean::admit(tool_cache, &cat, &force, &[]).is_err());
    // Even an explicit override must not sweep up a private cache that
    // appeared after the user reviewed the parent.
    let refusal = clean::admit(tool_cache, &cat, &danger, &[]).unwrap_err();
    assert!(refusal.contains("private Go cache"), "{refusal}");
    let owner = report.items.iter().find(|i| i.rule == "go.mod-cache").unwrap();
    let selected = ops::resolve_ids(&report, std::slice::from_ref(&owner.id)).unwrap();
    let res = clean::clean(&selected, &cat, &force);
    let selected = fs::read_to_string(home.join("selected")).unwrap_or_else(|e| panic!("{}: {:?}", e, res.results));
    assert_eq!(selected.trim(), default_cache.to_str().unwrap());
    assert_eq!(std::env::var("GOFLAGS").unwrap(), "-cache -testcache");
    fs::remove_dir_all(&home).unwrap();
}
