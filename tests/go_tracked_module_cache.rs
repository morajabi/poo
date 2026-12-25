//! A Go build or module cache that git tracks files in (a committed test fixture) is someone's
//! source, and a checkout inside a module cache is someone's work: the clean refuses both, the second also in a worktree
//! whose repository is gone. A real cache is still cleaned: uncommitted and ignored, holding the
//! bare repositories Go keeps under cache/vcs, or in such a worktree, where git cannot be asked.
//! So is a folder another tool tagged with CACHEDIR.TAG, which is not rechecked this way.
//! Throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(unix)]

use poo::{catalog, clean::{self, CleanOptions}, config::Config, model::RuleSpec, plan, scan::{self, ScanOptions}};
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
    for d in ["00", "ff"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
        std::fs::write(dir.join(d).join("object"), vec![1; 1_000_000]).unwrap();
    }
    std::fs::write(dir.join("README"), "This directory holds cached build artifacts from the Go build system.\n").unwrap();
    std::fs::write(dir.join("trim.txt"), "0").unwrap();
}

fn module_cache(dir: &Path) {
    let module = dir.join("golang.org/x/text@v0.14.0");
    let download = dir.join("cache/download/golang.org/x/text/@v");
    std::fs::create_dir_all(&download).unwrap();
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(download.join("list"), "v0.14.0\n").unwrap();
    std::fs::write(module.join("text.go"), vec![1; 2_000_000]).unwrap();
}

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

#[test]
fn a_committed_go_cache_is_not_cleaned() {
    let base = std::env::temp_dir().join(format!("poo-go-tracked-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home/dev/repo")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let root = base.join("home/dev");
    let repo = root.join("repo");
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join(".gitignore"), ".cache/\n").unwrap();
    let committed = repo.join("testdata/modcache");
    let ignored = repo.join(".cache/go-mod");
    module_cache(&committed);
    module_cache(&ignored);
    let committed_build = repo.join("testdata/gocache");
    let ignored_build = repo.join(".cache/go-build");
    build_cache(&committed_build);
    build_cache(&ignored_build);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    // What Go leaves after fetching a module straight from its repository.
    let vcs = ignored.join("cache/vcs/0f3a");
    std::fs::create_dir_all(&vcs).unwrap();
    git(&vcs, &["init", "-q", "--bare"]);
    let orphan = root.join("orphan");
    let orphaned = orphan.join(".gomodcache");
    module_cache(&orphaned);
    std::fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan\n").unwrap();
    // A cache there that someone made a checkout in: that work would not come back.
    let worked_in = orphan.join("gopath/pkg/mod");
    module_cache(&worked_in);
    let dep = worked_in.join("golang.org/x/dep");
    std::fs::create_dir_all(&dep).unwrap();
    git(&dep, &["init", "-q"]);
    // Caches another tool tagged with CACHEDIR.TAG, not rechecked this way: one holding a
    // checkout (as a package manager's does), one with only its tag committed.
    let tagged = [root.join("scratch/toolcache"), root.join("tools/toolcache")];
    for dir in &tagged {
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        std::fs::write(dir.join("data/blob"), vec![1; 2_000_000]).unwrap();
    }
    std::fs::create_dir_all(tagged[0].join("git/dep")).unwrap();
    git(&tagged[0].join("git/dep"), &["init", "-q"]);
    let tools = root.join("tools");
    git(&tools, &["init", "-q"]);
    std::fs::write(tools.join(".gitignore"), "toolcache/data\n").unwrap();
    git(&tools, &["add", "-A"]);
    git(&tools, &["commit", "-qm", "base"]);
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
    let stale = plan::evaluate(cat.plan("stale").unwrap(), &report, &plan::Filter::default(), None, &cat, plan::Admission::default());
    let result = clean::clean(&stale.items, &cat, &CleanOptions::default());

    // The same for a rule that reads no file contents to recognise it.
    let mut folders_only = Config::default();
    folders_only.rule_overrides.insert("go.private-mod-cache".into(), RuleSpec { contains: Some(Default::default()), ..Default::default() });
    let again = clean::clean(&stale.items, &catalog::load(&folders_only), &CleanOptions::default());
    assert!(tagged.iter().all(|dir| !dir.exists()), "a tagged cache was kept: {:?}", result.results);
    for results in [&result.results, &again.results] {
        assert!(committed.join("golang.org/x/text@v0.14.0/text.go").exists(), "stale deleted files git tracks: {:?}", results);
        assert!(dep.join(".git/HEAD").exists(), "stale deleted a checkout: {:?}", results);
        assert!(committed_build.join("00/object").exists(), "stale deleted files git tracks: {:?}", results);
        for dir in [&committed, &committed_build, &worked_in] {
            let refused = results.iter().find(|r| Path::new(&r.path) == dir).unwrap_or_else(|| panic!("{:?}", results));
            assert_eq!(refused.status, "skipped", "{:?}", refused);
        }
    }
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    for dir in [&ignored, &ignored_build, &orphaned] {
        let cleaned = result.results.iter().find(|r| Path::new(&r.path) == dir).unwrap_or_else(|| panic!("{:?}", result.results));
        assert_eq!(cleaned.status, "cleaned", "{:?}", cleaned);
        assert!(!dir.exists());
    }
    std::fs::remove_dir_all(base).unwrap();
}
