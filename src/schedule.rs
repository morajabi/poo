//! A launchd agent or systemd timer wakes poo every 15 minutes to run the
//! `[[schedule]]` entries that are due. Scheduled runs rescan first and clean in
//! standard mode only. Forced and dangerous items need a person.

use crate::catalog::Catalog;
use crate::clean::{self, CleanOptions};
use crate::config::{state_dir, Config, Schedule};
use crate::model::{Report, RiskLevel, Tier};
use crate::ops::Ctx;
use crate::plan::{Admission, Filter, PlanResult};
use crate::scan::ScanOptions;
use crate::util::{bytes, now, parse_bytes};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod systemd;

pub const LABEL: &str = "com.morajabi.poo.scheduler";

/// How often the scheduler wakes poo.
pub const TICK_SECS: i64 = 900;

/// What applies to a guard that does not set these itself. Saved schedules rely on them: to
/// recommend other numbers, write them into the `guard` preset, which only new guards get, and
/// leave these alone.
///
/// 5 and 10 GB: stopping where it starts would have the next build bring it back in minutes.
const CLEAN_IN_USE_WHEN_FREE_BELOW: &str = "5G";
const WAIT_IF_NOTHING_TO_CLEAN: &str = "1h";
const SKIP_WAIT_IF_FREE_DROPS_BY: &str = "1G";
const NOTIFY_MIN_FREED: &str = "100M";
/// `clean_in_use_when_free_below` for a guard that leaves things in use alone, however full the disk is.
const NEVER: &str = "never";

/// Every setting of a schedule and what it does, in the order `poo schedule show` lists them.
pub const KEYS: &[(&str, &str)] = &[
    ("plan", "What it may clean: quick, stale, deep, emergency or a plan from a mod."),
    ("every", "How often: 15m, 6h, 1d, 7d."),
    ("at", "Time of day for daily and weekly runs, like 03:30."),
    ("when_free_below", "Only run when less than this is free (5G or 10%). This makes it a low-disk guard."),
    ("target_free", "Clean what nothing is using, but only until this much is free."),
    ("clean_in_use_when_free_below", "If less than this is free after cleaning what nothing is using, also clean things in use, least regret first. `never` leaves them alone, however full the disk is."),
    ("clean_in_use_until_free", "Stop cleaning things in use once this much is free. Not set: twice clean_in_use_when_free_below."),
    ("wait_if_nothing_to_clean", "If the disk is still low and there is nothing more it may clean, wait this long before the next try (15m: no extra wait)."),
    ("skip_wait_if_free_drops_by", "Do not sit out wait_if_nothing_to_clean if free space has dropped by this much since the last run."),
    ("notify_min_freed", "Only notify if a run freed at least this much (0: any amount). Cleaning things in use always notifies."),
    ("max_bytes", "Clean at most this much per run."),
    ("buckets", "Only these buckets, separated by commas."),
    ("exclude_buckets", "Never these buckets."),
    ("tags", "Only rules with one of these tags."),
    ("exclude_tags", "Never rules with one of these tags."),
    ("notify", "Send notifications about what it cleaned: true or false."),
    ("enabled", "Whether it runs on its own: true or false."),
];

/// The settings that only mean something with `when_free_below`.
const GUARD_KEYS: [&str; 4] = ["clean_in_use_when_free_below", "clean_in_use_until_free", "wait_if_nothing_to_clean", "skip_wait_if_free_drops_by"];

/// Changes settings from `key=value` words, for the CLI and MCP alike; the rest stay as they
/// are. `default` (or `none`, where that is clear) goes back to not set.
pub fn set(s: &mut Schedule, assignments: &[String]) -> Result<()> {
    let mut t = toml::Table::try_from(&*s)?;
    for a in assignments {
        let (k, v) = a.split_once('=').map(|(k, v)| (k.trim(), v.trim())).ok_or_else(|| anyhow!("expected key=value, got `{}`", a))?;
        if !KEYS.iter().any(|(x, _)| *x == k) {
            bail!("unknown schedule setting `{}`; settings: {}", k, KEYS.iter().map(|(x, _)| *x).collect::<Vec<_>>().join(", "));
        }
        let word = v.to_ascii_lowercase();
        let unset = match k {
            // Said of cleaning things in use, `none` and `off` mean never, not the default.
            "clean_in_use_when_free_below" => word == "default",
            "wait_if_nothing_to_clean" | "skip_wait_if_free_drops_by" | "notify_min_freed" if word == "none" => bail!("{}={}: say `default` to go back to {}", k, v, default_of(k).unwrap_or("not set")),
            _ => matches!(word.as_str(), "default" | "none" | ""),
        };
        if unset {
            if matches!(k, "plan" | "every") {
                bail!("a schedule needs `{}`", k);
            }
            t.remove(k);
            continue;
        }
        let list = |v: &str| toml::Value::Array(v.split(',').map(str::trim).filter(|x| !x.is_empty()).map(|x| x.into()).collect());
        let value = match k {
            "buckets" | "exclude_buckets" | "tags" | "exclude_tags" => list(v),
            "enabled" | "notify" => match word.as_str() {
                "true" | "on" | "yes" => true.into(),
                "false" | "off" | "no" => false.into(),
                _ => bail!("{} is true or false, not `{}`", k, v),
            },
            "clean_in_use_when_free_below" if matches!(word.as_str(), "never" | "none" | "off" | "no" | "false" | "0") => NEVER.into(),
            _ => v.into(),
        };
        t.insert(k.into(), value);
    }
    *s = t.try_into()?;
    Ok(())
}

/// What applies when a guard does not set this one.
fn default_of(key: &str) -> Option<&'static str> {
    match key {
        "clean_in_use_when_free_below" => Some(CLEAN_IN_USE_WHEN_FREE_BELOW),
        "wait_if_nothing_to_clean" => Some(WAIT_IF_NOTHING_TO_CLEAN),
        "skip_wait_if_free_drops_by" => Some(SKIP_WAIT_IF_FREE_DROPS_BY),
        "notify_min_freed" => Some(NOTIFY_MIN_FREED),
        _ => None,
    }
}

/// What a guard goes by on a disk of this size, set or not. Empty for schedules that are not
/// guards. A trigger or target below `clean_in_use_when_free_below` counts instead of it.
pub fn effective(s: &Schedule, total: u64) -> std::collections::BTreeMap<&'static str, String> {
    let mut out = std::collections::BTreeMap::new();
    let Some(trigger) = &s.when_free_below else { return out };
    let size = |v: &str| parse_amount(v, total).unwrap_or(u64::MAX);
    let least = |vs: &[Option<&String>]| vs.iter().flatten().min_by_key(|v| size(v)).map(|v| v.to_string()).unwrap_or_default();
    let or = |v: &Option<String>, k: &str| v.clone().or(default_of(k).map(String::from)).unwrap_or_default();
    let mut below = or(&s.clean_in_use_when_free_below, "clean_in_use_when_free_below");
    if below != NEVER {
        below = least(&[Some(&below), Some(trigger), s.target_free.as_ref()]);
        let until = s.clean_in_use_until_free.clone().filter(|u| size(u) >= size(&below)).unwrap_or_else(|| twice(&below));
        out.insert("clean_in_use_until_free", least(&[Some(&until), s.target_free.as_ref()]));
    }
    out.insert("clean_in_use_when_free_below", below);
    for k in ["wait_if_nothing_to_clean", "skip_wait_if_free_drops_by", "notify_min_freed"] {
        out.insert(k, or(match k { "wait_if_nothing_to_clean" => &s.wait_if_nothing_to_clean, "skip_wait_if_free_drops_by" => &s.skip_wait_if_free_drops_by, _ => &s.notify_min_freed }, k));
    }
    out
}

/// "5G" as "10G", "2.5%" as "5%".
fn twice(v: &str) -> String {
    let at = v.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(v.len());
    v[..at].parse::<f64>().map_or_else(|_| v.to_string(), |n| format!("{}{}", n * 2.0, v[at..].trim()))
}

/// What a schedule does, in plain words, with the numbers it goes by now.
pub fn describe(s: &Schedule, auto: Tier, total: u64) -> String {
    let what = match auto {
        Tier::Junk => "junk",
        Tier::Cold => "junk and what is unused",
        Tier::Warm => "what nothing is using, then things in use,",
        _ => "what nothing is using",
    };
    let max = s.max_bytes.as_ref().map(|m| format!(" At most {} per run.", m)).unwrap_or_default();
    let Some(below) = &s.when_free_below else {
        let at = s.at.as_ref().map(|a| format!(" at {}", a)).unwrap_or_default();
        return format!("Every {}{}: runs plan `{}`, and goes no further than {}.{}", s.every, at, s.plan, what.trim_end_matches(','), max);
    };
    let e = effective(s, total);
    let mut out = format!("Every {}, if less than {} is free: cleans {}", s.every, below, what);
    out += &s.target_free.as_ref().map_or(" as far as the plan goes.".to_string(), |t| format!(" until {} is free.", t));
    if auto != Tier::Warm {
        out += &match e.get("clean_in_use_until_free") {
            Some(until) => format!(" If less than {} is free even then: also cleans things in use, least regret first, until {} is free.", e["clean_in_use_when_free_below"], until),
            None => " Never cleans things in use, however full the disk is.".into(),
        };
    }
    out += &max;
    out + &format!(" When there is nothing more it may clean, it looks again after {} or once another {} is gone.", e["wait_if_nothing_to_clean"], e["skip_wait_if_free_drops_by"])
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunRecord {
    pub at: i64,
    pub status: String,
    pub freed_bytes: u64,
    pub cleaned: usize,
    pub skipped: usize,
    pub failed: usize,
    pub free_after: u64,
    #[serde(default)]
    pub message: String,
    /// A guard cleaned all it may and free space is still below its trigger.
    #[serde(default)]
    pub still_low: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScheduleState {
    #[serde(default)]
    pub last_run: BTreeMap<String, RunRecord>,
    #[serde(default)]
    pub last_tick: i64,
    /// When the scheduler first saw each enabled schedule that has not run yet, so a schedule
    /// with `at` runs at the first HH:MM after it was added, even if that tick came late.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub first_seen: BTreeMap<String, i64>,
}

fn state_path() -> PathBuf {
    state_dir().join("schedules.json")
}

pub fn load_state() -> ScheduleState {
    std::fs::read(state_path()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
}

fn save_state(s: &ScheduleState) {
    let p = state_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = crate::util::replace_file(&p, serde_json::to_vec_pretty(s).unwrap_or_default());
}

/// Changes the saved state as it is now. A run can take many minutes, and the scheduler, the
/// app and the CLI all save here: a copy loaded before a run would undo what they saved.
fn update_state(change: impl FnOnce(&mut ScheduleState)) -> ScheduleState {
    let mut state = load_state();
    change(&mut state);
    save_state(&state);
    state
}

pub fn parse_every(s: &str) -> Result<i64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic()).ok_or_else(|| anyhow!("`{}`: use 30m, 6h, 1d or 7d", s))?);
    let n: i64 = num.trim().parse().map_err(|_| anyhow!("`{}`: use 30m, 6h, 1d or 7d", s))?;
    let secs = match unit {
        "m" | "min" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        "w" => n * 7 * 86400,
        _ => bail!("`{}`: use 30m, 6h, 1d or 7d", s),
    };
    if secs < 15 * 60 {
        bail!("schedules run at most every 15 minutes");
    }
    Ok(secs)
}

/// "50G" or "15%" of the disk, in bytes.
pub fn parse_amount(s: &str, disk_total: u64) -> Result<u64> {
    let t = s.trim();
    if let Some(p) = t.strip_suffix('%') {
        let pct: f64 = p.trim().parse().map_err(|_| anyhow!("bad percentage `{}`", s))?;
        return Ok((disk_total as f64 * pct / 100.0) as u64);
    }
    parse_bytes(t).ok_or_else(|| anyhow!("bad size `{}`", s))
}

fn parse_at(s: &str) -> Result<(i64, i64)> {
    let (h, m) = s.split_once(':').ok_or_else(|| anyhow!("`{}`: use HH:MM", s))?;
    let h: i64 = h.parse().map_err(|_| anyhow!("`{}`: use HH:MM", s))?;
    let m: i64 = m.parse().map_err(|_| anyhow!("`{}`: use HH:MM", s))?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        bail!("`{}`: use HH:MM", s);
    }
    Ok((h, m))
}

/// Unix time of HH:MM local time, `days` after the local day of `t`.
fn local_at(t: i64, days: i64, h: i64, m: i64) -> i64 {
    let mut tm = crate::util::local_tm(t);
    tm.tm_mday += days as i32;
    tm.tm_hour = h as i32;
    tm.tm_min = m as i32;
    tm.tm_sec = 0;
    // Let mktime work out daylight saving for the new day.
    tm.tm_isdst = -1;
    crate::util::mktime(&mut tm)
}

/// The first HH:MM at or after `t`.
fn slot_from(t: i64, h: i64, m: i64) -> i64 {
    let s = local_at(t, 0, h, m);
    if s >= t {
        s
    } else {
        local_at(t, 1, h, m)
    }
}

/// The last HH:MM at or before `t`.
fn slot_before(t: i64, h: i64, m: i64) -> i64 {
    let s = local_at(t, 0, h, m);
    if s <= t {
        s
    } else {
        local_at(t, -1, h, m)
    }
}

pub fn validate(s: &Schedule, cat: &Catalog) -> Result<()> {
    if s.id.is_empty() || !s.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("schedule ids use letters, digits, - and _");
    }
    if cat.plan(&s.plan).is_none() {
        bail!("unknown plan `{}`; plans: {}", s.plan, cat.plans.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", "));
    }
    parse_every(&s.every)?;
    if let Some(a) = &s.at {
        parse_at(a)?;
    }
    // Percentages count from this disk, so a size and a percentage can be compared.
    let total = crate::fsutil::disk_info(&crate::util::home()).total;
    let amount = |k: &str, v: &str| -> Result<u64> {
        // A bare 20 would be read as 20 bytes, which nobody means.
        if v != "0" && v.parse::<f64>().is_ok() {
            bail!("{}: `{}` needs a unit, like {}G or {}%", k, v, v, v);
        }
        parse_amount(v, total).map_err(|e| anyhow!("{}: {}", k, e))
    };
    if s.notify_min_freed.as_ref().is_some_and(|v| v.ends_with('%')) {
        bail!("notify_min_freed is a size like 100M, not a percentage");
    }
    let (Some(trigger), below) = (&s.when_free_below, s.clean_in_use_when_free_below.as_deref().filter(|b| *b != NEVER)) else {
        let set = [&s.clean_in_use_when_free_below, &s.clean_in_use_until_free, &s.wait_if_nothing_to_clean, &s.skip_wait_if_free_drops_by];
        if let Some((k, _)) = GUARD_KEYS.iter().zip(set).find(|(_, v)| v.is_some()) {
            bail!("{} only works with when_free_below, which makes a schedule a low-disk guard", k);
        }
        for (k, v) in [("target_free", &s.target_free), ("max_bytes", &s.max_bytes), ("notify_min_freed", &s.notify_min_freed)] {
            v.as_ref().map(|v| amount(k, v)).transpose()?;
        }
        return Ok(());
    };
    let trigger_bytes = amount("when_free_below", trigger)?;
    for (k, v) in [("max_bytes", &s.max_bytes), ("skip_wait_if_free_drops_by", &s.skip_wait_if_free_drops_by), ("notify_min_freed", &s.notify_min_freed)] {
        v.as_ref().map(|v| amount(k, v)).transpose()?;
    }
    if let Some(t) = &s.target_free {
        if amount("target_free", t)? < trigger_bytes {
            bail!("target_free ({}) must be at least when_free_below ({})", t, trigger);
        }
    }
    if let Some(b) = below {
        amount("clean_in_use_when_free_below", b)?;
    }
    if let (Some(until), true) = (&s.clean_in_use_until_free, s.clean_in_use_when_free_below.as_deref() != Some(NEVER)) {
        let below = below.unwrap_or(CLEAN_IN_USE_WHEN_FREE_BELOW);
        if amount("clean_in_use_until_free", until)? < amount("clean_in_use_when_free_below", below)?.min(trigger_bytes) {
            bail!("clean_in_use_until_free ({}) must be at least clean_in_use_when_free_below ({})", until, below);
        }
    }
    if let Some(v) = &s.wait_if_nothing_to_clean {
        parse_every(v).map_err(|e| anyhow!("wait_if_nothing_to_clean: {}", e))?;
    }
    Ok(())
}

/// When a schedule is due (unix time); a tick at or after it runs the schedule. `last` is its
/// last recorded run and `since` when the scheduler first saw it (for one that never ran).
///
/// A schedule with `at` is due at the first HH:MM after its last run's slot plus `every`.
/// The scheduler only wakes every 15 minutes and not at all while the Mac sleeps, so the
/// slot stays due until a tick catches it: 03:30 runs at the 03:33 tick, or on wake.
pub fn due_at(s: &Schedule, last: Option<i64>, since: i64, now: i64) -> i64 {
    let every = parse_every(&s.every).unwrap_or(86400);
    let Some((h, m)) = s.at.as_deref().and_then(|a| parse_at(a).ok()) else {
        return last.map_or(now, |l| l + every);
    };
    let from = match last {
        // Counted from the slot the last run served, so a late run (the Mac slept through
        // 03:30 and ran at 09:00) does not push the next night out. The hour of slack keeps
        // a daylight saving change from skipping a day.
        Some(l) => slot_before(l, h, m) + every - 3600,
        None => since,
    };
    slot_from(from, h, m)
}

/// When a schedule runs next, for display: when it is due, but never before the
/// scheduler's next wake. Overdue schedules run at that wake.
pub fn next_run(s: &Schedule, state: &ScheduleState) -> i64 {
    let t = now();
    let last = state.last_run.get(&s.id).map(|r| r.at);
    let since = state.first_seen.get(&s.id).copied().unwrap_or(t);
    let next_tick = if (1..=t).contains(&state.last_tick) { state.last_tick + TICK_SECS } else { t };
    due_at(s, last, since, t).max(next_tick).max(resting(s, state.last_run.get(&s.id)).unwrap_or(t)).max(t)
}

/// Until when a guard rests after a run that left it below its trigger with nothing more it
/// may clean. None when it should look now: space is very low, or has dropped since.
pub fn rests_until(s: &Schedule, last: Option<&RunRecord>, disk: &crate::model::DiskInfo) -> Option<i64> {
    let last = last.filter(|r| r.still_low)?;
    let e = effective(s, disk.total);
    let below = in_use_limits(s, disk).ok()?.map_or(0, |l| l.0);
    let drop = parse_amount(e.get("skip_wait_if_free_drops_by")?, disk.total).ok()?;
    let urgent = disk.free < below || disk.free.saturating_add(drop) <= last.free_after;
    (!urgent).then_some(last.at + parse_every(e.get("wait_if_nothing_to_clean")?).ok()?)
}

/// The earliest the app may run a guard again, by its own `every` and `wait_if_nothing_to_clean`.
pub fn not_before(s: &Schedule, last: Option<&RunRecord>) -> i64 {
    let t = now();
    last.map_or(t, |l| due_at(s, Some(l.at), t, t)).max(resting(s, last).unwrap_or(0))
}

/// `rests_until` with the space free now.
pub fn resting(s: &Schedule, last: Option<&RunRecord>) -> Option<i64> {
    last.filter(|r| r.still_low)?;
    rests_until(s, last, &crate::fsutil::disk_info(&crate::util::home())).filter(|&u| u > now())
}

/// The notification after a run, if it is worth one. `prev` is the run before it: a guard that
/// stays below its trigger says so once, not every time.
pub fn notice(s: &Schedule, prev: Option<&RunRecord>, rec: &RunRecord) -> Option<String> {
    let took = rec.message.contains(TOOK_IN_USE);
    let from = s.notify_min_freed.as_deref().or(s.when_free_below.as_ref().map(|_| NOTIFY_MIN_FREED));
    let least = if took { 0 } else { from.and_then(parse_bytes).unwrap_or(0) }.max(1);
    let freed = rec.freed_bytes >= least;
    let newly_low = rec.still_low && !prev.is_some_and(|p| p.still_low && rec.at - p.at < 86_400);
    if rec.status != "ran" || !(freed || newly_low) {
        return None;
    }
    let mut text = if freed { format!("{} freed {}. ", s.id, bytes(rec.freed_bytes)) } else { String::new() };
    text += &format!("{} free now.", bytes(rec.free_after));
    if took {
        text += " Space was still very low, so it also cleaned things you use.";
    } else if newly_low {
        text += &format!(" That is still below {}: the rest is in use or needs your OK, so it stays.", s.when_free_below.as_deref().unwrap_or_default());
    }
    Some(text)
}

/// Whether a run's record replaces the stored one. Busy runs keep the last real run so the
/// schedule tries again on the next tick; a not-needed check does not count as a run, but
/// it does replace an old error, which would otherwise show as the schedule's state forever.
pub fn records(prev: Option<&RunRecord>, rec: &RunRecord) -> bool {
    match rec.status.as_str() {
        "busy" => false,
        "not-needed" => prev.is_none_or(|p| p.status == "error"),
        _ => true,
    }
}

pub fn presets() -> Vec<(&'static str, &'static str, Schedule)> {
    let mk = |id: &str, plan: &str, every: &str, at: Option<&str>, below: Option<&str>, target: Option<&str>| Schedule {
        plan: plan.into(),
        every: every.into(),
        at: at.map(String::from),
        when_free_below: below.map(String::from),
        target_free: target.map(String::from),
        ..Schedule::new(id)
    };
    vec![
        ("nightly", "Every night at 03:30, clean everything nothing is using (plan `stale`).", mk("nightly", "stale", "1d", Some("03:30"), None, None)),
        ("quick", "Every 6 hours, clean junk only: logs, temp, crash reports.", mk("quick", "quick", "6h", None, None, None)),
        ("guard", "Low-disk guard: every 15 minutes, if free space drops below 5 GB, clean what is not in use until 20 GB are free. If less than 5 GB is free even then, also clean items in use, least regret first, only until 10 GB are free. Never removes items marked check first or kept. Every number can be changed: `poo schedule show guard`.", mk("guard", "emergency", "15m", None, Some("5G"), Some("20G"))),
        ("weekly", "Every Sunday-ish, a weekly `stale` run for machines that sleep at night.", mk("weekly", "stale", "7d", Some("12:00"), None, None)),
    ]
}

#[cfg(not(target_os = "linux"))]
fn plist_path() -> PathBuf {
    crate::util::home().join("Library/LaunchAgents").join(format!("{}.plist", LABEL))
}

fn uid() -> u32 {
    #[cfg(unix)]
    return unsafe { libc::getuid() };
    // launchd is macOS only; nothing asks for it on Windows.
    #[cfg(windows)]
    0
}

pub fn agent_installed() -> bool {
    #[cfg(target_os = "linux")]
    return systemd::installed();
    #[cfg(not(target_os = "linux"))]
    plist_path().symlink_metadata().is_ok()
}

pub fn agent_loaded() -> bool {
    #[cfg(target_os = "linux")]
    return systemd::loaded();
    #[cfg(not(target_os = "linux"))]
    { cfg!(target_os = "macos") && crate::util::run_capture(&["launchctl", "print", &format!("gui/{}/{}", uid(), LABEL)], 5).is_some() }
}

pub fn can_install() -> bool {
    #[cfg(target_os = "linux")]
    return systemd::available();
    #[cfg(not(target_os = "linux"))]
    cfg!(target_os = "macos")
}

/// A loaded job can outlive its executable. Keep the raw flag for clients,
/// but require evidence of a recent tick to say "running".
pub struct AgentStatus {
    pub installed: bool,
    pub loaded: bool,
    pub problem: Option<&'static str>,
    pub waiting: bool,
}

impl AgentStatus {
    pub fn needs_attention(&self, cfg: &Config) -> bool {
        cfg.schedule.iter().any(|s| s.enabled) && (!self.installed || self.problem.is_some() && !self.waiting)
    }

    pub fn advice(&self) -> &'static str {
        if self.loaded && !self.installed {
            MISSING_FILES_ADVICE
        } else if self.problem == Some(OTHER_CONFIG) {
            "Check your POO_* and XDG_* settings. Run `poo schedule install` only if you intend to replace the other config's scheduler"
        } else if self.waiting {
            "If there is still no check after 15 minutes, run `poo schedule install`"
        } else {
            "Run `poo schedule install`"
        }
    }
}

const NO_TICK: &str = "no check recorded yet";
const OTHER_CONFIG: &str = "the scheduler belongs to another poo config";
const MISSING_FILES: &str = "loaded, but the scheduler files are missing";
// With no file we cannot verify the owner. launchctl print is intended for
// people and its output is not a stable interface for proving ownership.
#[cfg(not(target_os = "linux"))]
const MISSING_FILES_ADVICE: &str = "Inspect `launchctl print gui/$(id -u)/com.morajabi.poo.scheduler`. Only if it is your poo job, run `launchctl bootout gui/$(id -u)/com.morajabi.poo.scheduler` to stop it. To restore it, run `poo schedule install`";
#[cfg(target_os = "linux")]
const MISSING_FILES_ADVICE: &str = "Inspect `systemctl --user status com.morajabi.poo.scheduler.timer`. Only if it is your poo timer, run `systemctl --user stop com.morajabi.poo.scheduler.timer` to stop it. To restore it, run `poo schedule install`";

pub fn agent_status(state: &ScheduleState) -> AgentStatus {
    let installed = agent_installed();
    let loaded = agent_loaded();
    let problem = match (installed, loaded) {
        (false, false) => None,
        (false, true) => Some(MISSING_FILES),
        (true, false) => Some("installed, not loaded"),
        (true, true) => agent_problem(state),
    };
    // Installation returns before the first tick. Give a healthy, newly
    // installed job one interval to check in before the app raises a warning.
    #[cfg(target_os = "linux")]
    let path = systemd::unit("timer");
    #[cfg(not(target_os = "linux"))]
    let path = plist_path();
    let waiting = problem == Some(NO_TICK) && crate::fsutil::mtime(&path).is_some_and(|t| (0..TICK_SECS).contains(&now().saturating_sub(t)));
    AgentStatus { installed, loaded, problem, waiting }
}

#[cfg(not(target_os = "linux"))]
struct LaunchAgent {
    bytes: Vec<u8>,
    program: PathBuf,
    same_config: bool,
}

/// Only replace or remove a recognizable poo job. Keep its exact bytes (including
/// binary plists) in case launchd rejects the replacement.
#[cfg(not(target_os = "linux"))]
fn launchd_agent() -> Result<Option<LaunchAgent>, &'static str> {
    let path = plist_path();
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot inspect the launch agent"),
        Ok(md) if !md.is_file() => return Err("the launch agent is not a regular file"),
        _ => {}
    }
    let bytes = std::fs::read(path).map_err(|_| "cannot read the launch agent")?;
    let plist = plist::Value::from_reader(std::io::Cursor::new(&bytes)).map_err(|_| "invalid launch agent")?;
    let dict = plist.as_dictionary().ok_or("invalid launch agent")?;
    if dict.get("Label").and_then(|v| v.as_string()) != Some(LABEL) {
        return Err("the launch agent has the wrong label");
    }
    let args = dict.get("ProgramArguments").and_then(|a| a.as_array()).ok_or("the launch agent has no program")?;
    if args.len() != 3 || args[1].as_string() != Some("schedule") || args[2].as_string() != Some("tick") {
        return Err("the launch agent does not run schedule tick");
    }
    let arg = args[0].as_string().ok_or("the launch agent has no program")?;
    // launchd uses Program in preference to ProgramArguments[0].
    if dict.get("Program").is_some_and(|p| p.as_string() != Some(arg)) || dict.contains_key("BundleProgram") {
        return Err("the launch agent runs another program");
    }
    let program = PathBuf::from(arg);
    let ours = program.ends_with("poo") || crate::util::poo_bin().is_ok_and(|bin| bin == program);
    if !program.is_absolute() || !ours {
        return Err("the launch agent does not run poo");
    }
    let env = dict.get("EnvironmentVariables").and_then(|v| v.as_dictionary());
    let same_home = env.and_then(|e| e.get("HOME")).is_none_or(|v| v.as_string() == crate::util::home().to_str());
    let vars: Vec<_> = HOME_VARS.iter().filter_map(|&key| Some((key, env?.get(key)?.as_string()?.to_owned()))).collect();
    Ok(Some(LaunchAgent { bytes, program, same_config: same_home && vars == home_vars() }))
}

#[cfg(not(target_os = "linux"))]
fn launchd_program() -> Result<PathBuf, &'static str> {
    let agent = launchd_agent()?.ok_or("missing launch agent")?;
    if !agent.same_config {
        return Err(OTHER_CONFIG);
    }
    Ok(agent.program)
}

fn agent_problem(state: &ScheduleState) -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    let program = systemd::program();
    #[cfg(not(target_os = "linux"))]
    let program = launchd_program();
    let program = match program {
        Ok(p) => p,
        Err(e) => return Some(e),
    };
    let Ok(md) = std::fs::metadata(program) else { return Some("its program is gone") };
    if !md.is_file() {
        return Some("its program is not a file");
    }
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o111 == 0 {
        return Some("its program is not executable");
    }
    // Allow sleep and a long scan. A future timestamp does not prove a recent tick.
    if state.last_tick == 0 {
        return Some(NO_TICK);
    }
    (!(0..=86_400).contains(&now().saturating_sub(state.last_tick))).then_some("no check in the last day")
}

const HOME_VARS: [&str; 5] = ["POO_HOME", "POO_CONFIG_DIR", "POO_STATE_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME"];

/// The variables that pick which config and state a poo run uses.
fn home_vars() -> Vec<(&'static str, String)> {
    HOME_VARS.iter().filter_map(|&key| {
        let value = std::env::var(key).ok()?;
        // config_dir and state_dir join an empty override to this working
        // directory too. The scheduler usually starts in a different one.
        let path = std::path::absolute(if value.is_empty() { "." } else { &value })
            .ok().and_then(|p| p.into_os_string().into_string().ok());
        Some((key, path.unwrap_or(value)))
    }).collect()
}

/// There is one scheduler agent per user. A run with another config (a test sandbox under
/// POO_HOME, say) must not replace or remove the agent the real config installed, nor
/// install one that would clean the real disk on a throwaway config.
fn agent_conflict(installing: bool) -> Option<String> {
    let ours = home_vars();
    if agent_installed() {
        #[cfg(target_os = "linux")]
        let same = systemd::same_config();
        #[cfg(not(target_os = "linux"))]
        let same = matches!(launchd_agent(), Ok(Some(agent)) if agent.same_config);
        if !same {
            return Some("the scheduler belongs to another config or could not be verified. Check it before running `poo schedule install`".into());
        }
    }
    let tmp = std::env::temp_dir();
    let throwaway = installing && ours.iter().any(|(_, v)| {
        let p = std::path::Path::new(v);
        p.starts_with(&tmp) || p.starts_with("/tmp") || p.starts_with("/private/tmp") || p.starts_with("/private/var/folders")
    });
    throwaway.then(|| "config lives in a temporary folder. Scheduler unchanged".into())
}

pub const NO_SCHEDULER: &str = "No launchd or systemd user manager is available. Schedules are saved. Run `poo schedule tick` every 15 minutes from cron with the same POO_* and XDG_* settings.";

pub fn install_agent() -> Result<PathBuf> {
    if crate::clean::read_only() {
        bail!("POO_READ_ONLY set. Scheduler unchanged");
    }
    if !can_install() {
        bail!("{}", NO_SCHEDULER);
    }
    if HOME_VARS.iter().any(|key| matches!(std::env::var(key), Err(std::env::VarError::NotUnicode(_))))
        || home_vars().iter().any(|(_, path)| !std::path::Path::new(path).is_absolute())
    {
        bail!("the scheduler needs absolute UTF-8 paths for config and state");
    }
    let bin = crate::util::poo_bin()?;
    #[cfg(target_os = "linux")]
    return systemd::install(&bin);
    #[cfg(not(target_os = "linux"))]
    install_launchd(&bin)
}

#[cfg(not(target_os = "linux"))]
fn bootout_launchd() -> Result<bool> {
    let out = std::process::Command::new("launchctl").args(["bootout", &format!("gui/{}/{}", uid(), LABEL)]).output()?;
    // An absent job (ESRCH) needs no rollback. A permission or manager
    // failure can break both bootout and print, even for a running job.
    if !out.status.success() && (out.status.code() != Some(libc::ESRCH) || agent_loaded()) {
        bail!("launchctl bootout failed ({}). {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.status.success())
}

#[cfg(not(target_os = "linux"))]
fn install_launchd(bin: &std::path::Path) -> Result<PathBuf> {
    let previous = launchd_agent().map_err(anyhow::Error::msg)?;
    if previous.is_none() && agent_loaded() {
        bail!("{MISSING_FILES}. {MISSING_FILES_ADVICE}");
    }
    let log = std::path::absolute(state_dir().join("scheduler.log"))?;
    std::fs::create_dir_all(state_dir())?;
    let path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", path);
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut env = format!("<key>PATH</key><string>{}</string><key>HOME</key><string>{}</string>", esc(&path), esc(&crate::util::home().to_string_lossy()));
    for (var, v) in home_vars() {
        env.push_str(&format!("<key>{}</key><string>{}</string>", var, esc(&v)));
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key><array><string>{bin}</string><string>schedule</string><string>tick</string></array>
  <key>StartInterval</key><integer>900</integer>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>10</integer>
  <key>EnvironmentVariables</key><dict>{env}</dict>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        label = LABEL,
        bin = esc(&bin.to_string_lossy()),
        env = env,
        log = esc(&log.to_string_lossy()),
    );
    let p = plist_path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    let domain = format!("gui/{}", uid());
    let bootstrap = || -> Result<()> {
        let out = std::process::Command::new("launchctl").args(["bootstrap", &domain, &p.to_string_lossy()]).output()?;
        if !out.status.success() {
            bail!("launchctl bootstrap failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    let was_loaded = previous.is_some() && bootout_launchd()?;
    let error = match crate::util::replace_file(&p, plist) {
        Err(e) => e.into(),
        Ok(()) => {
            let Err(e) = bootstrap() else { return Ok(p) };
            let restore = match previous {
                Some(old) => crate::util::replace_file(&p, old.bytes),
                None => std::fs::remove_file(&p),
            };
            restore.with_context(|| format!("{e}. Could not restore the previous launch agent file"))?;
            e
        }
    };
    if was_loaded {
        bootstrap().with_context(|| format!("{error}. Could not reload the previous launch agent"))?;
    }
    Err(error)
}

pub fn uninstall_agent() -> Result<Option<String>> {
    if crate::clean::read_only() {
        bail!("POO_READ_ONLY set. Scheduler unchanged");
    }
    #[cfg(target_os = "linux")]
    return systemd::uninstall();
    #[cfg(not(target_os = "linux"))]
    {
        if cfg!(target_os = "macos") {
            if launchd_agent().map_err(anyhow::Error::msg)?.is_some() {
                bootout_launchd()?;
                std::fs::remove_file(plist_path())?;
            } else if agent_loaded() {
                bail!("{MISSING_FILES}. {MISSING_FILES_ADVICE}");
            }
        }
        Ok(None)
    }
}

pub fn active_note(path: &std::path::Path) -> String {
    let note = if cfg!(target_os = "linux") { ". To keep the user timer running after logout, see `loginctl enable-linger`." } else { "" };
    format!("scheduler active ({}){}", crate::util::tilde(path), note)
}

/// Keep the scheduler in step with config while at least one schedule is enabled.
pub fn sync_agent(cfg: &Config) -> Result<Option<String>> {
    if crate::clean::read_only() {
        return Ok(Some("POO_READ_ONLY set. Schedules saved to config only".into()));
    }
    if std::env::var_os("POO_NO_LAUNCHD").is_some() {
        return Ok(Some("POO_NO_LAUNCHD set. Scheduler unchanged".into()));
    }
    let any = cfg.schedule.iter().any(|s| s.enabled);
    if any && !can_install() {
        return Ok(Some(NO_SCHEDULER.into()));
    }
    if let Some(why) = agent_conflict(any) {
        return Ok(Some(why));
    }
    if any {
        Ok(Some(active_note(&install_agent()?)))
    } else if agent_installed() {
        Ok(Some(uninstall_agent()?.unwrap_or_else(|| "no enabled schedules. Scheduler removed".into())))
    } else {
        Ok(None)
    }
}

/// Posts a notification as Poo.app when it is installed, so it carries Poo's icon; osascript
/// (shown as Script Editor) only when there is no app to post it.
pub fn notify(title: &str, body: &str) {
    // The app answered (posted, or notifications for Poo are off or got no answer): off is
    // the user's choice in System Settings, not a reason to post as Script Editor instead.
    if app_binary().is_some_and(|app| notify_via_app(&app, title, body)) {
        return;
    }
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        body.replace('\\', "").replace('"', "'"),
        title.replace('"', "'")
    );
    let _ = std::process::Command::new("osascript").args(["-e", &script]).output();
}

/// Poo.app's executable: the app this CLI is bundled in, else one in an Applications folder.
/// Only an app whose Info.plist says it takes `--notify`: an older one would start a second
/// copy of itself instead.
fn app_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let bundled = exe.as_deref().and_then(app_of_bundled_cli);
    let installed = [PathBuf::from("/Applications"), crate::util::home().join("Applications")].map(|d| d.join("Poo.app"));
    bundled.into_iter().chain(installed).find(|app| takes_notify(app)).map(|app| app.join("Contents/MacOS/Poo"))
}

fn takes_notify(app: &std::path::Path) -> bool {
    app.join("Contents/MacOS/Poo").is_file()
        && plist::Value::from_file(app.join("Contents/Info.plist"))
            .ok()
            .and_then(|v| v.as_dictionary()?.get("PooNotifyCommand")?.as_boolean())
            .unwrap_or(false)
}

/// `<X>.app/Contents/Resources/bin/poo` -> `<X>.app`.
fn app_of_bundled_cli(exe: &std::path::Path) -> Option<PathBuf> {
    let app = exe.parent()?.parent()?.parent()?.parent()?;
    (exe.parent()?.ends_with("Contents/Resources/bin") && app.extension().is_some_and(|e| e == "app")).then(|| app.to_path_buf())
}

/// Runs `Poo --notify`, which posts and exits (see app/Sources/Poo/NotifyCommand.swift).
/// False when the app could not run or say what happened, so the caller can fall back.
fn notify_via_app(app: &std::path::Path, title: &str, body: &str) -> bool {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new(app)
        .args(["--notify", title, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return matches!(status.code(), Some(0 | 2 | 3)),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn log_line(line: &str) {
    crate::util::append_log(&state_dir().join("scheduler.log"), line);
}

/// One exclusive runner at a time (scheduler, app and CLI cleans). The holder writes who it
/// is into the lock file, so a clean that has to wait can say what it is waiting for.
pub struct RunLock(#[allow(dead_code)] std::fs::File);

/// Who holds the run lock, as its holder wrote it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    pub actor: String,
    pub since: i64,
}

impl Holder {
    /// "a scheduled clean (guard)", "a clean from an agent"...
    pub fn describe(&self) -> String {
        let (kind, rest) = self.actor.split_once(':').unwrap_or((self.actor.as_str(), ""));
        let what = match kind {
            "schedule" => format!("the scheduled clean `{}`", rest),
            "hook" => format!("the {} agent hook", rest),
            "mcp" => "a clean an agent started".to_string(),
            "tui" => "a clean in poo's terminal UI".to_string(),
            "app" => "a clean in the Poo app".to_string(),
            _ => "another poo clean".to_string(),
        };
        let secs = (now() - self.since).max(0);
        if self.since > 0 && secs >= 5 {
            format!("{} (running for {})", what, crate::util::ago_secs(secs))
        } else {
            what
        }
    }
}

fn run_lock_path() -> PathBuf {
    state_dir().join("run.lock")
}

impl RunLock {
    /// Takes the lock if nobody holds it.
    pub fn try_acquire(actor: &str) -> Option<RunLock> {
        use std::io::{Seek, Write};
        let _ = std::fs::create_dir_all(state_dir());
        let mut f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(run_lock_path()).ok()?;
        if !crate::util::try_lock(&f) {
            return None;
        }
        let h = Holder { pid: std::process::id(), actor: actor.to_string(), since: now() };
        if f.set_len(0).is_ok() && f.rewind().is_ok() {
            let _ = f.write_all(serde_json::to_string(&h).unwrap_or_default().as_bytes());
        }
        Some(RunLock(f))
    }

    /// Waits up to `timeout` for the lock, calling `waiting` with the holder about once a
    /// second. Gives up early when `stop` says so (cancel pressed while waiting).
    pub fn acquire_wait(actor: &str, timeout: std::time::Duration, waiting: &dyn Fn(&Holder), stop: &dyn Fn() -> bool) -> Result<RunLock, Busy> {
        let start = std::time::Instant::now();
        let mut last_note: Option<std::time::Instant> = None;
        loop {
            if let Some(l) = Self::try_acquire(actor) {
                return Ok(l);
            }
            let h = holder().unwrap_or_default();
            if stop() {
                return Err(Busy { holder: h, waited: start.elapsed().as_secs(), cancelled: true });
            }
            if start.elapsed() >= timeout {
                return Err(Busy { holder: h, waited: start.elapsed().as_secs(), cancelled: false });
            }
            if last_note.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
                waiting(&h);
                last_note = Some(std::time::Instant::now());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

/// The holder note is cleared while the lock is still held, so the next reader of run.lock
/// can tell a clean is running without touching the lock itself.
impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

/// Whether a clean holds the run lock now, read without taking it (taking it, even for an
/// instant, could make a scheduled clean find it busy and skip). A note left by a process
/// that has exited does not count.
pub fn clean_running() -> bool {
    holder().is_some_and(|h| h.pid != 0 && h.pid != std::process::id() && crate::util::pid_running(h.pid))
}

/// The current holder of the run lock, if any. Only meaningful while the lock is held.
pub fn holder() -> Option<Holder> {
    let text = std::fs::read_to_string(run_lock_path()).ok()?;
    serde_json::from_str(text.trim()).ok()
}

/// Why a clean could not take the run lock.
#[derive(Debug, Clone)]
pub struct Busy {
    pub holder: Holder,
    pub waited: u64,
    pub cancelled: bool,
}

impl Busy {
    pub fn message(&self) -> String {
        if self.cancelled {
            format!("cancelled while waiting for {} to finish", self.holder.describe())
        } else if self.waited > 0 {
            format!("waited {} for {} to finish; it is still running", crate::util::ago_secs(self.waited as i64), self.holder.describe())
        } else {
            format!("{} is in progress", self.holder.describe())
        }
    }
}

/// The message for a run that found the lock taken and did not wait.
pub fn busy_message() -> String {
    Busy { holder: holder().unwrap_or_default(), waited: 0, cancelled: false }.message()
}

/// Decide before taking the run lock or scanning, including in an approval preview.
pub(crate) fn not_needed(s: &Schedule, disk: &crate::model::DiskInfo) -> Result<Option<String>> {
    let Some(b) = &s.when_free_below else { return Ok(None) };
    Ok((disk.free >= parse_amount(b, disk.total)?).then(|| format!("{} free, at or above {}", bytes(disk.free), b)))
}

/// Free space below which this guard may clean items in use, and at which it stops; none for
/// other schedules and for guards that never do.
fn in_use_limits(s: &Schedule, disk: &crate::model::DiskInfo) -> Result<Option<(u64, u64)>> {
    let e = effective(s, disk.total);
    let Some(until) = e.get("clean_in_use_until_free") else { return Ok(None) };
    Ok(Some((parse_amount(&e["clean_in_use_when_free_below"], disk.total)?, parse_amount(until, disk.total)?)))
}

/// Both approval previews and runs apply the same limits and low-disk escalation. Reads free
/// space from `report.disk`. The tier is how far the clean that follows may go.
pub fn selection(ctx: &Ctx, s: &Schedule, report: &Report) -> Result<(PlanResult, Tier)> {
    let disk = &report.disk;
    let target = match &s.target_free {
        Some(t) => Some(parse_amount(t, disk.total)?.saturating_sub(report.disk.free)),
        None => None,
    };
    let filter = Filter {
        buckets: s.buckets.clone(),
        exclude_buckets: s.exclude_buckets.clone(),
        tags: s.tags.clone(),
        exclude_tags: s.exclude_tags.clone(),
        ..Default::default()
    };
    // Schedules and the guard clean no further than `safety.auto_max_tier`, whatever the plan
    // says: what nothing is using goes first, and items in use stay.
    let auto = ctx.cfg.safety.auto_tier();
    let adm = |t: Tier| Admission { mode: RiskLevel::Standard, max_tier: Some(t), ..Default::default() };
    let mut plan = crate::ops::make_plan(ctx, report, &s.plan, target, &filter, adm(auto))?;
    // Unless the disk is about to fill: builds failing for lack of space cost more than
    // rebuilding caches. The guard then goes on to items in use, least regret first, just far
    // enough that the next build fits. Not up to `target_free`: being a little short must not
    // cost everything in use. Each step adds to the ones before, which stay whole: one plan for all of it
    // could keep unused items and take a big one in use instead.
    if let Some((below, until)) = in_use_limits(s, disk)? {
        let mut done = auto;
        for next in [Tier::Idle, Tier::Warm] {
            let free = disk.free.saturating_add(plan.bytes);
            if free >= below || next.rank() <= done.rank() {
                continue;
            }
            // What a picked worktree takes along is already counted in its size.
            let taken: Vec<PathBuf> = plan.items.iter().filter(|i| i.takes_nested()).map(|i| PathBuf::from(&i.path)).collect();
            let mut rest = report.clone();
            rest.items.retain(|i| i.tier.rank() > done.rank() && !taken.iter().any(|t| std::path::Path::new(&i.path).starts_with(t)));
            let more = crate::ops::make_plan(ctx, &rest, &s.plan, Some(until - free), &filter, adm(next))?;
            plan.bytes += more.bytes;
            plan.count += more.count;
            plan.items.extend(more.items);
            done = next;
        }
    }
    if let Some(m) = &s.max_bytes {
        let cap = parse_amount(m, disk.total)?;
        let mut sum = 0;
        plan.items.retain(|i| {
            if i.total_bytes > cap - sum {
                return false;
            }
            sum += i.total_bytes;
            true
        });
        plan.bytes = sum;
        plan.count = plan.items.len();
    }
    let cap = plan.items.iter().map(|i| i.tier).chain([auto]).max_by_key(|t| t.rank()).unwrap_or(auto);
    Ok((plan, cap))
}

/// Runs one schedule now. `dry_run` previews without deleting. A real run is logged and saved
/// as the schedule's last run here, so it counts whoever started it: the scheduler, the app,
/// the CLI or an agent.
pub fn run(ctx: &Ctx, s: &Schedule, dry_run: bool) -> Result<RunRecord> {
    let dry_run = dry_run || clean::read_only();
    let res = run_now(ctx, s, dry_run);
    if !dry_run {
        record_run(&s.id, &res);
    }
    res
}

/// Logs a real run and saves it as the schedule's last one. A busy schedule did not run.
fn record_run(id: &str, res: &Result<RunRecord>) {
    let rec = match res {
        Ok(rec) if rec.status == "busy" => return,
        Ok(rec) => {
            let note = if rec.status == "ran" && !rec.message.is_empty() { format!("; {}", rec.message) } else { String::new() };
            log_line(&format!("{}: {} freed {} ({} cleaned, {} skipped, {} failed){}", id, rec.status, bytes(rec.freed_bytes), rec.cleaned, rec.skipped, rec.failed, note));
            rec.clone()
        }
        Err(e) => {
            log_line(&format!("{}: failed: {:#}", id, e));
            RunRecord { at: now(), status: "error".into(), message: format!("{:#}", e), ..Default::default() }
        }
    };
    update_state(|state| {
        if records(state.last_run.get(id), &rec) {
            state.last_run.insert(id.to_string(), rec);
            state.first_seen.remove(id);
        }
    });
}

fn run_now(ctx: &Ctx, s: &Schedule, dry_run: bool) -> Result<RunRecord> {
    let disk = crate::fsutil::disk_info(&crate::util::home());
    if let Some(message) = not_needed(s, &disk)? {
        return Ok(RunRecord {
            at: now(),
            status: "not-needed".into(),
            free_after: disk.free,
            message,
            ..Default::default()
        });
    }
    // Not needed is decided without the lock; a busy lock is retried on the next tick.
    let Some(_lock) = RunLock::try_acquire(&format!("schedule:{}", s.id)) else {
        return Ok(RunRecord { at: now(), status: "busy".into(), free_after: disk.free, message: busy_message(), ..Default::default() });
    };
    // Always rescan (from the journal when possible): never act on an old picture of the disk.
    let report = crate::scan::scan_auto_saved(&ctx.cfg, &ctx.cat, &ScanOptions::default())?;
    let (plan, cap) = selection(ctx, s, &report)?;
    let mut opts = CleanOptions::from_config(&ctx.cfg, RiskLevel::Standard, dry_run, &format!("schedule:{}", s.id));
    opts.max_tier = Some(cap);
    // systemd closes a oneshot service's control group on exit. Finish erasing
    // here so a detached graveyard helper would not be cut short.
    #[cfg(target_os = "linux")]
    { opts.background_delete = false; }
    let res = clean::clean(&plan.items, &ctx.cat, &opts);
    // With a maximum per run there can be more to clean, so that one goes on at the next tick.
    let still_low = match (&s.when_free_below, &s.max_bytes) {
        (Some(below), None) => report.disk.free.saturating_add(res.freed_bytes) < parse_amount(below, report.disk.total)?,
        _ => false,
    };
    let message = run_note(ctx, s, &report, &plan, &res, still_low)?;
    let mut report = report;
    if !dry_run {
        crate::ops::forget_cleaned(ctx, &mut report, &res);
    }
    Ok(RunRecord {
        at: now(),
        status: if dry_run { "dry-run".into() } else { "ran".into() },
        freed_bytes: res.freed_bytes,
        cleaned: res.cleaned,
        skipped: res.skipped,
        failed: res.failed,
        free_after: res.disk_free_after,
        message,
        still_low,
    })
}

/// In the message of a run that cleaned items in use. Poo.app looks for "items in use".
const TOOK_IN_USE: &str = "it also cleaned items in use";

/// What a person should know about a run beyond its numbers.
fn run_note(ctx: &Ctx, s: &Schedule, report: &Report, plan: &PlanResult, res: &clean::CleanResult, still_low: bool) -> Result<String> {
    let mut notes: Vec<String> = res.read_only.iter().cloned().collect();
    // From the results, not the plan: the clean checks every item again and can skip it.
    // With `auto_max_tier = "warm"` items in use are part of every run, not worth a note.
    let in_use = |id: &str| plan.items.iter().any(|i| i.id == id && i.tier == Tier::Warm);
    let took = ctx.cfg.safety.auto_tier() != Tier::Warm
        && res.results.iter().any(|r| matches!(r.status.as_str(), "cleaned" | "would-clean") && in_use(&r.id));
    if let (true, Some((below, _))) = (took, in_use_limits(s, &report.disk)?) {
        let what = if res.dry_run { "it would also clean items in use" } else { TOOK_IN_USE };
        notes.push(format!("less than {} free after cleaning what nothing uses, so {}", bytes(below), what));
    } else if let (true, Some(trigger)) = (still_low, &s.when_free_below) {
        notes.push(format!("still below {}; the rest is in use or needs your OK, so it stays", trigger));
    }
    notes.extend(res.snapshot_note.clone());
    Ok(notes.join("; "))
}

/// Run whichever schedules are due at this tick.
pub fn tick() -> Result<Vec<(String, RunRecord)>> {
    let ctx = Ctx::load().context("loading config")?;
    let t = now();
    // Saved before the runs: each one saves its own record when it is done.
    let state = update_state(|state| {
        state.last_tick = t;
        // Only enabled schedules that have not run yet keep a first-seen time.
        let waiting: Vec<&str> = ctx.cfg.schedule.iter().filter(|s| s.enabled && !state.last_run.contains_key(&s.id)).map(|s| s.id.as_str()).collect();
        state.first_seen.retain(|id, _| waiting.contains(&id.as_str()));
        for id in waiting {
            state.first_seen.entry(id.to_string()).or_insert(t);
        }
    });
    let mut done = vec![];
    for s in ctx.cfg.schedule.iter().filter(|s| s.enabled) {
        // Read again: the app may have run this one while the schedule before it was cleaning.
        let prev = load_state().last_run.get(&s.id).or(state.last_run.get(&s.id)).cloned();
        let last = prev.as_ref().map(|r| r.at);
        let since = state.first_seen.get(&s.id).copied().unwrap_or(t);
        if t < due_at(s, last, since, t) || resting(s, prev.as_ref()).is_some() {
            continue;
        }
        match run(&ctx, s, false) {
            Ok(rec) => {
                if rec.status == "busy" {
                    log_line(&format!("{}: {}; trying again next tick", s.id, rec.message));
                }
                if let (true, Some(text)) = (s.notify && ctx.cfg.app.notify_cleans, notice(s, prev.as_ref(), &rec)) {
                    notify("poo", &text);
                }
                done.push((s.id.clone(), rec));
            }
            Err(e) => crate::telemetry::schedule_failed(&s.id, &format!("{:#}", e)),
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn bundled_cli_finds_its_app() {
        assert_eq!(app_of_bundled_cli(Path::new("/Applications/Poo.app/Contents/Resources/bin/poo")), Some(PathBuf::from("/Applications/Poo.app")));
        assert_eq!(app_of_bundled_cli(Path::new("/Users/x/.local/bin/poo")), None);
        assert_eq!(app_of_bundled_cli(Path::new("/opt/Contents/Resources/bin/poo")), None);
    }

    #[test]
    fn app_without_marker_is_not_used() {
        let dir = std::env::temp_dir().join(format!("poo-notify-{}", std::process::id()));
        let app = dir.join("Poo.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/Poo"), "").unwrap();
        let plist = |extra: &str| format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.morajabi.poo</string>{}</dict></plist>", extra);
        std::fs::write(app.join("Contents/Info.plist"), plist("")).unwrap();
        assert!(!takes_notify(&app));
        std::fs::write(app.join("Contents/Info.plist"), plist("<key>PooNotifyCommand</key><true/>")).unwrap();
        assert!(takes_notify(&app));
        let _ = std::fs::remove_dir_all(dir);
    }
}
