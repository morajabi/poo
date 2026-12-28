//! APFS clones share their blocks with files that stay, so deleting one gives little or no
//! space back. Plans and cleans say how much is sure to come back, beside the full size.
//! Everything runs in a throwaway HOME and POO_HOME. One test: env vars are process-wide.
#![cfg(target_os = "macos")]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::ops;
use poo::plan::{self, Admission, Filter};
use poo::scan::{self, ScanOptions};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

const SIZE: u64 = 60_000_000;

fn run(dir: &Path, cmd: &str, args: &[&str]) {
    let out = Command::new(cmd).args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn git(dir: &Path, args: &[&str]) {
    run(dir, "git", &[&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"], args].concat());
}

fn age(p: &Path) {
    if p.is_dir() {
        for e in fs::read_dir(p).unwrap() {
            age(&e.unwrap().path());
        }
    }
    fs::File::open(p).unwrap().set_modified(SystemTime::now() - Duration::from_secs(60 * 86400)).unwrap();
}

#[test]
fn clones_of_files_that_stay_are_not_counted_as_space() {
    let base = std::env::temp_dir().join(format!("poo-cloned-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let dev = home.join("dev");
    fs::create_dir_all(&dev).unwrap();
    let base = fs::canonicalize(&base).unwrap();
    let (home, dev) = (base.join("home"), base.join("home/dev"));
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_NO_GH", "1");
    for v in ["POO_CONFIG_DIR", "POO_STATE_DIR", "POO_READ_ONLY"] {
        std::env::remove_var(v);
    }

    // A package store that stays, an install cloned from it, one with files of its own, and a
    // worktree with a cloned install inside.
    fs::write(base.join("store"), vec![7u8; SIZE as usize]).unwrap();
    let project = |name: &str| {
        let dir = dev.join(name);
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::write(dir.join("package.json"), "{}").unwrap();
        fs::write(dir.join("package-lock.json"), "{}").unwrap();
        fs::write(dir.join(".gitignore"), "node_modules/\n.worktrees/\n").unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-qm", "init"]);
        dir
    };
    let cloned = project("cloned");
    let own = project("own");
    let store = base.join("store");
    let clone_to = |to: &Path| run(&base, "cp", &["-c", store.to_str().unwrap(), to.to_str().unwrap()]);
    clone_to(&cloned.join("node_modules/pkg/lib.js"));
    fs::write(own.join("node_modules/pkg/lib.js"), vec![9u8; SIZE as usize]).unwrap();
    let wt = own.join(".worktrees/task");
    git(&own, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "task"]);
    fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
    clone_to(&wt.join("node_modules/pkg/lib.js"));
    age(&dev);

    let cfg = Config::default();
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![dev.clone()]), roots_only: true, no_providers: true, full: true, ..Default::default() };
    let mut report = scan::scan(&cfg, &cat, &opts);
    let at = |r: &Report, p: &Path| r.items.iter().find(|i| Path::new(&i.path) == p).cloned();
    let (c, o) = (at(&report, &cloned.join("node_modules")).unwrap(), at(&report, &own.join("node_modules")).unwrap());
    assert!(c.total_bytes >= SIZE && c.frees_total() < 1_000_000, "{} {}", c.total_bytes, c.frees_total());
    assert!(o.frees_total() >= SIZE);
    // The worktree's total holds the install inside it, and so does what it frees.
    let w = at(&report, &wt).unwrap();
    assert!(w.total_bytes >= SIZE && w.frees_total() < 1_000_000, "{} {}", w.total_bytes, w.frees_total());

    // Asked for space, poo takes the install that gives some.
    let adm = Admission::default();
    let pick = |r: &Report, id: &str, target| plan::evaluate(cat.plan(id).unwrap(), r, &Filter::default(), target, &cat, adm);
    let free = pick(&report, "emergency", Some(50_000_000));
    assert_eq!(free.items.iter().map(|i| &i.id).collect::<Vec<_>>(), [&o.id]);
    let stale = pick(&report, "stale", None);
    assert!(stale.items.iter().any(|i| i.id == c.id));
    assert!(stale.bytes >= 2 * SIZE && stale.frees < SIZE + 2_000_000, "{} {}", stale.bytes, stale.frees);

    // A clean says the same, and promises no more space than that from the background erase.
    let opts = |dry| CleanOptions::from_config(&cfg, RiskLevel::Standard, dry, "cli");
    let dry = clean::clean(std::slice::from_ref(&c), &cat, &opts(true));
    assert_eq!((dry.freed_bytes, dry.frees), (c.total_bytes, c.frees_total()));
    let res = clean::clean(std::slice::from_ref(&c), &cat, &opts(false));
    assert_eq!(res.cleaned, 1, "{:?}", res.results);
    assert_eq!((res.freed_bytes, res.frees), (c.total_bytes, c.frees_total()));
    assert!(res.erasing_bytes <= res.frees);
    let history = clean::history(1);
    assert!(serde_json::to_string(&history).unwrap().contains(&format!("\"frees\":{}", c.frees_total())), "{history:?}");
    ops::forget_cleaned(&ops::Ctx::load().unwrap(), &mut report, &res);
    let after = pick(&report, "stale", None);
    assert_eq!((stale.bytes - after.bytes, stale.frees - after.frees), (c.total_bytes, c.frees_total()));
    fs::remove_dir_all(&base).unwrap();
}
