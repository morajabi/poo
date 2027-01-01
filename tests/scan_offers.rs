//! What a scan offers is what a clean takes. Items the safety floor always refuses (outside
//! home and temp, reached through a symlink) are not counted as not in use, and a temp folder
//! is as old as its place in the temp folder, not as the files unpacked into it.
//! Throwaway HOME, TMPDIR and POO_HOME; every clean here is a dry run. One test: env vars are
//! process-wide.
#![cfg(unix)]

use poo::catalog;
use poo::clean::{self, CleanOptions};
use poo::config::Config;
use poo::model::*;
use poo::scan::{self, ScanOptions};
use std::path::Path;
use std::process::Command;

fn write(p: &Path, bytes: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![7u8; bytes]).unwrap();
}

/// Dates every file below `dir` like an npm package does; its folders keep today's date, as
/// unpacking one leaves them. With `folders` too, nobody has worked in it for years.
fn backdate(dir: &Path, folders: bool) {
    let mut c = Command::new("find");
    c.arg(dir);
    if !folders {
        c.args(["-type", "f"]);
    }
    let ok = c.args(["-exec", "touch", "-t", "198510260815", "{}", "+"]).status().unwrap();
    assert!(ok.success());
}

fn at<'a>(r: &'a Report, p: &Path) -> Option<&'a Item> {
    r.items.iter().find(|i| Path::new(&i.path) == p)
}

/// What a dry run says about one item: its status, and why it stays.
fn dry(i: &Item, cat: &catalog::Catalog, mode: RiskLevel) -> (String, String) {
    let res = clean::clean(&[i.clone()], cat, &CleanOptions { mode, dry_run: true, ..Default::default() });
    (res.results[0].status.clone(), res.results[0].reason.clone().unwrap_or_default())
}

#[test]
fn a_scan_offers_only_what_a_clean_takes() {
    let base = std::env::temp_dir().join(format!("poo-offers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let tmp = home.join("tmp");
    let elsewhere = base.join("elsewhere");
    for d in [&tmp, &home.join("dev"), &elsewhere, &base.join("poo/config")] {
        std::fs::create_dir_all(d).unwrap();
    }

    // The same old Rust project, once in home and once outside home and temp.
    let (inside, outside) = (home.join("dev/app"), elsewhere.join("app"));
    for app in [&inside, &outside] {
        write(&app.join("Cargo.toml"), 20);
        write(&app.join("src/main.rs"), 20);
        write(&app.join("target/debug/app"), 300_000);
        write(&app.join("target/.rustc_info.json"), 2);
        backdate(app, true);
    }

    // A path rule that reaches one folder at its real path and through a symlink, and another
    // only through a symlink.
    write(&home.join("dev/real/.traces/one/data"), 300_000);
    write(&home.join("store/hidden/.traces/two/data"), 300_000);
    backdate(&home.join("dev/real"), true);
    backdate(&home.join("store"), true);
    std::os::unix::fs::symlink(home.join("dev/real"), home.join("dev/copy")).unwrap();
    std::os::unix::fs::symlink(home.join("store/hidden"), home.join("dev/only")).unwrap();

    // Two npm packages unpacked just now: every file says 1985. One also links to its host.
    for name in ["pkg-linked", "pkg-plain"] {
        write(&tmp.join(name).join("package/dist/index.js"), 300_000);
        // What makes its node_modules an item of its own, here one too small to list.
        write(&tmp.join(name).join("package/package.json"), 20);
        backdate(&tmp.join(name), false);
    }
    std::fs::create_dir_all(tmp.join("pkg-linked/package/node_modules")).unwrap();
    std::os::unix::fs::symlink(&home, tmp.join("pkg-linked/package/node_modules/host")).unwrap();

    std::fs::create_dir_all(base.join("poo/config/mods/lab")).unwrap();
    std::fs::write(base.join("poo/config/mods/lab/mod.toml"), "id = \"lab\"\nname = \"Lab\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(
        base.join("poo/config/mods/lab/rules.toml"),
        "[[rule]]\nid = \"lab.traces\"\nname = \"Lab traces\"\nbucket = \"build\"\ngroup = \"Traces\"\nkind = \"path\"\npaths = [\"~/dev/*/.traces\"]\neach = true\ncost = \"rebuild\"\n",
    )
    .unwrap();
    std::fs::write(base.join("poo/config/config.toml"), "[scan]\nmin_item_bytes = 100000\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", &tmp);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::remove_var("POO_STATE_DIR");
    std::env::remove_var("POO_CONFIG_DIR");
    std::env::remove_var("POO_READ_ONLY");
    // One process's limit on cleans is not something the report should repeat to the others.
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &elsewhere);

    let cfg = Config::load().unwrap();
    let mut cat = catalog::load(&cfg);
    cat.rules.retain(|r| r.kind != RuleKind::Path || matches!(r.id.as_str(), "lab.traces" | "junk.temp"));
    assert!(cat.rule("lab.traces").is_some(), "{:?}", cat.errors);
    let opts = || ScanOptions { roots: Some(vec![home.join("dev"), elsewhere.clone()]), no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts());
    std::env::remove_var("POO_CLEAN_ONLY_UNDER");

    // In home: offered, and a clean takes it.
    let i = at(&report, &inside.join("target")).expect("the build in home");
    assert_eq!((i.tier, i.risks.len()), (Tier::Cold, 0), "{:?}", i.risks);
    assert_eq!(dry(i, &cat, RiskLevel::Standard).0, "would-clean");

    // Outside home and temp: shown as kept, with the level the clean asks for.
    let o = at(&report, &outside.join("target")).expect("the build outside home");
    assert_eq!(o.tier, Tier::Protected);
    let risk = o.risks.iter().find(|r| r.tag == "safety-floor").expect("says what it needs");
    assert_eq!((risk.level, risk.message.as_str()), (RiskLevel::Danger, "outside your home and temp folders"));
    assert_eq!(o.reasons[0], risk.message);
    let (status, why) = dry(o, &cat, RiskLevel::Force);
    assert_eq!((status.as_str(), why.matches("--dangerously-include-protected").count()), ("skipped", 1), "{}", why);
    assert_eq!(dry(o, &cat, RiskLevel::Danger).0, "would-clean", "picking it still works");

    // Through a symlink: once, at its real path; or shown and never offered.
    assert!(at(&report, &home.join("dev/copy/.traces/one")).is_none(), "the same folder is not listed twice");
    let real = at(&report, &home.join("dev/real/.traces/one")).expect("the real path");
    assert_eq!(dry(real, &cat, RiskLevel::Standard).0, "would-clean");
    let only = at(&report, &home.join("dev/only/.traces/two")).expect("still shown");
    assert!(only.report_only && only.tier == Tier::Protected && only.action.kind == ActionKind::None);
    assert!(only.recommend.as_deref().is_some_and(|r| r.contains("symlink")), "{:?}", only.recommend);
    assert_eq!(dry(only, &cat, RiskLevel::Danger).0, "skipped");

    // Unpacked a moment ago: not "untouched for 3 days", whatever the files inside say.
    for name in ["pkg-linked", "pkg-plain"] {
        assert!(at(&report, &tmp.join(name)).is_none(), "{} was just put here", name);
    }
    // An older report that did offer one is refused at clean time.
    let mut stale = real.clone();
    (stale.path, stale.rule, stale.tier) = (tmp.join("pkg-plain").to_string_lossy().into_owned(), "junk.temp".into(), Tier::Junk);
    stale.last_used = Some(499_162_500);
    let (status, why) = dry(&stale, &cat, RiskLevel::Standard);
    assert!(status == "skipped" && why.contains("since the scan"), "{} {}", status, why);

    // Without the age limit they are listed, dated by the newest thing in them, the link
    // included, and its file counts though it has no size.
    cat.rules.iter_mut().filter(|r| r.id == "junk.temp").for_each(|r| r.min_age_days = 0);
    let report = scan::scan(&cfg, &cat, &opts());
    let p = at(&report, &tmp.join("pkg-linked")).expect("listed without an age limit");
    assert_eq!((p.files, p.tier), (3, Tier::Junk));
    assert!(poo::util::now() - p.last_used.unwrap() < 3600, "{:?}", p.last_used);

    // The point of it all: whatever counts as not in use, a plain clean takes.
    for i in report.items.iter().filter(|i| i.tier.rank() < Tier::Warm.rank()) {
        assert_eq!(dry(i, &cat, RiskLevel::Standard).0, "would-clean", "{}: {:?}", i.path, dry(i, &cat, RiskLevel::Standard).1);
    }
    let _ = std::fs::remove_dir_all(&base);
}
