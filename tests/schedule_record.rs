//! A real run of a schedule is logged and saved as its last run whoever starts it: the
//! scheduler, Poo.app (`poo schedule run`), a person or an agent. Really cleans, but only a
//! throwaway HOME (POO_CLEAN_ONLY_UNDER). One test: env vars are process-wide.
#![cfg(unix)]

use poo::schedule::{load_state, RunLock};

#[test]
fn a_real_run_is_recorded_and_a_dry_run_is_not() {
    let base = std::env::temp_dir().join(format!("poo-schedule-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home/dev")).unwrap();
    std::fs::create_dir_all(base.join("poo/config/mods")).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let cache = home.join("tools/oldcache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("blob"), vec![7u8; 2_000_000]).unwrap();
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    for p in [cache.join("blob"), cache.clone()] {
        std::fs::File::open(&p).unwrap().set_times(std::fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
    }
    std::fs::write(
        base.join("poo/config/mods/fake.toml"),
        "[[rule]]\nid = \"fake.old\"\nname = \"Old cache\"\nbucket = \"caches\"\nkind = \"path\"\npaths = [\"~/tools/oldcache\"]\ncost = \"rebuild\"\n",
    )
    .unwrap();
    std::fs::write(
        base.join("poo/config/config.toml"),
        "roots = [\"~/dev\"]\n[scan]\nmin_item_bytes = 1\n[app]\nnotify_cleans = false\n\
         [[schedule]]\nid = \"guard\"\nplan = \"emergency\"\nevery = \"15m\"\nwhen_free_below = \"100%\"\ntarget_free = \"100%\"\nnotify = false\n",
    )
    .unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::remove_var("POO_READ_ONLY");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_ISOLATED", "1");

    let ctx = poo::ops::Ctx::load().unwrap();
    let guard = ctx.cfg.schedule[0].clone();
    let log = || std::fs::read_to_string(poo::config::state_dir().join("scheduler.log")).unwrap_or_default();
    assert!(poo::config::state_dir().starts_with(&base), "the state stays in the sandbox");

    assert_eq!(poo::schedule::run(&ctx, &guard, true).unwrap().status, "dry-run");
    assert!(load_state().last_run.is_empty() && log().is_empty(), "a dry run leaves no trace: {}", log());
    assert!(cache.exists());

    // Another clean holds the lock: nothing ran, so nothing is recorded.
    let lock = RunLock::try_acquire("test").unwrap();
    assert_eq!(poo::schedule::run(&ctx, &guard, false).unwrap().status, "busy");
    assert!(load_state().last_run.is_empty() && log().is_empty(), "{}", log());
    drop(lock);

    let rec = poo::schedule::run(&ctx, &guard, false).unwrap();
    assert_eq!((rec.status.as_str(), rec.cleaned), ("ran", 1), "{rec:?}");
    assert!(!cache.exists());
    let last = load_state().last_run["guard"].clone();
    assert_eq!((last.at, last.freed_bytes, last.message.as_str()), (rec.at, rec.freed_bytes, rec.message.as_str()));
    assert!(last.still_low, "the trigger is 100% of the disk");
    assert_eq!(log().lines().count(), 1, "{}", log());
    assert!(log().contains("guard: ran freed") && log().contains("still below 100%"), "{}", log());

    // The scheduler sees that run: not due again for 15 minutes, and its own note is kept.
    assert!(poo::schedule::tick().unwrap().is_empty());
    let state = load_state();
    assert_eq!(state.last_run["guard"].at, rec.at, "a tick does not undo it");
    assert!(state.last_tick >= rec.at);

    // A failed run is recorded too, and the caller still gets the error.
    let broken = poo::config::Schedule { plan: "no-such-plan".into(), ..guard };
    assert!(poo::schedule::run(&ctx, &broken, false).is_err());
    assert_eq!(load_state().last_run["guard"].status, "error");
    assert!(log().contains("guard: failed: unknown plan"), "{}", log());

    let _ = std::fs::remove_dir_all(&base);
}
