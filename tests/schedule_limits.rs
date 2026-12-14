#![cfg(unix)]
use std::time::{Duration, Instant, SystemTime};

#[test]
fn limits_defer_and_recheck_items() {
    let base = std::env::temp_dir().join(format!("poo-schedule-limits-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home/dev")).unwrap();
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let home = base.join("home");
    let mut rules = String::new();
    for name in ["one", "two", "three"] {
        let dir = home.join("tools").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("blob"), vec![7u8; 4096]).unwrap();
        let old = SystemTime::now() - Duration::from_secs(30 * 86400);
        for path in [dir.join("blob"), dir] {
            std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_accessed(old).set_modified(old)).unwrap();
        }
        rules.push_str(&format!("\n[[rule]]\nid = \"fake.{name}\"\nname = \"{name}\"\nbucket = \"caches\"\nkind = \"path\"\npaths = [\"~/tools/{name}\"]\ncost = \"rebuild\"\n"));
    }
    std::fs::write(base.join("poo/config/mods/fake.toml"), rules).unwrap();
    std::fs::write(base.join("poo/config/config.toml"), "roots = [\"~/dev\"]\n[scan]\nmin_item_bytes = 1\n").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_READ_ONLY", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_ISOLATED", "1");
    let ctx = poo::ops::Ctx::load().unwrap();
    let mut schedule = poo::schedule::presets().into_iter().find(|p| p.0 == "nightly").unwrap().2;
    schedule.max_items = std::num::NonZeroU64::new(1);
    let limited = poo::schedule::run(&ctx, &schedule, true).unwrap();
    assert_eq!(limited.cleaned, 1, "{limited:?}");
    assert_eq!(limited.deferred.len(), 2);
    assert_eq!(limited.deferred_reason, "item limit");
    assert!(limited.message.contains("item limit"));
    schedule.max_items = None;
    assert_eq!(poo::schedule::run(&ctx, &schedule, true).unwrap().cleaned, 3);
    let report = poo::scan::scan_auto_saved(&ctx.cfg, &ctx.cat, &Default::default()).unwrap();
    let items: Vec<_> = report.items.iter().filter(|i| limited.deferred.contains(&i.id)).cloned().collect();
    assert_eq!(items.len(), 2);
    let opts = poo::clean::CleanOptions { dry_run: true, time_limit: Some((Instant::now(), Duration::ZERO)), ..Default::default() };
    let expired = poo::clean::clean_with(&items, &ctx.cat, &opts, None);
    assert!(expired.results.is_empty());
    assert!(!expired.cancelled);
    let opts = poo::clean::CleanOptions { time_limit: Some((Instant::now(), Duration::from_secs(u64::MAX))), ..opts };
    assert_eq!(poo::clean::clean_with(&items, &ctx.cat, &opts, None).results.len(), 2);
    let path = &items[0].path;
    let now = SystemTime::now();
    for p in [std::path::Path::new(path).join("blob"), std::path::PathBuf::from(path)] {
        std::fs::File::open(p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now)).unwrap();
    }
    let after = poo::schedule::run(&ctx, &schedule, true).unwrap();
    assert_eq!(after.cleaned, 2, "{after:?}");
    std::fs::remove_dir_all(base).unwrap();
}
