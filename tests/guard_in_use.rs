//! When the low-disk guard may clean items in use: only with less than 5 GB free after
//! cleaning what nothing uses, and only until 10 GB are free. Free space and sizes are made
//! up, so nothing depends on the disk the tests run on, and nothing is cleaned. One test: env
//! vars are process-wide.
#![cfg(unix)]

use poo::config::Schedule;
use poo::model::{DiskInfo, Report};
use std::path::Path;

const GB: u64 = 1_000_000_000;

/// A cache folder with one file, last used `days` ago.
fn cache(dir: &Path, days: u64) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("blob"), vec![7u8; 20_000]).unwrap();
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    for p in [dir.join("blob"), dir.to_path_buf()] {
        std::fs::File::open(&p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
    }
}

#[test]
fn guard_takes_items_in_use_only_when_the_disk_is_about_to_fill() {
    let base = std::env::temp_dir().join(format!("poo-guard-in-use-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home/dev")).unwrap();
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let mut rules = String::new();
    // Unused for a month (cold), and used one to four days ago (in use, oldest goes first).
    for (name, days) in [("old1", 30), ("old2", 31), ("used1", 1), ("used2", 2), ("used3", 3), ("used4", 4)] {
        cache(&home.join("tools").join(name), days);
        rules += &format!("[[rule]]\nid = \"fake.{name}\"\nname = \"{name}\"\nbucket = \"caches\"\nkind = \"path\"\npaths = [\"~/tools/{name}\"]\ncost = \"rebuild\"\nidle_days = 6\n\n");
    }
    std::fs::write(base.join("poo/config/mods/fake.toml"), rules).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_READ_ONLY", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_ISOLATED", "1");

    let ctx = |extra: &str| {
        std::fs::write(base.join("poo/config/config.toml"), format!("roots = [\"~/dev\"]\n[scan]\nmin_item_bytes = 1\n{extra}")).unwrap();
        poo::ops::Ctx::load().unwrap()
    };
    let scan = |c: &poo::ops::Ctx| poo::scan::scan_auto_saved(&c.cfg, &c.cat, &Default::default()).unwrap();
    // The scanned items with made-up sizes, on a 500 GB disk with this much free.
    let disk = |r: &Report, free: u64, sizes: &[(&str, u64)]| {
        let mut r = r.clone();
        for i in &mut r.items {
            i.name = Path::new(&i.path).file_name().unwrap().to_string_lossy().into_owned();
        }
        r.disk = DiskInfo { total: 500 * GB, free, used: 500 * GB - free };
        r.items.retain(|i| sizes.iter().any(|(n, _)| *n == i.name));
        assert_eq!(r.items.len(), sizes.len(), "every item was found");
        for i in &mut r.items {
            i.bytes = sizes.iter().find(|(n, _)| *n == i.name).unwrap().1;
            i.total_bytes = i.bytes;
        }
        r
    };
    let guard = |below: &str, target: &str| Schedule {
        when_free_below: Some(below.into()),
        target_free: Some(target.into()),
        ..poo::schedule::presets().into_iter().find(|p| p.0 == "guard").unwrap().2
    };
    let c = ctx("");
    let r = scan(&c);
    let picks = |c: &poo::ops::Ctx, s: &Schedule, r: &Report| {
        let (plan, cap) = poo::schedule::selection(c, s, r).unwrap();
        assert_eq!(plan.count, plan.items.len());
        assert_eq!(plan.bytes, plan.items.iter().map(|i| i.total_bytes).sum::<u64>());
        let top = plan.items.iter().map(|i| i.tier).chain([c.cfg.safety.auto_tier()]).max_by_key(|t| t.rank());
        assert_eq!(Some(cap), top, "the clean goes no further than the plan");
        let mut names: Vec<String> = plan.items.iter().map(|i| i.name.clone()).collect();
        names.sort();
        names.join(" ")
    };
    let small = [("old1", GB / 10), ("old2", GB / 10), ("used1", 2 * GB), ("used2", 2 * GB), ("used3", 2 * GB), ("used4", 2 * GB)];

    // A little under an early trigger, with too little unused to get back over it: nothing in
    // use goes, however far away the target is.
    assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&r, 18_900_000_000, &small)), "old1 old2");
    assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&r, 4_900_000_000, &small)), "old1 old2", "5.1 GB free after the unused ones");

    // About to fill: items in use go too, longest unused first, until 10 GB are free, so
    // the next build does not bring it right back.
    assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&r, 4_700_000_000, &small)), "old1 old2 used2 used3 used4");
    assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&r, 2 * GB, &small)), "old1 old2 used1 used2 used3 used4");
    assert_eq!(picks(&c, &guard("5G", "20G"), &disk(&r, 4_700_000_000, &small)), "old1 old2 used2 used3 used4", "as set up by the app");

    // One big item in use covers what is missing, and does not push out the unused ones.
    let big = [("old1", GB / 10), ("old2", GB / 10), ("used1", 40 * GB)];
    assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&r, 4 * GB, &big)), "old1 old2 used1");

    // A lower trigger or target lowers both limits.
    assert_eq!(picks(&c, &guard("5G", "8G"), &disk(&r, 4 * GB, &small)), "old1 old2 used3 used4");
    assert_eq!(picks(&c, &guard("3G", "50G"), &disk(&r, 2_900_000_000, &small)), "old1 old2");
    assert_eq!(picks(&c, &guard("3G", "50G"), &disk(&r, GB, &small)), "old1 old2 used2 used3 used4", "until 6 GB");
    assert_eq!(picks(&c, &guard("20G", "3G"), &disk(&r, 2 * GB, &small)), "old1 old2 used4");

    // Its own limits, or never. The last one is how it worked up to 0.1.30.
    let own = |below: &str, until: Option<&str>| Schedule { clean_in_use_when_free_below: Some(below.into()), clean_in_use_until_free: until.map(String::from), ..guard("20G", "50G") };
    assert_eq!(picks(&c, &own("never", None), &disk(&r, 0, &small)), "old1 old2");
    assert_eq!(picks(&c, &own("2G", None), &disk(&r, 4 * GB, &small)), "old1 old2");
    assert_eq!(picks(&c, &own("2G", None), &disk(&r, GB, &small)), "old1 old2 used3 used4", "until 4 GB");
    assert_eq!(picks(&c, &own("5G", Some("6G")), &disk(&r, 4 * GB, &small)), "old1 old2 used4");
    assert_eq!(picks(&c, &own("20G", Some("50G")), &disk(&r, 18_900_000_000, &small)), "old1 old2 used1 used2 used3 used4");

    // Only a guard does this; the maximum per run still holds.
    let full = disk(&r, 0, &small);
    assert_eq!(picks(&c, &Schedule { when_free_below: None, ..guard("20G", "50G") }, &full), "old1 old2");
    assert_eq!(picks(&c, &Schedule { max_bytes: Some("1G".into()), ..guard("20G", "50G") }, &full), "old1 old2");

    // A lower cap still allows the last resort, cleaning unused items first.
    let junk = ctx("[safety]\nauto_max_tier = \"junk\"\n");
    assert_eq!(picks(&junk, &guard("20G", "50G"), &disk(&r, 18 * GB, &small)), "");
    assert_eq!(picks(&junk, &guard("20G", "50G"), &disk(&r, 4_900_000_000, &small)), "old1 old2", "unused items are enough");
    assert_eq!(picks(&junk, &guard("20G", "50G"), &disk(&r, 4 * GB, &small)), "old1 old2 used2 used3 used4");

    // Your own lists hold even then.
    for list in ["keep", "check_first"] {
        let c = ctx(&format!("[safety]\n{list} = [\"~/tools/used3\", \"~/tools/used4\"]\n"));
        assert_eq!(picks(&c, &guard("20G", "50G"), &disk(&scan(&c), 0, &small)), "old1 old2 used1 used2", "{list}");
    }

    let _ = std::fs::remove_dir_all(&base);
}
