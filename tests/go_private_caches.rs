//! Go build and module caches outside the default locations are recognised by their contents,
//! in a plain folder and in a checkout's git-ignored folder, and cleaned once unused. Throwaway
//! HOME and POO_HOME. One test: env vars are process-wide.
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
    age(&root, 40);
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
    for dir in &decoys {
        assert!(report.items.iter().all(|i| !Path::new(&i.path).starts_with(dir)), "listed {}", dir.display());
    }

    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    let result = clean::clean(&stale.items, &cat, &CleanOptions::default());
    assert!(result.results.iter().all(|r| r.status == "cleaned"), "{:?}", result.results);
    assert!(caches.iter().all(|(dir, _)| !dir.exists()), "{:?}", result.results);
    assert!(repo.join(".gitignore").exists());
    assert!(decoys.iter().all(|dir| dir.join("notes.md").exists()), "{:?}", result.results);
    std::fs::remove_dir_all(base).unwrap();
}
