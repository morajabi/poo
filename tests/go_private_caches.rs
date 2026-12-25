//! Go build and module caches outside the default locations are recognised by their contents,
//! in a plain folder and in a checkout's git-ignored folder, and cleaned once unused. A module
//! cache is always listed and stays in use for 30 days after a write into it, except under a
//! checkout's shorter window. A landed worktree is kept when its module cache holds a checkout,
//! and otherwise removed whole, read-only modules and all.
//! Throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::*, plan, scan::{self, ScanOptions}};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Sets the mtime of a path and everything inside it to `days` ago.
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

fn build_cache(dir: &Path) {
    std::fs::create_dir_all(dir.join("00")).unwrap();
    std::fs::create_dir_all(dir.join("ff")).unwrap();
    std::fs::write(dir.join("README"), "This directory holds cached build artifacts from the Go build system.\n").unwrap();
    std::fs::write(dir.join("trim.txt"), "0").unwrap();
    std::fs::write(dir.join("00/object"), vec![1; 2_000_000]).unwrap();
}

fn module_cache(dir: &Path) {
    let module = dir.join("golang.org/x/text@v0.14.0");
    std::fs::create_dir_all(dir.join("cache/download")).unwrap();
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("text.go"), vec![1; 2_000_000]).unwrap();
    // Go leaves downloaded modules read-only.
    std::fs::set_permissions(module.join("text.go"), std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(&module, std::fs::Permissions::from_mode(0o555)).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {:?}", args);
}

#[test]
fn private_go_caches_are_listed_and_cleaned_once_unused() {
    let base = std::env::temp_dir().join(format!("poo-go-caches-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home/dev/plain")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let root = base.join("home/dev");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let init = Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap();
    assert!(init.success());
    std::fs::write(repo.join(".gitignore"), ".cache/\n").unwrap();
    let caches = [
        (root.join("plain/go-build"), "go.private-build-cache"),
        (root.join("plain/gopath/pkg/mod"), "go.private-mod-cache"),
        (repo.join(".cache/go-build"), "go.private-build-cache"),
        (repo.join(".cache/go-mod"), "go.private-mod-cache"),
    ];
    for (dir, rule) in &caches {
        if *rule == "go.private-build-cache" { build_cache(dir) } else { module_cache(dir) }
    }
    // Someone's own folders that only share names with a module cache: a file called github.com,
    // beside a cache/download that is a file or a folder.
    let decoys = [root.join("plain/links"), root.join("plain/pages")];
    std::fs::create_dir_all(decoys[0].join("cache")).unwrap();
    std::fs::write(decoys[0].join("cache/download"), "").unwrap();
    std::fs::create_dir_all(decoys[1].join("cache/download")).unwrap();
    for dir in &decoys {
        std::fs::write(dir.join("github.com"), "").unwrap();
        std::fs::write(dir.join("notes.md"), vec![1; 2_000_000]).unwrap();
    }
    // Folders whose cache/download, or cache itself, is a link to another folder.
    let elsewhere = base.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("download")).unwrap();
    let linked = [root.join("plain/linked-download"), root.join("plain/linked-cache")];
    std::fs::create_dir_all(linked[0].join("cache")).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("download"), linked[0].join("cache/download")).unwrap();
    std::fs::create_dir_all(&linked[1]).unwrap();
    std::os::unix::fs::symlink(&elsewhere, linked[1].join("cache")).unwrap();
    for dir in &linked {
        std::fs::create_dir_all(dir.join("github.com")).unwrap();
        std::fs::write(dir.join("github.com/notes.md"), vec![1; 2_000_000]).unwrap();
    }
    // A GOCACHE pointed at a folder that already held someone's results.
    let shared = root.join("plain/shared");
    build_cache(&shared);
    std::fs::write(shared.join("results.txt"), "my results").unwrap();
    // The same for a GOMODCACHE: a loose file, and a folder no module host is named like.
    let shared_mods = [root.join("plain/shared-file"), root.join("plain/shared-folder")];
    for dir in &shared_mods {
        module_cache(dir);
    }
    std::fs::write(shared_mods[0].join("results.txt"), "my results").unwrap();
    std::fs::create_dir_all(shared_mods[1].join("analysis")).unwrap();
    std::fs::write(shared_mods[1].join("analysis/results.txt"), "my results").unwrap();
    // A worktree whose branch has landed, where a task ran again two days ago.
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q"]);
    std::fs::write(app.join(".gitignore"), ".cache/\n").unwrap();
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "-qm", "base"]);
    let landed = root.join("landed");
    git(&app, &["worktree", "add", "-q", landed.to_str().unwrap(), "-b", "task"]);
    std::fs::write(landed.join("work.txt"), "work").unwrap();
    git(&landed, &["add", "-A"]);
    git(&landed, &["commit", "-qm", "work"]);
    git(&app, &["merge", "-q", "--no-ff", "-m", "merge", "task"]);
    // An uncommitted note keeps the worktree itself: a clean one is removed whole, cache and all.
    std::fs::write(landed.join("notes.txt"), "todo").unwrap();
    let landed_cache = landed.join(".cache/go-mod");
    module_cache(&landed_cache);
    // Landed worktrees with a module cache, git-ignored or not: one holds nothing but the
    // cache and goes, the others have a checkout with uncommitted work inside it and stay.
    let landed_with = |name: &str, cache: &str| {
        let wt = root.join(name);
        git(&app, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", name]);
        std::fs::write(wt.join(format!("{name}.txt")), "work").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "work"]);
        git(&app, &["merge", "-q", "--no-ff", "-m", "merge", name]);
        module_cache(&wt.join(cache));
        wt
    };
    let finished = landed_with("finished", ".cache/go-mod");
    // The same with a cache git does not ignore: git gives up on its read-only folders.
    let visible = landed_with("finished-visible", ".gomodcache");
    let worked_in = [landed_with("ignored-dep", ".cache/go-mod"), landed_with("untracked-dep", ".gomodcache")];
    let deps = [worked_in[0].join(".cache/go-mod/golang.org/x/dep"), worked_in[1].join(".gomodcache/golang.org/x/dep")];
    for dep in &deps {
        std::fs::create_dir_all(dep).unwrap();
        git(dep, &["init", "-q"]);
        std::fs::write(dep.join("dep.go"), "package dep").unwrap();
        git(dep, &["add", "-A"]);
        git(dep, &["commit", "-qm", "dep"]);
        std::fs::write(dep.join("dep.go"), "package dep // my change").unwrap();
    }
    // A checkout used five days ago, around a module cache last written forty days ago.
    let busy = root.join("busy");
    std::fs::create_dir_all(&busy).unwrap();
    git(&busy, &["init", "-q"]);
    std::fs::write(busy.join(".gitignore"), ".cache/\n").unwrap();
    git(&busy, &["add", "-A"]);
    git(&busy, &["commit", "-qm", "base"]);
    let busy_mod = busy.join(".cache/go-mod");
    module_cache(&busy_mod);
    // Used five days ago, past the default idle time.
    let recent_build = root.join("recent/go-build");
    let recent_mod = root.join("recent/gopath/pkg/mod");
    build_cache(&recent_build);
    module_cache(&recent_mod);
    age(&root, 40);
    age(&recent_build, 5);
    age(&recent_mod, 5);
    age(&busy.join(".git"), 5);
    age(&landed_cache, 2);
    std::env::set_var("HOME", base.join("home"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &base);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    let cfg = Config::default();
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![root.clone()]), full: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    for (dir, rule) in &caches {
        let item = report.items.iter().find(|i| Path::new(&i.path) == dir).unwrap_or_else(|| {
            panic!("no item for {}: {:?}", dir.display(), report.items.iter().map(|i| &i.path).collect::<Vec<_>>())
        });
        assert_eq!((item.rule.as_str(), item.tier), (*rule, Tier::Cold), "{:?}", item.reasons);
    }
    for dir in decoys.iter().chain(&linked).chain([&shared]).chain(&shared_mods) {
        assert!(report.items.iter().all(|i| !Path::new(&i.path).starts_with(dir)), "listed {}", dir.display());
    }

    // Written within 30 days: in use, except in the landed worktree, whose window is shorter.
    for (dir, tier) in [(&recent_mod, Tier::Warm), (&busy_mod, Tier::Warm), (&landed_cache, Tier::Idle)] {
        let item = report.items.iter().find(|i| Path::new(&i.path) == dir).unwrap_or_else(|| panic!("no item for {}", dir.display()));
        assert_eq!(item.tier, tier, "{}: {:?}", dir.display(), item.reasons);
    }

    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    let result = clean::clean(&stale.items, &cat, &CleanOptions::default());
    assert!(deps.iter().all(|dep| dep.join("dep.go").exists()), "stale deleted a checkout: {:?}", result.results);
    assert!(!finished.exists(), "a landed worktree without a checkout was kept: {:?}", result.results);
    assert!(!visible.exists(), "a landed worktree was left half removed: {:?}", result.results);
    let listed = Command::new("git").args(["worktree", "list", "--porcelain"]).current_dir(&app).output().unwrap();
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("/finished"), "git still lists a removed worktree");
    let staged = std::fs::read_dir(poo::delete::graveyard()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".staging")).count();
    assert_eq!(staged, 0, "a staging folder was left behind");
    let refused = |r: &clean::ItemResult| r.status == "skipped" && worked_in.iter().any(|wt| Path::new(&r.path).starts_with(wt));
    assert!(result.results.iter().all(|r| r.status == "cleaned" || refused(r)), "{:?}", result.results);
    assert!(caches.iter().all(|(dir, _)| !dir.exists()), "{:?}", result.results);
    assert!(!recent_build.exists(), "{:?}", result.results);
    assert!(recent_mod.join("golang.org").exists(), "{:?}", result.results);
    assert!(!landed_cache.exists(), "{:?}", result.results);
    assert!(busy_mod.join("golang.org").exists(), "{:?}", result.results);
    assert!(repo.join(".gitignore").exists());
    assert!(decoys.iter().all(|dir| dir.join("notes.md").exists()), "{:?}", result.results);
    assert!(linked.iter().all(|dir| dir.join("github.com/notes.md").exists()), "{:?}", result.results);
    assert!(shared.join("results.txt").exists(), "{:?}", result.results);
    assert!(shared_mods[0].join("results.txt").exists(), "{:?}", result.results);
    assert!(shared_mods[1].join("analysis/results.txt").exists(), "{:?}", result.results);
    // The kept module caches are still read-only.
    let kept_in_worktrees = [worked_in[0].join(".cache/go-mod"), worked_in[1].join(".gomodcache")];
    for dir in [&recent_mod, &busy_mod].into_iter().chain(&shared_mods).chain(&kept_in_worktrees) {
        std::fs::set_permissions(dir.join("golang.org/x/text@v0.14.0"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::remove_dir_all(base).unwrap();
}
