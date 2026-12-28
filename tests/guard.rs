//! The low-disk guard and `safety.auto_max_tier`: what nothing is using goes first, items in
//! use stay, unless the disk is still below the guard's trigger after that. Dry runs only,
//! in a throwaway HOME with POO_READ_ONLY and POO_CLEAN_ONLY_UNDER set: nothing real is
//! cleaned. One test: env vars are process-wide.
#![cfg(unix)]

use poo::config::Schedule;
use std::path::Path;

/// A cache folder with one file, last used `days` ago.
fn cache(dir: &Path, days: u32) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("blob"), vec![7u8; 2_000_000]).unwrap();
    // std, not `date -v`: that flag is BSD-only and the Linux CI has GNU date.
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(days as u64 * 86_400);
    for p in [dir.join("blob"), dir.to_path_buf()] {
        std::fs::File::open(&p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
    }
}

#[test]
fn guard_stops_at_the_cap_unless_the_disk_is_still_low() {
    let base = std::env::temp_dir().join(format!("poo-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    for d in [home.join("dev"), base.join("poo/config/mods")] {
        std::fs::create_dir_all(d).unwrap();
    }
    cache(&home.join("tools/oldcache"), 30); // unused for a month: cold
    cache(&home.join("tools/usedcache"), 1); // used yesterday: in use (warm)
    std::fs::write(
        base.join("poo/config/mods/fake.toml"),
        r#"
[[rule]]
id = "fake.old"
name = "Old cache"
bucket = "caches"
kind = "path"
paths = ["~/tools/oldcache"]
cost = "rebuild"

[[rule]]
id = "fake.used"
name = "Used cache"
bucket = "caches"
kind = "path"
paths = ["~/tools/usedcache"]
cost = "rebuild"
"#,
    )
    .unwrap();
    let config = |extra: &str| {
        std::fs::write(base.join("poo/config/config.toml"), format!("roots = [\"~/dev\"]\n[scan]\nmin_item_bytes = 1\n{}", extra)).unwrap();
    };
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_READ_ONLY", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    // Only the fake rules above: no Homebrew, simctl or system-wide paths.
    std::env::set_var("POO_ISOLATED", "1");

    let guard = |below: Option<&str>| Schedule {
        when_free_below: below.map(String::from),
        target_free: Some("100%".into()),
        ..poo::schedule::presets().into_iter().find(|p| p.0 == "guard").unwrap().2
    };
    let run = |s: &Schedule| {
        let mut ctx = poo::ops::Ctx::load().unwrap();
        let rec = poo::schedule::run(&ctx, s, true).unwrap();
        let preview = poo::mcp::schedule_preview(&mut ctx, s).unwrap();
        let selected = &preview["would_clean_now"];
        assert_eq!(selected["count"], rec.cleaned, "{preview}");
        assert_eq!(selected["bytes"], rec.freed_bytes, "{preview}");
        assert_eq!(selected["frees"], rec.frees.unwrap_or(0), "{preview}");
        assert_eq!(rec.frees, (rec.status != "not-needed").then_some(rec.freed_bytes));
        assert_eq!(selected["items"].as_array().unwrap().len(), rec.cleaned, "{preview}");
        assert_eq!(selected["reason"].is_string(), rec.status == "not-needed", "{preview}");
        rec
    };

    // The default cap: the cold cache goes, the one in use stays.
    config("");
    let ctx = poo::ops::Ctx::load().unwrap();
    assert_eq!(ctx.cfg.safety.auto_max_tier, poo::model::Tier::Idle);
    let rec = run(&guard(None));
    assert_eq!(rec.cleaned, 1, "{:?}", rec);

    // Still below the trigger after that pass (100% of the disk is never free): the guard goes
    // on to items in use, least regret first, rather than letting the disk fill.
    let rec = run(&guard(Some("100%")));
    assert_eq!(rec.cleaned, 2, "{:?}", rec);

    // Both the approval and the run honor the trigger, target and maximum.
    assert_eq!(run(&guard(Some("0%"))).status, "not-needed");
    assert_eq!(run(&Schedule { target_free: Some("0%".into()), ..guard(None) }).cleaned, 0);
    for (max, expected) in [("1M", 0), ("3M", 1)] {
        let rec = run(&Schedule { max_bytes: Some(max.into()), ..guard(Some("100%")) });
        assert_eq!(rec.cleaned, expected, "{rec:?}");
        assert!(!rec.message.contains("also cleaned items in use"), "{rec:?}");
    }

    // Junk only: nothing here is junk, and the emergency pass is still there when needed.
    config("[safety]\nauto_max_tier = \"junk\"\n");
    assert_eq!(run(&guard(None)).cleaned, 0);
    assert_eq!(run(&guard(Some("100%"))).cleaned, 2);

    // Your own lists hold even in an emergency.
    config("[safety]\ncheck_first = [\"~/tools/usedcache\"]\n");
    assert_eq!(run(&guard(Some("100%"))).cleaned, 1);

    let _ = std::fs::remove_dir_all(&base);
}
