//! A launchd agent or systemd timer wakes poo every 15 minutes to run the
//! `[[schedule]]` entries that are due. Scheduled runs rescan first and clean in
//! standard mode only. Forced and dangerous items need a person.

use crate::catalog::Catalog;
use crate::clean::{self, CleanOptions};
use crate::config::{state_dir, Config, Schedule};
use crate::model::{RiskLevel, Tier};
use crate::ops::Ctx;
use crate::plan::Filter;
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunRecord {
    pub at: i64,
    pub status: String,
    pub freed_bytes: u64,
    /// As in `clean::CleanResult::frees`. Older records omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frees: Option<u64>,
    pub cleaned: usize,
    pub skipped: usize,
    pub failed: usize,
    pub free_after: u64,
    #[serde(default)]
    pub message: String,
}

impl RunRecord {
    /// "965 MB", or "at least 336 MB of 965 MB" when APFS clones share the rest.
    pub fn freed(&self) -> String {
        crate::util::freed(self.freed_bytes, self.frees.unwrap_or(self.freed_bytes))
    }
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
    for v in [&s.when_free_below, &s.target_free, &s.max_bytes].into_iter().flatten() {
        parse_amount(v, 1_000_000_000_000)?;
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
    due_at(s, last, since, t).max(next_tick).max(t)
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
        id: id.into(),
        plan: plan.into(),
        every: every.into(),
        at: at.map(String::from),
        when_free_below: below.map(String::from),
        target_free: target.map(String::from),
        max_bytes: None,
        buckets: vec![],
        exclude_buckets: vec![],
        tags: vec![],
        exclude_tags: vec![],
        enabled: true,
        notify: true,
    };
    vec![
        ("nightly", "Every night at 03:30, clean everything nothing is using (plan `stale`).", mk("nightly", "stale", "1d", Some("03:30"), None, None)),
        ("quick", "Every 6 hours, clean junk only: logs, temp, crash reports.", mk("quick", "quick", "6h", None, None, None)),
        ("guard", "Low-disk guard: every 15 minutes, if free space drops below 5 GB, clean what is not in use until 20 GB are free; only if that cannot get it back above 5 GB, also items in use, least regret first. Never removes items marked check first or kept.", mk("guard", "emergency", "15m", None, Some("5G"), Some("20G"))),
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

/// Both approval previews and runs apply the same limits and low-disk escalation.
pub(crate) fn selection(ctx: &Ctx, s: &Schedule, report: &crate::model::Report) -> Result<(crate::plan::PlanResult, Tier, bool)> {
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
    let mut cap = ctx.cfg.safety.auto_tier();
    let adm = |t: Tier| crate::plan::Admission { mode: RiskLevel::Standard, max_tier: Some(t), ..Default::default() };
    let mut plan = crate::ops::make_plan(ctx, report, &s.plan, target, &filter, adm(cap))?;
    // Unless that is not enough: a guard still below its trigger after cleaning everything up
    // to the cap is a disk about to fill, and builds failing for lack of space cost more than
    // rebuilding caches. Then the plan goes on, least regret first, as far as it allows.
    if let (Some(below), true) = (&s.when_free_below, cap.rank() < Tier::Warm.rank()) {
        let threshold = parse_amount(below, disk.total)?;
        // By size, not by the lower bound `frees`: a guess never takes items in use. If clones
        // held the space after all, the next tick sees what is left and decides again.
        if disk.free.saturating_add(plan.bytes) < threshold {
            let wider = crate::ops::make_plan(ctx, report, &s.plan, target, &filter, adm(Tier::Warm))?;
            if wider.bytes > plan.bytes {
                plan = wider;
                cap = Tier::Warm;
            }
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
        plan.frees = plan.items.iter().map(|i| i.frees_total()).sum();
        plan.count = plan.items.len();
    }
    let escalated = plan.items.iter().any(|i| i.tier.rank() > ctx.cfg.safety.auto_tier().rank());
    Ok((plan, cap, escalated))
}

/// Runs one schedule now. `dry_run` previews without deleting.
pub fn run(ctx: &Ctx, s: &Schedule, dry_run: bool) -> Result<RunRecord> {
    let dry_run = dry_run || crate::clean::read_only();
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
    let (plan, cap, escalated) = selection(ctx, s, &report)?;
    let mut opts = CleanOptions::from_config(&ctx.cfg, RiskLevel::Standard, dry_run, &format!("schedule:{}", s.id));
    opts.max_tier = Some(cap);
    // systemd closes a oneshot service's control group on exit. Finish erasing
    // here so a detached graveyard helper would not be cut short.
    #[cfg(target_os = "linux")]
    { opts.background_delete = false; }
    let res = clean::clean(&plan.items, &ctx.cat, &opts);
    let mut report = report;
    if !dry_run {
        crate::ops::forget_cleaned(ctx, &mut report, &res);
    }
    let rec = RunRecord {
        at: now(),
        status: if dry_run { "dry-run".into() } else { "ran".into() },
        freed_bytes: res.freed_bytes,
        frees: Some(res.frees),
        cleaned: res.cleaned,
        skipped: res.skipped,
        failed: res.failed,
        free_after: res.disk_free_after,
        message: res.read_only.clone().or_else(|| res.snapshot_note.clone()).unwrap_or_else(|| {
            if escalated {
                format!("still below {} after cleaning what nothing uses, so it also cleaned items in use", s.when_free_below.as_deref().unwrap_or_default())
            } else {
                String::new()
            }
        }),
    };
    Ok(rec)
}

/// Run whichever schedules are due at this tick.
pub fn tick() -> Result<Vec<(String, RunRecord)>> {
    let ctx = Ctx::load().context("loading config")?;
    let mut state = load_state();
    let t = now();
    state.last_tick = t;
    // Only enabled schedules that have not run yet keep a first-seen time.
    let waiting: Vec<&str> = ctx.cfg.schedule.iter().filter(|s| s.enabled && !state.last_run.contains_key(&s.id)).map(|s| s.id.as_str()).collect();
    state.first_seen.retain(|id, _| waiting.contains(&id.as_str()));
    let mut done = vec![];
    for s in ctx.cfg.schedule.iter().filter(|s| s.enabled) {
        let prev = state.last_run.get(&s.id).cloned();
        let last = prev.as_ref().map(|r| r.at);
        let since = if last.is_none() { *state.first_seen.entry(s.id.clone()).or_insert(t) } else { t };
        if t < due_at(s, last, since, t) {
            continue;
        }
        match run(&ctx, s, false) {
            Ok(rec) if rec.status == "busy" => {
                log_line(&format!("{}: {}; trying again next tick", s.id, rec.message));
                done.push((s.id.clone(), rec));
            }
            Ok(rec) => {
                log_line(&format!("{}: {} freed {} ({} cleaned, {} skipped, {} failed)", s.id, rec.status, rec.freed(), rec.cleaned, rec.skipped, rec.failed));
                if s.notify && ctx.cfg.app.notify_cleans && rec.status == "ran" && rec.freed_bytes > 0 {
                    notify("poo", &format!("{} freed {}. {} free now.", s.id, rec.freed(), bytes(rec.free_after)));
                }
                if records(prev.as_ref(), &rec) {
                    state.last_run.insert(s.id.clone(), rec.clone());
                    state.first_seen.remove(&s.id);
                }
                done.push((s.id.clone(), rec));
            }
            Err(e) => {
                log_line(&format!("{}: failed: {:#}", s.id, e));
                crate::telemetry::schedule_failed(&s.id, &format!("{:#}", e));
                state.last_run.insert(s.id.clone(), RunRecord { at: now(), status: "error".into(), message: format!("{:#}", e), ..Default::default() });
                state.first_seen.remove(&s.id);
            }
        }
    }
    save_state(&state);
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
