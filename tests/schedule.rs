//! When schedules run. launchd wakes poo every 15 minutes, out of step with a schedule's
//! HH:MM and not at all while the Mac sleeps, so a daily slot has to stay due until a tick
//! catches it. Times are local; the dates sit in mid-January, clear of daylight saving changes.

use poo::config::Schedule;
use poo::model::{DiskInfo, Tier};
use poo::schedule::{describe, due_at, effective, notice, presets, records, rests_until, set, validate, RunRecord, KEYS};

const ADDED: i64 = 1_768_478_400; // 2026-01-15 12:00 UTC

fn preset(id: &str) -> Schedule {
    presets().into_iter().find(|(p, _, _)| *p == id).map(|(_, _, s)| s).unwrap()
}

fn due(s: &Schedule, last: Option<i64>, now: i64) -> bool {
    now >= due_at(s, last, ADDED, now)
}

#[test]
fn nightly_runs_at_the_first_tick_after_its_time() {
    let nightly = preset("nightly");
    // The first 03:30 after the schedule was added.
    let slot = due_at(&nightly, None, ADDED, ADDED);
    assert!(slot > ADDED && slot - ADDED <= 86400, "{} is not the next 03:30", slot);

    assert!(!due(&nightly, None, slot - 12 * 60), "03:18 is too early");
    assert!(due(&nightly, None, slot + 3 * 60), "the 03:33 tick runs it");
    assert!(due(&nightly, None, slot + 5 * 3600 + 30 * 60), "asleep at 03:30, it runs on wake");

    // After running at 03:33 the next run is the next night's 03:30, and its 03:33 tick runs it.
    let ran = slot + 3 * 60;
    assert_eq!(due_at(&nightly, Some(ran), ADDED, ran), slot + 86400);
    assert!(!due(&nightly, Some(ran), slot + 86400 - 12 * 60));
    assert!(due(&nightly, Some(ran), slot + 86400 + 3 * 60));

    // A late run (woke at 09:00) does not push the next night out.
    let late = slot + 5 * 3600 + 30 * 60;
    assert_eq!(due_at(&nightly, Some(late), ADDED, late), slot + 86400);
}

#[test]
fn weekly_waits_a_week_from_the_slot_it_served() {
    let weekly = preset("weekly");
    let slot = due_at(&weekly, None, ADDED, ADDED);
    let ran = slot + 10 * 60;
    assert_eq!(due_at(&weekly, Some(ran), ADDED, ran), slot + 7 * 86400);
    assert!(!due(&weekly, Some(ran), slot + 6 * 86400 + 3 * 60));
    assert!(due(&weekly, Some(ran), slot + 7 * 86400 + 3 * 60));
}

#[test]
fn interval_schedules_run_every_interval() {
    let guard = preset("guard");
    assert!(due(&guard, None, ADDED), "never ran: due now");
    assert_eq!(due_at(&guard, Some(ADDED), ADDED, ADDED), ADDED + 900);
}

#[test]
fn which_runs_replace_the_last_record() {
    let rec = |status: &str| RunRecord { status: status.into(), ..Default::default() };
    assert!(records(None, &rec("not-needed")), "the first check is recorded");
    assert!(!records(Some(&rec("ran")), &rec("not-needed")), "a check keeps the last real run");
    assert!(records(Some(&rec("error")), &rec("not-needed")), "an old error does not stay the state forever");
    assert!(!records(Some(&rec("error")), &rec("busy")), "busy tries again next tick");
    assert!(records(Some(&rec("ran")), &rec("ran")));
    assert!(records(Some(&rec("ran")), &rec("error")));
}

const GB: u64 = 1_000_000_000;

#[test]
fn a_guard_with_nothing_more_to_clean_rests_an_hour() {
    let guard = Schedule { when_free_below: Some("20G".into()), target_free: Some("50G".into()), ..preset("guard") };
    let disk = |free: u64| DiskInfo { total: 500 * GB, free, used: 500 * GB - free };
    let last = RunRecord { at: ADDED, status: "ran".into(), free_after: 15 * GB, still_low: true, ..Default::default() };
    let hour = Some(ADDED + 3600);
    assert_eq!(rests_until(&guard, Some(&last), &disk(15 * GB)), hour);
    assert_eq!(rests_until(&guard, Some(&last), &disk(18 * GB)), hour, "still erasing in the background");
    assert_eq!(rests_until(&guard, Some(&last), &disk(14 * GB)), None, "space keeps dropping");
    let low = RunRecord { free_after: 5 * GB, ..last.clone() };
    assert_eq!(rests_until(&guard, Some(&low), &disk(4_900_000_000)), None, "very low");
    assert_eq!(rests_until(&guard, Some(&RunRecord { still_low: false, ..last.clone() }), &disk(15 * GB)), None);
    assert_eq!(rests_until(&guard, None, &disk(15 * GB)), None, "never ran");
    // At the default 5 GB trigger every moment below it is urgent.
    assert_eq!(rests_until(&preset("guard"), Some(&low), &disk(4_900_000_000)), None);
    assert_eq!(rests_until(&preset("nightly"), Some(&last), &disk(15 * GB)), None, "only a guard");
}

#[test]
fn a_run_is_worth_a_notification_only_when_it_says_something() {
    let guard = Schedule { when_free_below: Some("20G".into()), ..preset("guard") };
    let ran = |at: i64, freed_bytes: u64, still_low: bool| RunRecord { at, status: "ran".into(), freed_bytes, free_after: 15 * GB, still_low, ..Default::default() };
    assert!(notice(&guard, None, &ran(ADDED, 2 * GB, false)).unwrap().contains("freed 2.00 GB"));
    assert_eq!(notice(&guard, None, &ran(ADDED, 1_052_672, false)), None, "1 MB");
    assert!(notice(&preset("nightly"), None, &ran(ADDED, 1_052_672, false)).is_some(), "once a night is not noise");
    assert_eq!(notice(&preset("nightly"), None, &ran(ADDED, 0, false)), None);
    assert_eq!(notice(&guard, None, &RunRecord { status: "not-needed".into(), ..ran(ADDED, 2 * GB, true) }), None);

    // Staying low is said once, then only what later runs free.
    let first = ran(ADDED, 0, true);
    let text = notice(&guard, None, &first).unwrap();
    assert!(text.contains("still below 20G") && !text.contains("freed"), "{text}");
    assert_eq!(notice(&guard, Some(&first), &ran(ADDED + 3600, 0, true)), None);
    let later = notice(&guard, Some(&first), &ran(ADDED + 3600, 2 * GB, true)).unwrap();
    assert!(later.contains("freed") && !later.contains("still below"), "{later}");
    assert!(notice(&guard, Some(&first), &ran(ADDED + 3 * 86_400, 0, true)).is_some(), "another time");

    // Cleaning things in use is always said, however little it was.
    let used = RunRecord { message: "less than 5.00 GB free after cleaning what nothing uses, so it also cleaned items in use".into(), ..ran(ADDED, 1000, true) };
    assert!(notice(&guard, Some(&first), &used).unwrap().contains("things you use"));
}

#[test]
fn a_record_from_an_older_version_still_loads() {
    let old = r#"{"at": 1, "status": "ran", "freed_bytes": 2, "cleaned": 1, "skipped": 0, "failed": 0, "free_after": 3, "message": ""}"#;
    assert!(!serde_json::from_str::<RunRecord>(old).unwrap().still_low);
}

fn changed(s: &Schedule, words: &[&str]) -> Schedule {
    let mut s = s.clone();
    set(&mut s, &words.iter().map(|w| w.to_string()).collect::<Vec<_>>()).unwrap_or_else(|e| panic!("{words:?}: {e}"));
    s
}

/// Guards saved without these settings go by them, so an update must not move them. Recommend
/// other numbers in the preset, which only new guards get.
#[test]
fn a_saved_guard_keeps_its_numbers() {
    let saved: Schedule = toml::from_str("id = 'guard'\nplan = 'emergency'\nevery = '15m'\nwhen_free_below = '20G'\ntarget_free = '50G'").unwrap();
    let e = effective(&saved, 500 * GB);
    let want = [("clean_in_use_until_free", "10G"), ("clean_in_use_when_free_below", "5G"), ("notify_min_freed", "100M"), ("skip_wait_if_free_drops_by", "1G"), ("wait_if_nothing_to_clean", "1h")];
    assert_eq!(e.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>(), want);
    assert!(effective(&preset("nightly"), 500 * GB).is_empty());
    // An older poo refuses settings it does not know, so only what someone changed is saved.
    let text = toml::to_string(&preset("guard")).unwrap();
    assert!(!text.contains("in_use") && !text.contains("wait_if_nothing_to_clean") && !text.contains("notify_min_freed"), "{text}");
}

#[test]
fn set_changes_only_what_it_names() {
    let guard = changed(&preset("guard"), &["max_bytes=30G", "exclude_buckets=ai, models", "notify=off"]);
    let s = changed(&guard, &["clean_in_use_when_free_below = never", "target_free=40G"]);
    assert_eq!((s.clean_in_use_when_free_below.as_deref(), s.target_free.as_deref(), s.when_free_below.as_deref()), (Some("never"), Some("40G"), Some("5G")));
    assert_eq!((s.max_bytes.as_deref(), s.exclude_buckets.join("+"), s.notify), (Some("30G"), "ai+models".to_string(), false));
    // `none` for things in use means never, not the default; elsewhere it clears the setting.
    assert_eq!(changed(&guard, &["clean_in_use_when_free_below=none"]).clean_in_use_when_free_below.as_deref(), Some("never"));
    assert_eq!(changed(&s, &["clean_in_use_when_free_below=default", "max_bytes=none"]), changed(&preset("guard"), &["target_free=40G", "exclude_buckets=ai,models", "notify=false"]));
    for bad in ["clean_in_use=never", "every=default", "notify=maybe", "target_free", "id=other"] {
        assert!(set(&mut guard.clone(), &[bad.into()]).is_err(), "{bad}");
    }
    // Every setting `show` lists can be set, and every field can be reached.
    let keys: Vec<&str> = KEYS.iter().map(|(k, _)| *k).collect();
    let full = changed(&guard, &["at=03:30", "clean_in_use_when_free_below=2G", "clean_in_use_until_free=4G", "wait_if_nothing_to_clean=3h", "skip_wait_if_free_drops_by=2G", "notify_min_freed=0", "buckets=build", "tags=a", "exclude_tags=b"]);
    let fields = serde_json::to_value(&full).unwrap();
    let mut fields: Vec<&str> = fields.as_object().unwrap().keys().map(|k| k.as_str()).filter(|k| *k != "id").collect();
    fields.sort();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(fields, sorted);
}

#[test]
fn settings_that_contradict_each_other_are_refused() {
    let cat = poo::catalog::load(&poo::config::Config::default());
    let check = |words: &[&str]| validate(&changed(&preset("guard"), words), &cat).map_err(|e| e.to_string());
    for ok in [&["clean_in_use_when_free_below=never"][..], &["clean_in_use_when_free_below=5G", "clean_in_use_until_free=5G"], &["when_free_below=20G", "target_free=50G", "clean_in_use_when_free_below=20G", "clean_in_use_until_free=50G"], &["wait_if_nothing_to_clean=15m", "notify_min_freed=0"], &["when_free_below=10%", "target_free=20%", "clean_in_use_when_free_below=2%"]] {
        assert_eq!(check(ok), Ok(()), "{ok:?}");
    }
    for (bad, why) in [
        (&["target_free=4G"][..], "target_free (4G) must be at least when_free_below (5G)"),
        (&["clean_in_use_until_free=1G"], "clean_in_use_until_free (1G) must be at least clean_in_use_when_free_below (5G)"),
        (&["clean_in_use_when_free_below=3"], "needs a unit"),
        (&["wait_if_nothing_to_clean=5m"], "every 15 minutes"),
        (&["notify_min_freed=10%"], "a size like 100M"),
        (&["when_free_below=none", "clean_in_use_when_free_below=never"], "only works with when_free_below"),
    ] {
        assert!(check(bad).unwrap_err().contains(why), "{bad:?}: {:?}", check(bad));
    }
}

#[test]
fn a_guard_says_what_it_does_with_its_own_numbers() {
    let say = |words: &[&str], auto: Tier| describe(&changed(&preset("guard"), words), auto, 500 * GB);
    let plain = say(&[], Tier::Idle);
    for part in ["less than 5G is free", "until 20G is free", "also cleans things in use", "until 10G is free", "after 1h or once another 1G"] {
        assert!(plain.contains(part), "{part}: {plain}");
    }
    assert!(say(&["clean_in_use_when_free_below=never"], Tier::Idle).contains("Never cleans things in use"));
    // The trigger is lower than the default 5G: that is what counts, and what it says.
    let low = say(&["when_free_below=2G"], Tier::Idle);
    assert!(low.contains("less than 2G is free even then") && low.contains("until 4G is free"), "{low}");
    assert!(!say(&[], Tier::Warm).contains("even then"), "routine cleanups take things in use already");
    assert!(describe(&preset("nightly"), Tier::Idle, 500 * GB).starts_with("Every 1d at 03:30"));
}

#[test]
fn a_guard_goes_by_its_own_recheck_and_notify_from() {
    let guard = changed(&preset("guard"), &["when_free_below=20G", "target_free=50G", "wait_if_nothing_to_clean=3h", "skip_wait_if_free_drops_by=5G", "clean_in_use_when_free_below=never", "notify_min_freed=2G"]);
    let disk = |free: u64| DiskInfo { total: 500 * GB, free, used: 500 * GB - free };
    let last = RunRecord { at: ADDED, status: "ran".into(), free_after: 15 * GB, still_low: true, ..Default::default() };
    assert_eq!(rests_until(&guard, Some(&last), &disk(11 * GB)), Some(ADDED + 3 * 3600));
    assert_eq!(rests_until(&guard, Some(&last), &disk(10 * GB)), None);
    let tiny = RunRecord { free_after: GB, ..last.clone() };
    assert_eq!(rests_until(&guard, Some(&tiny), &disk(GB)), Some(ADDED + 3 * 3600), "looking sooner would not help: it leaves things in use alone");
    let ran = |freed_bytes: u64| RunRecord { at: ADDED, status: "ran".into(), freed_bytes, ..Default::default() };
    assert_eq!((notice(&guard, None, &ran(GB)), notice(&guard, None, &ran(3 * GB)).is_some()), (None, true));
    assert!(notice(&changed(&guard, &["notify_min_freed=0"]), None, &ran(1000)).is_some());
    assert_eq!(notice(&changed(&preset("nightly"), &["notify_min_freed=2G"]), None, &ran(GB)), None, "works for any schedule");
}

/// The commands and the table people copy from: a renamed setting or a changed default must not
/// live on there.
#[test]
fn documented_settings_exist_and_go_together() {
    let cat = poo::catalog::load(&poo::config::Config::default());
    let docs = include_str!("../docs/mods.md");
    let mut tried = 0;
    for text in [docs, include_str!("../README.md"), include_str!("../src/skill.md"), include_str!("../src/agent.rs"), include_str!("../src/config.rs")] {
        for command in text.split("poo schedule set guard ").skip(1) {
            let words: Vec<&str> = command.lines().next().unwrap().split_whitespace().map(|w| w.trim_end_matches(['`', '.', ',', '"', ')', ';'])).take_while(|w| w.contains('=')).collect();
            if words.is_empty() || words == ["key=value"] {
                continue;
            }
            validate(&changed(&preset("guard"), &words), &cat).unwrap_or_else(|e| panic!("{words:?}: {e}"));
            tried += 1;
        }
    }
    assert!(tried >= 8, "only {tried} documented commands found");
    for (k, v) in effective(&preset("guard"), 500 * GB) {
        let row = docs.lines().find(|l| l.starts_with(&format!("| `{k}` |"))).unwrap_or_else(|| panic!("{k} is not in the table"));
        assert!(row.contains(&format!("| `{v}` |")) || row.contains("twice `clean_in_use_when_free_below`"), "{k} is {v}: {row}");
    }
}
