//! Cleaning. Every item carries risks; each risk names the mode (standard, force, danger)
//! that may clean it anyway. Under all of that sits a floor no mode, mod or config lifts.

use crate::catalog::Catalog;
use crate::config::state_dir;
use crate::fsutil::read_entries;
use crate::model::{ActionKind, Item, RiskLevel, RuleKind, Tier};
use crate::procs::{self, Proc};
use crate::providers::git;
use crate::util::{expand, home, iso8601, now, run_capture, tilde};
use serde::Serialize;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct CleanOptions {
    pub dry_run: bool,
    /// Move to the Trash instead of deleting (filesystem items only).
    pub trash: bool,
    /// Highest tier allowed (plans and agent autonomy). Risk mode still applies.
    pub max_tier: Option<Tier>,
    /// safe: only risk-free items. in-use: also recent, agent working, dirty worktrees
    /// (stashed first), check-first. dangerous: also running builds, data, protected,
    /// system paths, unreachable commits.
    pub mode: RiskLevel,
    /// Who asked: cli, app, mcp, schedule:<id>.
    pub actor: String,
    pub backup: crate::config::BackupConfig,
    /// Erase moved folders in a detached `poo gc` so the clean returns quickly.
    pub background_delete: bool,
    /// The user's `[safety]` lists, checked again here: the report may predate them.
    pub safety: std::sync::Arc<crate::safety::Safety>,
    /// Nobody picked these items (an agent without the user's approval): check-first
    /// items are refused, as they are for schedules and hooks.
    pub unattended: bool,
    /// `scan.hot_minutes`: a worktree with git activity this recent is in use.
    pub hot_minutes: u64,
    /// Reuse a scan's still-current PR evidence when allowed. Never fetch at clean time.
    pub pr_lookup: bool,
    /// The user's configured roots on external volumes (`safe_configured_roots`).
    pub allowed_roots: Vec<PathBuf>,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            trash: false,
            max_tier: None,
            mode: RiskLevel::Standard,
            actor: "cli".into(),
            backup: Default::default(),
            background_delete: false,
            safety: Default::default(),
            unattended: false,
            hot_minutes: 60,
            pr_lookup: true,
            allowed_roots: vec![],
        }
    }
}

impl CleanOptions {
    /// Options for a caller, with the user's backup settings applied.
    pub fn from_config(cfg: &crate::config::Config, mode: RiskLevel, dry_run: bool, actor: &str) -> Self {
        Self {
            dry_run,
            trash: cfg.backup.use_trash,
            max_tier: Some(Tier::Warm),
            mode,
            actor: actor.into(),
            backup: cfg.backup.clone(),
            background_delete: true,
            safety: std::sync::Arc::new(crate::safety::Safety::new(&cfg.safety)),
            unattended: false,
            hot_minutes: cfg.scan.hot_minutes as u64,
            pr_lookup: cfg.scan.pr_lookup,
            allowed_roots: safe_configured_roots(&cfg.roots),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemResult {
    pub id: String,
    pub path: String,
    pub name: String,
    /// cleaned | skipped | failed | would-clean
    pub status: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Risks accepted for this item (force or danger mode).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// What poo did to keep things recoverable (stash refs, backups, rescue branches).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Set by SIGTERM/SIGINT: finish the item in flight, then stop.
pub static CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Lets a running clean stop between items when the app presses Cancel or you hit ^C.
pub fn install_cancel_handler() {
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanProgress {
    pub event: &'static str,
    pub done: usize,
    pub total: usize,
    pub freed_bytes: u64,
    pub total_bytes: u64,
    pub current: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanResult {
    pub cancelled: bool,
    /// Deleted folders were moved aside; a background `poo gc` erases them.
    pub background_delete: bool,
    /// Of `freed_bytes`, what the background erase is still working through: free space
    /// catches up when it finishes (seconds for most cleans).
    pub erasing_bytes: u64,
    pub dry_run: bool,
    pub mode: RiskLevel,
    pub freed_bytes: u64,
    pub cleaned: usize,
    pub skipped: usize,
    pub failed: usize,
    pub disk_free_before: u64,
    pub disk_free_after: u64,
    pub results: Vec<ItemResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_note: Option<String>,
    /// Set when POO_READ_ONLY forced this run to a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
}

/// Testing and demo aid: with `POO_READ_ONLY=1` every clean, free, schedule run and hook
/// action is a dry run. It only adds safety; nothing turns it off from config or a mod.
pub fn read_only() -> bool {
    std::env::var("POO_READ_ONLY").map_or(false, |v| !v.is_empty() && v != "0")
}

pub const READ_ONLY_NOTE: &str = "POO_READ_ONLY is set: this was a dry run, nothing was deleted or changed";

/// Testing and demo aid: with `POO_CLEAN_ONLY_UNDER=<dir>` the floor refuses every path
/// outside that folder (and every virtual item). A folder that does not resolve refuses all.
pub fn clean_only_under() -> Option<Result<PathBuf, String>> {
    let v = std::env::var_os("POO_CLEAN_ONLY_UNDER").filter(|v| !v.is_empty())?;
    Some(std::fs::canonicalize(&v).map_err(|_| format!("POO_CLEAN_ONLY_UNDER `{}` does not exist; refusing everything", PathBuf::from(&v).display())))
}

/// Never touched, in any mode.
pub const NEVER: &[&str] = &[
    ".ssh", ".gnupg", "Keychains", "Mobile Documents", ".password-store", ".aws", ".kube",
    "1Password", "com.apple.TCC", "Photos Library.photoslibrary", "Mail", "CloudStorage",
    // A connected device's filesystem, mounted under ~/Library/Developer/CoreDevice.
    "DeviceFS",
];

/// System paths danger mode still refuses.
const CRITICAL: &[&str] = &[
    "/", "/System", "/bin", "/sbin", "/usr", "/etc", "/private/etc", "/var", "/private/var",
    "/Library", "/Applications", "/Users", "/Volumes", "/opt", "/opt/homebrew", "/cores", "/dev",
    "/private", "/private/var/db", "/Library/Apple", "/Library/Keychains", "/nix", "/usr/local",
];

/// Whole trees danger mode never enters.
const CRITICAL_TREES: &[&str] = &[
    "/System", "/bin", "/sbin", "/etc", "/private/etc", "/dev", "/Library/Apple", "/Library/Keychains",
    "/private/var/db", "/private/var/root", "/Library/Extensions", "/Library/Frameworks", "/Library/LaunchDaemons",
    "/Library/LaunchAgents", "/Library/PrivilegedHelperTools", "/Applications/Utilities",
    // Installed software; /usr/local stays open below these for caches and the like.
    "/usr/local/bin", "/usr/local/sbin", "/usr/local/lib", "/usr/local/include", "/usr/local/etc",
    "/usr/local/share",
];

/// Trees under your home that poo never enters or deletes from, in any mode. OrbStack mounts
/// container and VM filesystems at ~/OrbStack; their space lives in its disk image.
const NEVER_HOME_TREES: &[&str] = &["OrbStack"];

/// Symlinks macOS itself puts at the top of the disk; an ancestor through one of these is fine.
const SYSTEM_LINKS: &[&str] = &["/var", "/tmp", "/etc"];

/// The first folder above `p` that is a symlink, other than macOS's own /var, /tmp and /etc.
pub fn symlinked_ancestor(p: &Path) -> Option<PathBuf> {
    let mut cur = PathBuf::new();
    for c in p.parent()?.components() {
        cur.push(c);
        if SYSTEM_LINKS.iter().any(|s| Path::new(s) == cur) {
            continue;
        }
        if std::fs::symlink_metadata(&cur).map_or(false, |m| m.file_type().is_symlink()) {
            return Some(cur);
        }
    }
    None
}

/// The app bundle `p` sits inside (not `p` itself when it is the bundle).
pub fn enclosing_app_bundle(p: &Path) -> Option<PathBuf> {
    let mut cur = PathBuf::new();
    let parent = p.parent()?;
    for c in parent.components() {
        cur.push(c);
        if c.as_os_str().to_string_lossy().to_lowercase().ends_with(".app") {
            return Some(cur);
        }
    }
    None
}

/// The one way into an app bundle: a `versions` rule whose folder of versions lives inside
/// one (browser framework versions), deleting a direct child of that folder. The provider
/// itself always keeps the current version.
fn bundle_exception(item: &Item, rule: Option<&crate::catalog::Rule>) -> bool {
    let Some(rule) = rule else { return false };
    if rule.kind != RuleKind::Provider || rule.provider.as_deref() != Some("versions") {
        return false;
    }
    let Some(dir) = rule.param_str("path").map(|d| expand(&d)) else { return false };
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let p = Path::new(&item.path);
    let parent = p.parent().and_then(|d| std::fs::canonicalize(d).ok());
    parent.as_deref() == Some(dir.as_path()) && p.file_name().map_or(false, |n| n != "Current")
}

/// Local snapshots are someone's backups: the only snapshot command poo runs is
/// `tmutil deletelocalsnapshots <date>` for one Time Machine snapshot older than a day.
fn snapshot_command_check(item: &Item) -> Result<(), String> {
    let Some(cmd) = &item.action.command else { return Ok(()) };
    let bin = cmd.first().map(|b| Path::new(b).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    let touches = |words: &[&str]| cmd.iter().any(|a| words.contains(&a.as_str()));
    match bin.as_deref() {
        Some("tmutil") => {
            if !touches(&["deletelocalsnapshots"]) {
                return if touches(&["thinlocalsnapshots", "delete", "disable", "disablelocal", "removedestination"]) {
                    Err("poo only removes single Time Machine snapshots older than a day".into())
                } else {
                    Ok(())
                };
            }
            let date = match cmd.as_slice() {
                [_, sub, date] if sub == "deletelocalsnapshots" => date,
                _ => return Err("poo removes one Time Machine snapshot at a time, by date".into()),
            };
            let at = crate::providers::snapshots::parse_snapshot_date(date)
                .ok_or_else(|| format!("`{}` is not a snapshot date", date))?;
            if now() - at < 24 * 3600 {
                return Err("this Time Machine snapshot is less than a day old; poo leaves it".into());
            }
            Ok(())
        }
        Some("diskutil") if touches(&["deleteSnapshot", "deletesnapshot"]) => {
            Err("poo does not delete APFS snapshots made by other apps; use the app that made them".into())
        }
        _ => Ok(()),
    }
}

/// Why poo will not clean a report-only item, and where to manage it instead.
pub fn report_only_message(item: &Item) -> String {
    match &item.recommend {
        Some(r) => format!("report only: poo shows this but does not clean it. {}", r),
        None => "report only: poo shows this but does not clean it".to_string(),
    }
}

/// Whether `canon`, a canonical path on device `dev`, lies inside a mounted volume other than
/// the boot disk: `/Volumes/<name>/<folder>...` (exact case) on a device that is none of
/// `boot_devs`. `/Volumes/Macintosh HD` links to `/`, so it canonicalizes away and fails here.
pub fn on_external_volume(canon: &Path, dev: u64, boot_devs: &[u64]) -> bool {
    use std::path::Component::{Normal, ParentDir, RootDir};
    let c: Vec<_> = canon.components().collect();
    c.len() >= 4
        && c[0] == RootDir
        && c[1] == Normal(OsStr::new("Volumes"))
        && c[2..].iter().all(|x| matches!(x, Normal(_)))
        && !c.contains(&ParentDir)
        && !boot_devs.contains(&dev)
}

/// Whether the volume holding `p` is one Finder shows. macOS mounts its own volumes (Recovery,
/// Preboot, VM, Update) `nobrowse`, under /Volumes too; a drive or volume the user added is not.
#[cfg(target_os = "macos")]
fn browsable_mount(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statfs(c.as_ptr(), &mut st) == 0 && st.f_flags & libc::MNT_DONTBROWSE as u32 == 0 }
}

/// Volumes mounted somewhere inside `dir` (a disk image at build/, an sshfs mount at data/),
/// from one read of the mount table. `git worktree remove` does not stop at them: it erases
/// what is on them, then fails on the mount point. An error when the table cannot be read.
pub fn mounts_inside(dir: &Path) -> Result<Vec<PathBuf>, String> {
    mounts_under(dir, false, None)
}

fn mounts_under(dir: &Path, include_self: bool, project: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let resolved = std::fs::canonicalize(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => GONE.to_string(),
        _ => format!("could not resolve {}: {}", dir.display(), e),
    })?;
    // Paths in the table are resolved already; reading each one could hang on a dead mount.
    let key = |p: &Path| {
        if !cfg!(target_os = "macos") {
            return p.to_path_buf();
        }
        let p = p.strip_prefix("/System/Volumes/Data").map(|r| Path::new("/").join(r)).unwrap_or_else(|_| p.to_path_buf());
        // APFS and HFS+ ignore case by default: a near match is kept rather than erased.
        PathBuf::from(p.to_string_lossy().to_lowercase())
    };
    let inside = key(&resolved);
    // A project may itself live on another disk. Refuse a mount *within* it that
    // replaced an ancestor of the selected output since the scan.
    let root = project.and_then(|p| dir.strip_prefix(p).ok())
        .and_then(|rel| inside.ancestors().nth(rel.components().count()));
    Ok(mount_points()?.into_iter().filter(|m| {
        let k = key(m);
        (include_self || k != inside) && k.starts_with(&inside)
            || root.is_some_and(|p| k != p && k.starts_with(p) && inside.starts_with(k))
    }).collect())
}

#[cfg(target_os = "macos")]
fn mount_points() -> Result<Vec<PathBuf>, String> {
    use std::os::unix::ffi::OsStrExt;
    // getfsstat into a buffer of our own: getmntinfo's is shared by every thread.
    for _ in 0..3 {
        let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if n <= 0 {
            break;
        }
        let cap = n as usize + 8;
        let mut buf: Vec<libc::statfs> = Vec::with_capacity(cap);
        let size = (cap * std::mem::size_of::<libc::statfs>()).try_into().map_err(|_| "mount table too large")?;
        let got = unsafe { libc::getfsstat(buf.as_mut_ptr(), size, libc::MNT_NOWAIT) };
        if got <= 0 {
            break;
        }
        // A full buffer may mean more mounts arrived since the count: ask again.
        if got as usize >= cap {
            continue;
        }
        unsafe { buf.set_len(got as usize) };
        return Ok(buf
            .iter()
            .map(|st| {
                let name = unsafe { std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()) };
                PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
            })
            .collect());
    }
    Err(format!("could not read the mount table: {}", std::io::Error::last_os_error()))
}

#[cfg(target_os = "linux")]
fn mount_points() -> Result<Vec<PathBuf>, String> {
    let text = std::fs::read_to_string("/proc/self/mounts").map_err(|e| format!("could not read the mount table: {}", e))?;
    if !text.ends_with('\n') {
        return Err("empty or incomplete mount table".into());
    }
    text.lines().map(|line| {
        line.split(' ').nth(1).filter(|m| m.starts_with('/')).map(|m| PathBuf::from(unescape_mount(m)))
            .ok_or_else(|| "could not parse the mount table".to_string())
    }).collect()
}

/// /proc/self/mounts writes space, tab, newline and backslash as octal escapes (\040).
#[cfg(any(target_os = "linux", test))]
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = (b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)))
            .then(|| b[i + 1..i + 4].iter().fold(0u32, |n, c| n * 8 + (c - b'0') as u32))
            .filter(|n| *n < 256);
        if let Some(n) = octal {
            out.push(n as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn mount_points() -> Result<Vec<PathBuf>, String> {
    Err("could not read the mount table on this system".into())
}

/// A volume mounted over the checkout itself is just as unsafe as one below it.
fn mount_check(wt: &Path) -> Result<(), String> {
    check_mounts(wt, None)
}

/// Keep the entire item in place, before trashing, handing it to its owning tool,
/// or renaming it into the graveyard (which can carry live bind mounts with it).
fn item_mount_check(item: &Item) -> Result<(), String> {
    if cfg!(any(target_os = "linux", target_os = "macos")) && !item.path.contains("://")
        && matches!(item.action.kind, ActionKind::Delete | ActionKind::Trash | ActionKind::Command)
    {
        check_mounts(Path::new(&item.path), item.project.as_deref().map(Path::new))?;
    }
    Ok(())
}

fn check_mounts(path: &Path, project: Option<&Path>) -> Result<(), String> {
    let mounts = mounts_under(path, true, project)?;
    if mounts.is_empty() {
        return Ok(());
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let shown: Vec<String> = mounts.iter().map(|m| {
        let rel = m.strip_prefix(&resolved).unwrap_or(m);
        if rel.as_os_str().is_empty() { "./".to_string() } else { format!("{}/", rel.display()) }
    }).collect();
    Err(format!(
        "another volume is mounted at {} and cleaning here could erase its files; unmount it and clean again",
        shown.join(", ")
    ))
}

/// The user's own `config.roots` that sit on an external volume (see `on_external_volume`),
/// canonicalized: the single place outside home and temp that standard mode cleans in. Only
/// pass the config file's roots, never mod or detected ones. Computed once per scan, plan or
/// clean, never per item. Other systems get none.
pub fn safe_configured_roots(roots: &[String]) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        // The sealed system volume and its data volume both count as the boot disk.
        let boot: Vec<u64> = ["/", "/System/Volumes/Data"].iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.dev()).collect();
        if boot.is_empty() {
            return vec![];
        }
        let lower = |x: &Path| PathBuf::from(x.to_string_lossy().to_lowercase());
        let hl = lower(&home());
        roots
            .iter()
            .filter_map(|raw| {
                let canon = std::fs::canonicalize(expand(raw)).ok()?;
                let md = std::fs::metadata(&canon).ok()?;
                let cl = lower(&canon);
                // A home on an external disk is governed by the home checks, not this.
                let near_home = hl.starts_with(&cl) || cl.starts_with(&hl);
                (md.is_dir() && !near_home && on_external_volume(&canon, md.dev(), &boot) && browsable_mount(&canon)).then_some(canon)
            })
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = roots;
        vec![]
    }
}

/// Why every clean refuses on Windows. poo cannot yet tell there whether a build, an app or
/// an agent is using a folder, and its deleting code is written for macOS and Linux.
pub const NOT_ON_WINDOWS: &str = "cleaning is not supported on Windows yet: poo scans and reports there, and deletes nothing";

/// The floor. In danger mode a few checks loosen; the rest always hold.
pub fn floor_check(item: &Item, rule_kind: Option<RuleKind>, rule_system: bool, mode: RiskLevel) -> Result<Vec<String>, String> {
    floor_check_inner(item, rule_kind, rule_system, false, mode, &[])
}

/// The floor for an item and the rule that found it (what `clean` uses). `allowed_roots` must
/// come from `safe_configured_roots`.
pub fn floor_check_rule(item: &Item, rule: Option<&crate::catalog::Rule>, mode: RiskLevel, allowed_roots: &[PathBuf]) -> Result<Vec<String>, String> {
    floor_check_inner(item, rule.map(|r| r.kind), rule.map_or(false, |r| r.system), bundle_exception(item, rule), mode, allowed_roots)
}

fn floor_check_inner(item: &Item, rule_kind: Option<RuleKind>, rule_system: bool, in_bundle_ok: bool, mode: RiskLevel, allowed_roots: &[PathBuf]) -> Result<Vec<String>, String> {
    // Windows is scan and report only: nothing passes the floor there, commands included.
    if cfg!(windows) {
        return Err(NOT_ON_WINDOWS.into());
    }
    let only_under = clean_only_under().transpose()?;
    floor_check_under(item, rule_kind, rule_system, in_bundle_ok, mode, allowed_roots, only_under)
}

/// Why `clean` refuses an item each time it is asked, whatever is running and whenever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandingRefusal {
    /// Refused below this mode.
    Below(RiskLevel, String),
    /// Refused in every mode.
    Always(String),
}

/// The floor's answer for a scan: what this item needs before any clean takes it. Only what
/// is true of the item itself, so a report does not carry one process's
/// `POO_CLEAN_ONLY_UNDER`, nor Windows' refusal of everything. The clean checks all of it again.
pub fn standing_refusal(item: &Item, cat: &Catalog, allowed_roots: &[PathBuf]) -> Option<StandingRefusal> {
    if cfg!(windows) {
        return None;
    }
    let rule = cat.rule(&item.rule);
    let check = |mode| {
        floor_check_under(item, rule.map(|r| r.kind), rule.is_some_and(|r| r.system), bundle_exception(item, rule), mode, allowed_roots, None)
    };
    let why = check(RiskLevel::Standard).err()?;
    // Removed while the scan ran: nothing to say about it.
    if why == "no longer exists" {
        return None;
    }
    for level in [RiskLevel::Force, RiskLevel::Danger] {
        match check(level) {
            Ok(_) => {
                // The clean names the flag itself when it refuses a risk.
                let flag = format!(" (needs {})", level.flag());
                return Some(StandingRefusal::Below(level, why.strip_suffix(&flag).unwrap_or(&why).to_string()));
            }
            Err(e) if level == RiskLevel::Danger => return Some(StandingRefusal::Always(e)),
            Err(_) => {}
        }
    }
    None
}

fn floor_check_under(
    item: &Item, rule_kind: Option<RuleKind>, rule_system: bool, in_bundle_ok: bool, mode: RiskLevel, allowed_roots: &[PathBuf],
    only_under: Option<PathBuf>,
) -> Result<Vec<String>, String> {
    let mut warnings = vec![];
    if only_under.is_some() && item.path.contains("://") {
        return Err("POO_CLEAN_ONLY_UNDER is set: virtual items are refused".into());
    }
    if item.action.kind == ActionKind::Command {
        snapshot_command_check(item)?;
    }
    if item.path.contains("://") {
        return match item.action.kind {
            ActionKind::Command => Ok(warnings),
            _ => Err("virtual items can only be cleaned by a command".into()),
        };
    }
    let raw = PathBuf::from(&item.path);
    if !raw.is_absolute() {
        return Err("path is not absolute".into());
    }
    if raw.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("path contains `..`".into());
    }
    // A symlinked folder above the item could point anywhere; only macOS's own links pass.
    if let Some(link) = symlinked_ancestor(&raw) {
        return Err(format!("a folder above it is a symlink ({})", link.display()));
    }
    // Resolve symlinked parents (/var -> /private/var) but never the item itself.
    let p = match (raw.parent().and_then(|d| std::fs::canonicalize(d).ok()), raw.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => raw.clone(),
    };
    if let Some(root) = &only_under {
        if !p.starts_with(root) || &p == root {
            return Err(format!("outside POO_CLEAN_ONLY_UNDER ({})", root.display()));
        }
    }
    let h = home();
    let tmp = std::env::var("TMPDIR").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/tmp"));
    let tmp = std::fs::canonicalize(&tmp).unwrap_or(tmp);
    // macOS volumes ignore letter case, and canonicalize keeps the case it was given: every
    // refusal compares lowercased (`keychains` is `Keychains`); what allows compares exactly.
    let lower = |x: &Path| PathBuf::from(x.to_string_lossy().to_lowercase());
    let (pl, hl) = (lower(&p), lower(&h));
    if p == h || h.starts_with(&p) || pl == hl || hl.starts_with(&pl) {
        return Err("that is your home folder or one of its parents".into());
    }
    let inside_home = p.starts_with(&h);
    let user_cache = crate::util::darwin_user_cache_dir().and_then(|c| std::fs::canonicalize(c).ok());
    let inside_tmp = (p.starts_with(&tmp) && p != tmp) || user_cache.as_ref().map_or(false, |c| p.starts_with(c) && &p != c);
    if !(inside_home || inside_tmp || rule_system) {
        // The one exception: inside a root the user configured on an external volume
        // (`safe_configured_roots`), standard mode cleans as it does in home. Only an exact
        // prefix allows; the depth refusal, like every refusal, compares lowercased.
        let depth_under = |r: &PathBuf| pl.strip_prefix(lower(r)).ok().map(|rel| rel.components().count());
        if allowed_roots.iter().any(|r| depth_under(r).map_or(false, |d| d < 2)) {
            return Err("too close to a configured dev root".into());
        }
        let in_root = allowed_roots.iter().any(|r| p.starts_with(r));
        if !in_root && mode < RiskLevel::Danger {
            if p.starts_with("/Volumes") {
                return Err("on an external volume, outside your roots (add the folder that holds it with `poo roots add`, or pass --dangerously-include-protected)".into());
            }
            return Err("outside your home and temp folders (needs --dangerously-include-protected)".into());
        }
        let ps = p.to_string_lossy();
        let under_usr = pl.starts_with("/usr") && !pl.starts_with("/usr/local");
        if CRITICAL.iter().any(|c| pl == lower(Path::new(c)))
            || CRITICAL_TREES.iter().any(|c| pl.starts_with(lower(Path::new(c))))
            || under_usr
            || p.components().count() < 3
        {
            return Err("a system folder poo never deletes".into());
        }
        if !in_root {
            warnings.push(format!("outside your home folder: {}", ps));
        }
    }
    if inside_home || pl.starts_with(&hl) {
        let depth = pl.strip_prefix(&hl).map(|r| r.components().count()).unwrap_or(0);
        if depth < 2 {
            return Err("too close to your home folder".into());
        }
    }
    for t in NEVER_HOME_TREES {
        let tree = h.join(t).to_string_lossy().to_lowercase();
        let ps = p.to_string_lossy().to_lowercase();
        if ps == tree || ps.starts_with(&format!("{}/", tree)) {
            return Err(format!("inside ~/{}, which poo never touches", t));
        }
    }
    if let Some(app) = enclosing_app_bundle(&p) {
        if !in_bundle_ok {
            return Err(format!("inside the app bundle {}; poo never changes app bundles", app.display()));
        }
    }
    for c in p.components() {
        let s = c.as_os_str().to_string_lossy();
        if NEVER.iter().any(|n| n.eq_ignore_ascii_case(&s)) {
            return Err(format!("path goes through protected `{}`", s));
        }
        if s.to_lowercase().starts_with(".env") {
            return Err("looks like an env file".into());
        }
    }
    let md = std::fs::symlink_metadata(&p).map_err(|_| "no longer exists".to_string())?;
    if md.file_type().is_symlink() {
        return Err("is a symlink".into());
    }
    // Known only from a hint: never with hints off, and never anything git tracks or a
    // checkout inside, in any mode.
    if crate::hints::declared(&item.rule, &item.meta) {
        if !crate::hints::enabled() {
            return Err("only a hint says it is build output, and hints are off (hints.enabled)".into());
        }
        if let Err(e) = crate::hints::deletable(&p) {
            return Err(format!("a hint calls it build output, but it {}; poo never deletes it because of a hint", e));
        }
    }
    if rule_kind == Some(RuleKind::Artifact) && md.is_dir() && p.join(".git").exists() {
        if mode < RiskLevel::Danger {
            return Err("contains a .git entry (needs --dangerously-include-protected)".into());
        }
        warnings.push("contains a .git entry".into());
    }
    if item.action.kind == ActionKind::WorktreeRemove && !p.join(".git").is_file() {
        return Err("is not a linked git worktree".into());
    }
    Ok(warnings)
}

/// Git may report an entire ignored folder even if it contains another checkout.
/// A broad cache rule can also cover a private Go cache too deep, too new or too
/// mixed for its own rule. Only `inner` entries survive cleaning this parent.
pub(crate) fn check_container(rule: &crate::catalog::Rule, path: &Path, inner: Option<&serde_json::Value>) -> Result<(), String> {
    // Admission always starts with an empty set. A prior scan cannot
    // authorize skipping any part of a live cleanup check.
    inspect_container(rule, path, inner, &mut crate::hints::Branches::new())
}

pub(crate) fn inspect_container(
    rule: &crate::catalog::Rule, path: &Path, inner: Option<&serde_json::Value>, branches: &mut crate::hints::Branches,
) -> Result<(), String> {
    use crate::hints::{first_below, git_marker, Look};
    let collects_artifacts = rule.each && rule.param_u64("artifacts_below").is_some_and(|depth| depth > 0);
    if !rule.ignored && !collects_artifacts {
        return Ok(());
    }
    let md = std::fs::symlink_metadata(path).map_err(|e| format!("could not inspect the folder: {}", e))?;
    if !md.is_dir() {
        return Ok(());
    }
    let kept: std::collections::HashSet<_> = inner.and_then(|v| v.as_array()).into_iter().flatten()
        .filter_map(|v| v.as_str()).map(Path::new).collect();
    let look = |p: &Path, dir: bool| {
        if dir && kept.contains(p) {
            Look::Skip
        } else if (rule.ignored && git_marker(p)) || (dir && crate::providers::go::cache_root(p).is_some()) {
            Look::Hit
        } else {
            Look::Go
        }
    };
    let dev = crate::fsutil::dev(&md);
    let hit = if rule.ignored {
        first_below(path, &look, Some(dev))
    } else {
        crate::hints::first_dir_below(path, &look, dev, branches)
    }?;
    match hit {
        Some(p) if git_marker(&p) => Err("the ignored folder contains a Git repository".into()),
        Some(_) => Err("the folder may contain a private Go cache. Check it separately".into()),
        None => Ok(()),
    }
}

/// A restored or replaced checkout needs a fresh review in every mode. Older
/// reports offered a plain deletion without identifying the broken registration.
fn check_orphan(item: &Item, cat: &Catalog) -> Result<(), String> {
    let path = Path::new(&item.path);
    let Some(root) = item.meta.get("orphan_root").and_then(|v| v.as_str()).map(Path::new) else {
        let rule = cat.rule(&item.rule);
        if item.action.kind == ActionKind::Delete && rule.and_then(|r| r.provider.as_deref()) == Some("git-worktrees") {
            return Err("this report did not record the missing worktree registration. Scan again".into());
        }
        return Ok(());
    };
    let prior = item.meta.get("orphan_git_dir").and_then(|v| v.as_str()).map(Path::new);
    if !git::still_orphaned(root, path) || prior.is_none() || git::git_dir(root).as_deref() != prior {
        return Err("the worktree registration changed. Scan again".into());
    }
    // Ignore only this orphan's own broken gitfile. A separate checkout
    // inside it would be lost even if only the parent ID were selected.
    let own = root.join(".git");
    let dev = crate::fsutil::dev_of(path).ok_or("could not inspect the folder")?;
    let other = crate::hints::first_below(path, &|p, _| {
        if p != own && crate::hints::git_marker(p) { crate::hints::Look::Hit } else { crate::hints::Look::Go }
    }, Some(dev))?;
    if other.is_some() {
        return Err("the folder is in or contains another checkout".into());
    }
    Ok(())
}

/// A build directory can contain tracked fixtures, even in a checkout
/// where an inner repository ignores the same path. A stale report or a
/// failed index read never authorizes deleting a tracked edit.
pub(crate) fn artifact_index_check(
    rule: &crate::catalog::Rule, path: &Path, orphan: Option<&Path>, tracked: impl FnOnce() -> bool,
) -> Result<(), String> {
    if rule.kind != RuleKind::Artifact {
        return Ok(());
    }
    if rule.ignored && !git::is_ignored_dir(path.parent().ok_or("no parent")?, path.file_name().ok_or("no folder name")?) {
        return Err("git does not confirm it is ignored".into());
    }
    if orphan.is_some_and(|root| !git::still_orphaned(root, path)) || tracked() {
        return Err("Git may track files in this folder".into());
    }
    Ok(())
}

/// Re-checks that an artifact still looks like what its rule describes.
fn still_matches(item: &Item, cat: &Catalog) -> Result<(), String> {
    let Some(rule) = cat.rule(&item.rule) else {
        return Err(format!("rule `{}` no longer exists", item.rule));
    };
    if !rule.enabled {
        return Err(format!("rule `{}` is disabled", item.rule));
    }
    // Known only from a hint: still declared, still untracked, still no checkout inside.
    if rule.provider.as_deref() == Some("hints") {
        crate::hints::still_declared(Path::new(&item.path), item.project.as_deref().map(Path::new))
            .map_err(|e| format!("its hint no longer holds: {}", e))?;
    }
    if rule.kind == RuleKind::Artifact && !rule.still_matches_artifact(Path::new(&item.path)) {
        return Err("no longer matches its rule".into());
    }
    Ok(())
}

/// An exec guard that has not answered by then counts as "could not tell".
const GUARD_TIMEOUT_SECS: u64 = 30;

/// Guards veto cleaning. In danger mode they warn instead.
fn run_guards(item: &Item, cat: &Catalog, procs_list: &[Proc]) -> Result<(), String> {
    let project = item.project.clone().unwrap_or_else(|| item.path.clone());
    let scope = Path::new(&project);
    let path = Path::new(&item.path);
    // Running builds: always checked, whatever guards mods or config disable. A build in this
    // project keeps what it may be using (see procs::build_touches); one anywhere else keeps
    // what it runs in or names.
    let rule = cat.rule(&item.rule);
    let build = procs_list.iter().find(|p| {
        procs::is_build_tool(&p.tool, &cat.build_tools) && cat.build_touches(p, path, rule, p.works_in(scope).then_some(scope))
    });
    if let Some(p) = build {
        return Err(format!("{} (pid {}) is building in {}", p.tool, p.pid, tilde(scope)));
    }
    // A process the folder's own hint says uses it, still running under that name.
    if let Some(h) = crate::hints::artifact_hint(path, &crate::hints::registry()) {
        if let Some(p) = h.pid.and_then(|pid| crate::hints::alive(procs_list, pid, h.process.as_deref())) {
            return Err(format!("{} (pid {}) is using it, says its hint", p.name, p.pid));
        }
    }
    for g in &cat.guards {
        match g.kind.as_str() {
            "process" => {
                // A guard's own names keep the whole project.
                let hit = procs_list.iter().find(|p| p.works_in(scope) && (g.names.contains(&p.name) || g.names.contains(&p.tool)));
                if let Some(p) = hit {
                    return Err(format!("{} (pid {}) is running in {}", p.tool, p.pid, tilde(scope)));
                }
            }
            "file-nonempty" => {
                let Some(f) = &g.file else { continue };
                let path = expand(&f.replace("{project}", &project).replace("{path}", &item.path));
                if std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
                    return Err(format!("guard `{}`: {} is not empty", g.id, tilde(&path)));
                }
            }
            "exec" => {
                let Some(cmd) = &g.command else { continue };
                let mut argv = cmd.clone();
                if let Some(d) = &g.mod_dir {
                    let f = d.join(&argv[0]);
                    if f.exists() {
                        argv[0] = f.to_string_lossy().to_string();
                    }
                }
                let json = serde_json::to_string(item).unwrap_or_default();
                // Three answers: yes cleans, no blocks, and "could not tell" blocks too.
                match crate::util::run_probe(&argv, Some(json.as_bytes()), GUARD_TIMEOUT_SECS) {
                    crate::util::Probe::Yes => {}
                    crate::util::Probe::No(msg) => {
                        return Err(format!("guard `{}`: {}", g.id, if msg.is_empty() { "blocked".into() } else { msg }));
                    }
                    crate::util::Probe::Unknown(why) => {
                        return Err(format!("guard `{}` could not tell ({}); skipped to be safe", g.id, why));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Deletes `p` (or, with `contents_only`, everything in it). Folders are renamed into the
/// graveyard in one step and erased by a detached reaper (`background`) or right away; a
/// folder that cannot be renamed there (another volume) is erased in place, in parallel.
/// Returns whether erasing continues in the background.
fn delete_path(p: &Path, contents_only: bool, background: bool, bytes: u64) -> Result<bool, String> {
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(GONE.into()),
        Err(e) => return Err(e.to_string()),
    };
    if contents_only {
        let entries: Vec<PathBuf> = read_entries(p).into_iter().map(|e| e.path).collect();
        return delete_entries(p, &entries, background, bytes);
    }
    if !md.is_dir() {
        return std::fs::remove_file(p).map(|_| false).map_err(|e| e.to_string());
    }
    match crate::delete::bury(p, Some(bytes)) {
        Ok(grave) => {
            let mut errors = vec![];
            let background = finish_burial(Some(grave), background, &mut errors);
            match errors.pop() {
                None => Ok(background),
                Some(e) => Err(format!("moved to the graveyard but erasing failed: {}", e)),
            }
        }
        // Gone between the check and the move: not something this clean freed.
        Err(_) if std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Err(GONE.into()),
        Err(_) => crate::delete::erase(p, false).map(|_| false),
    }
}

/// Deletes `entries` (paths inside `p`): one graveyard entry holds them all, and one that
/// cannot move is erased in place. Returns whether erasing continues in the background.
fn delete_entries(p: &Path, entries: &[PathBuf], background: bool, bytes: u64) -> Result<bool, String> {
    if std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Err(GONE.into());
    }
    let mut staging = crate::delete::Staging::grave(p, Some(bytes)).ok();
    let mut errors = vec![];
    for e in entries {
        if staging.as_mut().is_none_or(|s| s.take(e).is_err()) {
            if let Err(err) = crate::delete::erase(e, false) {
                errors.push(err);
            }
        }
    }
    let buried = match staging {
        Some(s) if !s.is_empty() => s.commit(None).ok(),
        Some(s) => {
            let _ = s.undo();
            None
        }
        None => None,
    };
    let background = finish_burial(buried, background, &mut errors);
    match errors.first() {
        None => Ok(background),
        Some(e) => Err(e.clone()),
    }
}

/// Items the scan listed on their own inside this one (`inner`: build output in a tool's
/// cache, output a hint names): its size leaves them out, so deleting it leaves them too.
/// Command-cleaned items carry none.
fn inner_items(item: &Item) -> Vec<PathBuf> {
    let base = Path::new(&item.path);
    item.meta
        .get("inner")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(PathBuf::from)).filter(|q| q.starts_with(base) && q != base).collect())
        .unwrap_or_default()
}

/// Everything in `dir` except the `keep` paths and the folders on the way to them, without
/// following links.
fn outside(dir: &Path, keep: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in read_entries(dir) {
        if keep.iter().any(|k| *k == e.path) {
            continue;
        }
        let real_dir = std::fs::symlink_metadata(&e.path).is_ok_and(|m| m.is_dir());
        if real_dir && keep.iter().any(|k| k.starts_with(&e.path)) {
            out.extend(outside(&e.path, keep));
        } else {
            out.push(e.path);
        }
    }
    out
}

/// Erases a graveyard entry now unless a background reaper will. Returns whether it will.
fn finish_burial(grave: Option<PathBuf>, background: bool, errors: &mut Vec<String>) -> bool {
    match grave {
        Some(_) if background => true,
        Some(g) => {
            if let Err(e) = crate::delete::erase(&g, false) {
                errors.push(e);
            }
            false
        }
        None => false,
    }
}

/// Set as the error when an item vanished between poo's check and the delete: another clean
/// or the tool that owns it got there first. Reported as skipped, not failed.
pub const GONE: &str = "already gone: something else removed it after poo checked (another clean, or the tool that owns it)";

/// The Trash for `p`: ~/.Trash on the home volume, the volume's own .Trashes/<uid> elsewhere
/// (a rename cannot cross volumes).
#[cfg(unix)]
fn trash_dir_for(p: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let dev = |x: &Path| std::fs::symlink_metadata(x).ok().map(|m| m.dev());
    let pd = dev(p);
    if pd.is_none() || pd == dev(&home()) {
        return home().join(".Trash");
    }
    let mut root = p;
    while let Some(parent) = root.parent() {
        if dev(parent) != pd {
            break;
        }
        root = parent;
    }
    root.join(".Trashes").join(unsafe { libc::getuid() }.to_string())
}

#[cfg(windows)]
fn trash_path(_: &Path) -> Result<(), String> {
    Err(NOT_ON_WINDOWS.into())
}

#[cfg(unix)]
fn trash_path(p: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(GONE.into()),
        _ => {}
    }
    let trash = trash_dir_for(p);
    let _ = std::fs::create_dir_all(&trash);
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "item".into());
    let mut target = trash.join(&name);
    let mut n = 1;
    while target.exists() {
        target = trash.join(format!("{} {}", name, n));
        n += 1;
    }
    std::fs::rename(p, &target).map_err(|e| format!("could not move to Trash: {}", e))
}

/// Erases what earlier cleans left in the graveyard, waiting for a reaper already at it.
pub fn empty_graveyard() -> u64 {
    if read_only() {
        return 0;
    }
    crate::delete::reap().freed
}

/// The path git has on record for the worktree at `wt`, matched by where both resolve to.
fn registered_worktree(repo: &str, wt: &Path) -> Result<String, String> {
    let want = std::fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    let list = git_out(repo, &["worktree", "list", "--porcelain"])?;
    list.lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .find(|p| Path::new(p) == want || std::fs::canonicalize(p).is_ok_and(|c| c == want))
        .map(String::from)
        .ok_or_else(|| {
            if wt.exists() {
                "git no longer lists this folder as a worktree of its repository; left it".to_string()
            } else {
                GONE.to_string()
            }
        })
}

fn git_out(dir: &str, args: &[impl AsRef<OsStr>]) -> Result<String, String> {
    let mut c = git::command(Path::new(dir));
    c.args(args);
    run_git(c)
}

fn run_git(mut c: std::process::Command) -> Result<String, String> {
    let out = c.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn copy_ignored_files(wt: &Path, dest: &Path, files: &[PathBuf], max_total: u64) -> Result<u64, String> {
    let mut total = 0;
    for file in files {
        let from = wt.join(file);
        let metadata = std::fs::symlink_metadata(&from).map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("an ignored file changed type during backup".into());
        }
        if metadata.len() > max_total - total {
            return Err("ignored files exceed the configured backup size limit".into());
        }
        let to = dest.join(file);
        std::fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
        let copied = std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
        if copied > max_total - total {
            return Err("ignored files exceed the configured backup size limit".into());
        }
        total += copied;
    }
    Ok(total)
}

#[cfg(test)]
#[test]
fn ignored_file_backup_reports_copy_and_size_errors() {
    let root = std::env::temp_dir().join(format!("poo-ignored-backup-{}", std::process::id()));
    let source = root.join("source");
    let dest = root.join("backup");
    let file = PathBuf::from("settings");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(dest.join(&file)).unwrap();
    std::fs::write(source.join(&file), b"test").unwrap();
    let files = [file];

    let copy_error = copy_ignored_files(&source, &dest, &files, 4);
    std::fs::remove_dir(dest.join(&files[0])).unwrap();
    let size_error = copy_ignored_files(&source, &dest, &files, 3);
    let copied = copy_ignored_files(&source, &dest, &files, 4);
    let contents = std::fs::read(dest.join(&files[0])).unwrap();
    std::fs::remove_dir_all(root).unwrap();

    assert!(copy_error.is_err());
    assert!(size_error.unwrap_err().contains("backup size limit"));
    assert_eq!(copied.unwrap(), 4);
    assert_eq!(contents, b"test");
}

/// Only currently verified build output may be omitted from worktree checks.
/// Older reports included whole ignored subtrees, even ones with other checkouts.
fn worktree_artifacts(item: &Item, ex: &crate::ignored::Explainer) -> Vec<PathBuf> {
    let wt = Path::new(&item.path);
    item.meta
        .get("artifacts")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(PathBuf::from))
        .filter(|p| {
            p != wt && p.starts_with(wt) && !p.components().any(|c| c == std::path::Component::ParentDir)
                && symlinked_ancestor(p).is_none() && ex.still_skippable(wt, p)
        })
        .collect()
}

/// The worktree's HEAD when it is detached at commits no branch or remote branch has, asked
/// now: commits made after the scan are not in the report.
fn unreachable_head(item: &Item) -> Result<Option<String>, String> {
    let repo = item.repo.as_deref().ok_or("worktree has no repo")?;
    if git_out(&item.path, &["symbolic-ref", "-q", "HEAD"]).is_ok() {
        return Ok(None);
    }
    let head = git_out(&item.path, &["rev-parse", "--verify", "HEAD"]).map_err(|e| format!("could not read HEAD: {}", e))?;
    Ok((!git::reachable(Path::new(repo), &head)).then_some(head))
}

/// A bisect, rebase, am, merge, cherry-pick or revert paused in the worktree lives in its own
/// git folder, which removal deletes: asked now, since one can start after the scan.
fn operation_check(wt: &Path, mode: RiskLevel) -> Result<(), String> {
    match git::check_no_operation(wt) {
        Err(e) if mode < RiskLevel::Danger => Err(format!("{} (needs --dangerously-include-protected, which loses it)", e)),
        _ => Ok(()),
    }
}

/// A worktree path can be reused or switched without touching the build
/// directory. A lock added since the scan must stop us before a stash or move.
fn checkout_check(item: &Item, wt: &Path) -> Result<(), String> {
    let Some(saved) = item.meta.get("checkout_head").and_then(|v| v.as_str()) else {
        if item.meta.get("merged").is_some_and(|v| v == true) {
            return Err("this report did not record the checkout commit. Scan again".into());
        }
        return Ok(());
    };
    let Some((head, branch)) = git::checkout_head(wt) else {
        return Err("could not verify the checkout commit. Scan again".into());
    };
    let repo = git::common_dir(wt).and_then(|c| git::repo_for_common(&c));
    if head != saved || branch.as_deref() != item.meta.get("branch").and_then(|v| v.as_str())
        || repo.is_none() || repo.as_deref() != item.repo.as_deref().map(Path::new) {
        return Err("the checkout, branch or commit changed. Scan again".into());
    }
    if git::git_dir(wt).is_none_or(|d| d.join("locked").try_exists().unwrap_or(true))
        && !item.risks.iter().any(|r| r.tag == "locked") {
        return Err("the worktree may have been locked since this scan. Scan again".into());
    }
    Ok(())
}

fn landing_check(item: &Item, opts: &CleanOptions) -> Result<(), String> {
    if !item.meta.get("merged").is_some_and(|v| v == true) {
        return Ok(());
    }
    let repo = Path::new(item.repo.as_deref().ok_or("worktree has no repo")?);
    let head = item.meta.get("checkout_head").and_then(|v| v.as_str()).ok_or("missing checkout commit")?;
    let branch = item.meta.get("branch").and_then(|v| v.as_str());
    let default = git::default_branch(repo);
    let targets = default.as_ref().map(|d| git::default_targets(repo, d)).unwrap_or_default();
    let remote = item.meta.contains_key("landed_in") || item.meta.contains_key("pr");
    let prs = crate::providers::prs::PrCache::for_clean(opts.pr_lookup && remote);
    let (found, _) = prs.landed(repo, head, default.as_deref(), &targets, branch);
    if !found.is_some_and(|l| l.complete()) {
        return Err("could not confirm this work is still landed. Scan again".into());
    }
    Ok(())
}

/// What a worktree holds now that removing it would lose for good, whatever the report said:
/// checkouts inside it (a clone in vendor/, an agent's worktree, a submodule) go with it, and
/// poo cannot stash or rescue their work. Refused below danger mode; warnings in it.
fn worktree_admit(item: &Item, cat: &Catalog, opts: &CleanOptions, procs_list: &[Proc]) -> Result<Vec<String>, String> {
    let mode = opts.mode;
    let mut warnings = vec![];
    // In use since the scan: an agent, editor or shell opened in it, or a commit, checkout
    // or rebase in the last scan.hot_minutes. Same level as the scan's risks.
    let wt = Path::new(&item.path);
    operation_check(wt, mode)?;
    mount_check(wt)?;
    checkout_check(item, wt)?;
    landing_check(item, opts)?;
    let present = procs::presence_inside(procs_list, wt);
    if !present.is_empty() {
        let e = format!("{} is open here; cleaning costs it a rebuild", present.join(", "));
        if mode < RiskLevel::Force {
            return Err(format!("{} (needs --include-in-use)", e));
        }
        warnings.push(format!("agent-active: {}", e));
    }
    // Its agent's poo.json as it is now: one written after the scan still counts.
    if let Some(h) = crate::hints::checkout_hint(wt) {
        let held: Vec<String> = h.keep_paths.iter().filter(|p| std::fs::symlink_metadata(p).is_ok()).map(|p| p.strip_prefix(wt).unwrap_or(p).display().to_string()).collect();
        let why = if h.status == Some(crate::hints::Status::Keep) {
            Some(format!("{} asks to keep this checkout (its poo.json)", h.by.as_deref().unwrap_or("its agent")))
        } else if !held.is_empty() {
            Some(format!("its poo.json says {} holds work", held.join(", ")))
        } else {
            None
        };
        if let Some(e) = why {
            if mode < RiskLevel::Force {
                return Err(format!("{} (needs --include-in-use)", e));
            }
            warnings.push(format!("kept-by-hint: {}", e));
        }
    }
    let hot_secs = opts.hot_minutes as i64 * 60;
    if let Some(t) = git::last_activity(wt).filter(|t| now() - t < hot_secs) {
        let e = format!("git activity here {}", crate::util::age(t));
        if mode < RiskLevel::Force {
            return Err(format!("{} (needs --include-in-use)", e));
        }
        warnings.push(format!("recent: {}", e));
    }
    // With rescue branches on, the removal itself asks (right before it removes) and saves them.
    if !opts.backup.rescue_branches && unreachable_head(item)?.is_some() {
        if mode < RiskLevel::Danger {
            return Err("detached commits on no branch, and backup.rescue_branches is off (needs --dangerously-include-protected, which loses them)".into());
        }
        warnings.push("unreachable-commits: detached commits on no branch are lost (dangling until git gc)".into());
    }
    let Some(listing) = git::ignored_listing(wt) else {
        // A missing registration also makes ls-files fail. Say what happened.
        registered_worktree(item.repo.as_deref().ok_or("worktree has no repo")?, wt)?;
        return Err("could not list ignored files".into());
    };
    let ex = crate::ignored::Explainer::new(cat);
    let nested = git::worktree_contents(wt, &worktree_artifacts(item, &ex), &listing);
    match &nested {
        Ok(contents) => {
            for (tag, reason) in contents.ignored_risks() {
                if opts.unattended || opts.actor.starts_with("schedule") || opts.actor.starts_with("hook") {
                    return Err(format!("{}; only removed when someone picks it", reason));
                }
                if !item.risks.iter().any(|r| r.tag == tag) {
                    return Err(format!("{}; rescan before cleaning", reason));
                }
            }
            for n in contents.checkouts.iter().filter(|n| n.loses.is_some()) {
                if mode < RiskLevel::Danger {
                    return Err(format!("contains {} (needs --dangerously-include-protected, which erases it)", n.describe()));
                }
                warnings.push(format!("nested-checkout: erases {}", n.describe()));
            }
        }
        Err(e) if mode < RiskLevel::Danger => {
            return Err(format!("could not check for checkouts inside it ({}) (needs --dangerously-include-protected)", e));
        }
        Err(e) => warnings.push(format!("nested-checkout: could not check for checkouts inside it ({})", e)),
    }
    // Ignored data no rule explains that the backup cannot take (backup.ignored_data on):
    // more than fits, or something poo cannot read.
    if opts.backup.ignored_data {
        let (_, data) = crate::ignored::worktree(wt, &listing, &opts.backup, true, &|p| ex.after_inspection(p, nested.as_ref().ok()))?;
        if let Some(e) = data.refusal(&opts.backup) {
            if mode < RiskLevel::Danger {
                return Err(format!("{} (needs --dangerously-include-protected, which erases them)", e));
            }
            warnings.push(format!("ignored-data: erases {}", e.trim_start_matches("holds ")));
        }
    }
    Ok(warnings)
}

/// Removes a linked worktree while keeping everything recoverable. Returns whether part of it
/// is still being erased in the background.
fn remove_worktree(item: &Item, cat: &Catalog, opts: &CleanOptions, notes: &mut Vec<String>) -> Result<bool, String> {
    let mut made: Option<(String, String)> = None;
    let res = remove_worktree_steps(item, cat, opts, notes, &mut made);
    // Drop a redundant copy only when the originals stayed in the worktree.
    // A failed rollback or Git removal takes the backup ID below to retain it.
    if let (Err(_), Some((id, note))) = (&res, made) {
        let _ = crate::backup::prune(&[id], None, true, false, &opts.actor, "backup not needed: its worktree was not removed, so the originals are still there");
        notes.retain(|n| *n != note);
    }
    res
}

fn remove_worktree_steps(item: &Item, cat: &Catalog, opts: &CleanOptions, notes: &mut Vec<String>, made: &mut Option<(String, String)>) -> Result<bool, String> {
    let mode = opts.mode;
    let cfgb = &opts.backup;
    let repo = item.repo.clone().ok_or("worktree has no repo")?;
    let wt = Path::new(&item.path);
    // git knows the worktree by the path it was added with (/tmp/x, a symlinked ~/code),
    // which the scan's resolved path need not match ("is not a working tree").
    let registered = registered_worktree(&repo, wt)?;
    let label = wt.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "worktree".into());
    let label = if label == Path::new(&repo).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() {
        // ~/.codex/worktrees/<task>/<repo>: the task folder names it.
        wt.parent().and_then(|p| p.file_name()).map(|n| format!("{}-{}", n.to_string_lossy(), label)).unwrap_or(label)
    } else {
        label
    };
    // Every backup this removal makes shares one time and the commit and branch the worktree
    // had, so `poo backups recover` can put it back in one step.
    let at = now();
    let head = git_out(&item.path, &["rev-parse", "--verify", "-q", "HEAD"]).ok().filter(|h| !h.is_empty());
    let branch = git::current_branch(wt);
    // What git ignores here, read once: the backup takes its small files and the data no
    // rule explains, step 4 its folders.
    let ignored = git::ignored_listing(wt);
    // Said once the worktree is gone: what went with it that nothing saved.
    let mut erased: Option<String> = None;
    // 1. Copy what removal would delete for good: small ignored files (.env, Local.xcconfig...)
    // and, with backup.ignored_data, ignored folders and files no rule calls build output
    // (run output, notes, saves). Off, they are only named, for the note.
    let listing = match ignored.as_deref() {
        Some(l) => Some(l),
        None if cfgb.config_files || cfgb.ignored_data => return Err("could not list ignored files for backup".into()),
        None => None,
    };
    if let Some(listing) = listing {
        let ex = crate::ignored::Explainer::new(cat);
        let (small, data) = crate::ignored::worktree(wt, listing, cfgb, cfgb.ignored_data, &|p: &Path| ex.explains(p))?;
        let mut files = small.clone();
        match data.refusal(cfgb) {
            Some(e) if mode < RiskLevel::Danger => return Err(format!("{} (needs --dangerously-include-protected, which erases them)", e)),
            Some(e) => erased = Some(format!("erased {}", e.trim_start_matches("holds "))),
            None if cfgb.ignored_data => files.extend(data.files.iter().cloned()),
            None if !data.is_empty() => {
                erased = Some(format!(
                    "erased ignored files no rule explains ({}); with backup.ignored_data on, poo backs them up first when they fit in backup.max_total_bytes ({}) and keeps the worktree when they do not",
                    data.describe(),
                    crate::util::bytes(cfgb.max_total_bytes)
                ))
            }
            None => {}
        }
        // The budget for all file backups drops the oldest first: one bigger than all of it
        // would be gone by the next clean.
        let small_bytes: u64 = small.iter().filter_map(|f| std::fs::symlink_metadata(wt.join(f)).ok()).map(|m| m.len()).sum();
        let planned = small_bytes + if files.len() > small.len() { data.bytes } else { 0 };
        if !files.is_empty() && cfgb.max_backup_bytes > 0 && planned > cfgb.max_backup_bytes {
            let e = format!(
                "holds {} of ignored files to back up, more than backup.max_backup_bytes ({}) keeps",
                crate::util::bytes(planned),
                crate::util::bytes(cfgb.max_backup_bytes)
            );
            if mode < RiskLevel::Danger {
                return Err(format!("{} (needs --dangerously-include-protected, which erases them)", e));
            }
            erased = Some(format!("erased {}", e.trim_start_matches("holds ")));
            // The config files alone still fit, nearly always: they are kept.
            files = if small_bytes <= cfgb.max_backup_bytes { small.clone() } else { vec![] };
        }
        if !files.is_empty() {
            let dest = crate::backup::new_folder(&label).map_err(|e| format!("could not create worktree backup: {}", e))?;
            let total = copy_ignored_files(wt, &dest, &files, cfgb.max_total_bytes).map_err(|e| {
                let _ = std::fs::remove_dir_all(&dest);
                format!("could not back up ignored files: {}", e)
            })?;
            let copied = files.len() as u64;
            let b = crate::backup::record(crate::backup::Backup {
                id: String::new(),
                at,
                kind: "files".into(),
                label: label.clone(),
                source: item.path.clone(),
                item: Some(item.id.clone()),
                path: Some(dest.to_string_lossy().to_string()),
                repo: Some(repo.clone()),
                r#ref: None,
                files: copied,
                bytes: total,
                exists: true,
                head: head.clone(),
                branch: branch.clone(),
                stash_oid: None,
            })
            .map_err(|e| format!("could not record worktree backup: {}", e))?;
            let mut what = vec![];
            if !small.is_empty() {
                what.push(crate::util::plural(small.len() as u64, "ignored config file"));
            }
            if files.len() > small.len() {
                what.push(format!("{} of ignored data ({})", crate::util::bytes(data.bytes), data.describe()));
            }
            let note = format!("backed up {} to {} (backup {})", what.join(" and "), tilde(&dest), b.id);
            notes.push(note.clone());
            *made = Some((b.id.clone(), note));
        }
    }
    // 2. Re-check uncommitted work now. Build output poo knows about does not count.
    let artifacts = worktree_artifacts(item, &crate::ignored::Explainer::new(cat));
    let dirty = git::dirty_state(wt, &artifacts).ok_or("could not read git status")?;
    // Files git hides from status and stash get their flags cleared until the worktree is
    // gone; dropping this on any way out below sets them back.
    let mut unhidden: Option<git::Unhidden> = None;
    if dirty.is_dirty() {
        if mode < RiskLevel::Force {
            return Err(format!("has uncommitted work ({}); needs --include-in-use, which stashes it first", dirty.summary()));
        }
        if cfgb.stash_dirty {
            let dirty = if dirty.hidden.is_empty() {
                dirty
            } else {
                unhidden = Some(git::unhide(wt, &dirty.hidden)?);
                git::dirty_state(wt, &artifacts).ok_or("could not read git status")?
            };
            // Stash only the real work, never untracked build output, into the stash every
            // checkout of the repo shares. Without a path `stash push` would take everything.
            if !dirty.has_stashable() {
                if dirty.is_dirty() {
                    return Err(format!("could not make git see its hidden edits ({}); left the worktree in place", dirty.summary()));
                }
                // The flagged files matched what git has after all: nothing to keep.
            } else {
                let msg = format!("poo: {} {}", label, iso8601(now()));
                let mut args: Vec<OsString> = vec![
                    "--literal-pathspecs".into(), "stash".into(), "push".into(), "--include-untracked".into(),
                    "-m".into(), msg.clone().into(), "--".into(),
                ];
                args.extend(dirty.modified.iter().cloned());
                args.extend(dirty.untracked.iter().cloned());
                // stash rereads files through their clean filters: none the repository defines itself.
                let mut stash = git::command_without_drivers(wt).ok_or("could not read the repository's git config")?;
                stash.args(&args);
                // Stashing untracked files can remove them from a newly mounted volume.
                checkout_check(item, wt)?;
                mount_check(wt)?;
                run_git(stash)?;
                let again = git::dirty_state(wt, &artifacts).ok_or("could not read git status after stashing")?;
                if again.is_dirty() {
                    return Err(format!("stashed, but work remains ({}); left the worktree in place", again.summary()));
                }
                let b = crate::backup::record(crate::backup::Backup {
                    id: String::new(),
                    at,
                    kind: "stash".into(),
                    label: label.clone(),
                    source: item.path.clone(),
                    item: Some(item.id.clone()),
                    path: None,
                    repo: Some(repo.clone()),
                    r#ref: Some(msg.clone()),
                    files: (dirty.modified.len() + dirty.untracked.len()) as u64,
                    bytes: 0,
                    exists: true,
                    head: head.clone(),
                    branch: branch.clone(),
                    stash_oid: crate::backup::stash_oid(&repo, &msg),
                }).map_err(|e| format!("could not record worktree stash: {}", e))?;
                notes.push(format!("stashed uncommitted work as \"{}\" in {} (backup {})", msg, tilde(Path::new(&repo)), b.id));
            }
        } else if mode < RiskLevel::Danger {
            return Err("has uncommitted work and backup.stash_dirty is off; needs --dangerously-include-protected, which discards it".into());
        } else {
            notes.push(format!("discarded uncommitted work ({}) because backup.stash_dirty is off", dirty.summary()));
        }
    }
    // 3. Detached commits on no branch get a rescue branch. Asked now, not from the report:
    // commits made after the scan count too.
    if let Some(detached) = unreachable_head(item)? {
        if cfgb.rescue_branches {
            let rescue = format!("poo/{}-{}", label, now());
            git_out(&repo, &["branch", &rescue, &detached])?;
            let b = crate::backup::record(crate::backup::Backup {
                id: String::new(),
                at,
                kind: "branch".into(),
                label: label.clone(),
                source: item.path.clone(),
                item: Some(item.id.clone()),
                path: None,
                repo: Some(repo.clone()),
                r#ref: Some(rescue.clone()),
                files: 0,
                bytes: 0,
                exists: true,
                // Asked again just now: the freshest answer, which recover goes by.
                head: Some(detached.clone()),
                branch: None,
                stash_oid: None,
            }).map_err(|e| format!("could not record worktree rescue branch: {}", e))?;
            notes.push(format!("kept detached commits on branch {} (backup {})", rescue, b.id));
        } else if mode < RiskLevel::Danger {
            return Err("detached commits on no branch, and backup.rescue_branches is off; needs --dangerously-include-protected, which loses them".into());
        } else {
            notes.push(format!(
                "detached commits at {} are lost because backup.rescue_branches is off (dangling until git gc)",
                &detached[..detached.len().min(12)]
            ));
        }
    }
    // 4. Move ignored folders (node_modules, target, DerivedData) aside first, so git only
    // deletes the checked-in files one by one. Check before a move could hide a mount.
    checkout_check(item, wt)?;
    mount_check(wt)?;
    let staged = stage_ignored(wt, ignored.as_deref());
    let mut keep_backup = || made.take().map(|(id, _)| format!("; its ignored files stay in backup {}", id)).unwrap_or_default();
    // 5. Remove. What is left is committed, stashed, ignored or known build output, so
    // --force only skips git's refusal over untracked build folders.
    // A bisect, rebase or merge paused since the clean began, or a volume mounted inside it
    // since: nothing was removed yet.
    if let Err(e) = operation_check(wt, mode).and_then(|_| checkout_check(item, wt)).and_then(|_| mount_check(wt)) {
        return match staged.map(|s| s.undo()) {
            Some(Err(stuck)) => Err(format!("{}; {}{}", e, stuck, keep_backup())),
            _ => Err(e),
        };
    }
    let mut args = vec!["worktree", "remove", "--force"];
    if item.risks.iter().any(|r| r.tag == "locked") {
        // Git requires a second force for a locked worktree. Keep its lock if removal fails.
        args.push("--force");
    }
    args.push(&registered);
    if let Err(e) = git_out(&repo, &args) {
        // git keeps deleting after an entry it cannot remove, and forgets the worktree: the
        // files the backup holds may be gone from it now, so the backup stays.
        let kept = keep_backup();
        return match staged.map(|s| s.undo()) {
            Some(Err(stuck)) => Err(format!("{}; {}{}", e, stuck, kept)),
            _ => Err(format!("{}{}", e, kept)),
        };
    }
    notes.extend(erased);
    if let Some(u) = unhidden.take() {
        u.keep(); // its index went with the worktree
    }
    let Some(staged) = staged else { return Ok(false) };
    match staged.commit(None) {
        Ok(grave) => {
            let mut errors = vec![];
            let background = finish_burial(Some(grave), opts.background_delete, &mut errors);
            if let Some(e) = errors.pop() {
                notes.push(format!("removed the worktree; erasing its ignored folders failed: {}", e));
            }
            Ok(background)
        }
        Err(e) => {
            notes.push(format!("removed the worktree; its ignored folders wait in the graveyard staging area ({})", e));
            Ok(false)
        }
    }
}

/// Moves a worktree's ignored folders into a staging area on the same volume, so removing the
/// worktree leaves git only the checked-in files. Only real folders inside the worktree (no
/// symlink on the way, same volume) move; a folder that cannot move stays for git to delete.
fn stage_ignored(wt: &Path, listing: Option<&[u8]>) -> Option<crate::delete::Staging> {
    let dev = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| crate::fsutil::dev(&m));
    let wt_dev = dev(wt)?;
    let dirs: Vec<PathBuf> = git::ignored_dirs_in(wt, listing?)
        .into_iter()
        .filter(|d| {
            let Ok(rel) = d.strip_prefix(wt) else { return false };
            if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                return false;
            }
            // Every folder from the worktree down to it must be a real folder on the same volume.
            let mut cur = wt.to_path_buf();
            rel.components().all(|c| {
                cur.push(c);
                std::fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) && dev(&cur) == Some(wt_dev)
            })
        })
        .collect();
    if dirs.is_empty() {
        return None;
    }
    let mut staging = crate::delete::Staging::new(wt).ok()?;
    for d in &dirs {
        let _ = staging.take(d);
    }
    if staging.is_empty() {
        let _ = staging.undo();
        return None;
    }
    Some(staging)
}

/// Cleans one item. Returns the bytes measured as freed when the item says how to measure
/// (owner commands re-measure their folder, snapshots the free space), otherwise None.
fn perform(item: &Item, cat: &Catalog, opts: &CleanOptions, notes: &mut Vec<String>, erasing: &mut bool) -> Result<Option<u64>, String> {
    let p = Path::new(&item.path);
    item_mount_check(item)?;
    match item.action.kind {
        ActionKind::None => Err("this item has no clean action".into()),
        ActionKind::Delete | ActionKind::Trash if !inner_items(item).is_empty() => {
            // Items listed on their own inside it stay: only the rest goes.
            let doomed = outside(p, &inner_items(item));
            if opts.trash || item.action.kind == ActionKind::Trash {
                // One that vanished meanwhile is not a failure of the rest.
                doomed.iter().try_for_each(|d| match trash_path(d) {
                    Err(e) if e == GONE => Ok(()),
                    r => r,
                }).map(|_| None)
            } else {
                *erasing = delete_entries(p, &doomed, opts.background_delete, item.total_bytes)?;
                Ok(None)
            }
        }
        ActionKind::Delete if opts.trash => trash_path(p).map(|_| None),
        ActionKind::Trash => trash_path(p).map(|_| None),
        ActionKind::Delete => {
            let contents = item.meta.get("contents").and_then(|v| v.as_bool()).unwrap_or(false);
            *erasing = delete_path(p, contents, opts.background_delete, item.total_bytes)?;
            Ok(None)
        }
        ActionKind::Command => {
            let timeout = cat.rule(&item.rule).map_or(600, |r| r.timeout_secs);
            let before = measure(item);
            let docker = item.path.starts_with("docker://");
            let argv = if docker {
                docker_argv(item, None)?
            } else {
                command_argv(item).ok_or("no command")?
            };
            // A program inside the item ({path}/bin/clean) is that one or none: never another
            // tool of the same name found elsewhere.
            if item.action.command.as_ref().and_then(|c| c.first()).is_some_and(|p| p.contains('{')) && !Path::new(&argv[0]).is_file() {
                return Err(format!("`{}` is not in this item any more, so there is nothing to run", shown(&argv[..1])));
            }
            let docker_cache = item.path.starts_with("docker://build-cache/");
            let mut stdout = String::new();
            // Legacy builder prune does not have --builder. Pin Buildx's selector
            // too, including for reports written before the flag was recorded.
            let env = if docker_cache {
                vec![("BUILDX_BUILDER", argv[2].as_str())]
            } else {
                crate::providers::go::owner_env(item, &argv)
            };
            let options = crate::util::ProbeOptions { env: &env, stdout: docker_cache.then_some(&mut stdout), pinned: docker };
            let probe = crate::util::run_probe_capture(&argv, None, timeout, options);
            // A simulator runtime removed outside poo (Xcode, another clean) since the scan.
            if !matches!(probe, crate::util::Probe::Yes) {
                if let Some(id) = item.path.strip_prefix("simruntime://") {
                    if crate::providers::simulator_runtime_exists(id) == Some(false) {
                        return Err(GONE.into());
                    }
                }
            }
            match probe {
                crate::util::Probe::Yes => {}
                crate::util::Probe::No(msg) if msg.is_empty() => return Err(format!("`{}` failed", shown(&argv))),
                crate::util::Probe::No(msg) => return Err(format!("`{}` failed: {}", shown(&argv), msg)),
                crate::util::Probe::Unknown(why) => return Err(why),
            }
            if docker_cache {
                // The selected builder may differ from the daemon in system df. Never
                // record the scan's upper bound as if Docker had actually freed it.
                return match crate::providers::docker_prune_total(&stdout) {
                    Some(n) => {
                        notes.push(format!("Docker reported {} freed", crate::util::bytes(n)));
                        Ok(Some(n))
                    }
                    None => {
                        notes.push("Docker did not report a prune total. Freed space unknown, counted as zero.".into());
                        Ok(Some(0))
                    }
                };
            }
            let after = measure(item);
            let freed = match (item.meta.get("measure").and_then(|m| m.as_str()), before, after) {
                (Some("purgeable"), Some(b), Some(a)) => Some(a.saturating_sub(b)),
                (_, Some(b), Some(a)) => Some(b.saturating_sub(a)),
                _ => None,
            };
            if let Some(f) = freed {
                notes.push(format!("measured {} freed", crate::util::bytes(f)));
            }
            Ok(freed)
        }
        ActionKind::WorktreeRemove => {
            *erasing = remove_worktree(item, cat, opts, notes)?;
            Ok(None)
        }
    }
}

/// A Docker item's command, run only when the daemon the CLI points at is still the one the
/// scan measured and the command is pinned to it. No placeholders: the endpoint goes as is.
fn docker_argv(item: &Item, probe: Option<&[String]>) -> Result<Vec<String>, String> {
    let target = crate::providers::saved_docker_target(item)?;
    let prefix = target.prefix()?;
    let command = pinned_docker_argv(item.action.command.clone().ok_or("no command")?, &prefix)?;
    let argv = if let Some(args) = probe {
        // A rule override can change the probe's target even during a dry run.
        let mut probe = prefix.clone();
        probe.extend_from_slice(&args[1..]);
        pinned_docker_argv(probe, &prefix)?
    } else {
        command
    };
    target.confirm(&prefix[0])?;
    Ok(argv)
}

/// Use the Docker executable that just confirmed the target. Older scans saved
/// only its name. A scan that saved a path requires the very same path.
pub(crate) fn pinned_docker_argv(mut argv: Vec<String>, pinned: &[String]) -> Result<Vec<String>, String> {
    if pinned.len() != 3 || argv.len() <= pinned.len() || argv[1..pinned.len()] != pinned[1..] {
        return Err("Docker command does not match the reviewed target. Run a full scan and review the new preview.".into());
    }
    if argv[0] != "docker" && argv[0] != pinned[0] {
        return Err("Docker executable changed. Run a full scan and review the new preview.".into());
    }
    argv[0].clone_from(&pinned[0]);
    for (i, arg) in argv.iter().enumerate().skip(pinned.len()) {
        // The global -D (debug) flag can share an argument with a selector.
        let short = arg.strip_prefix('-').is_some_and(|s| s.trim_start_matches('D').starts_with(['c', 'H']));
        if matches!(arg.split('=').next(), Some("--context" | "--host" | "--config")) || short {
            return Err("Docker command overrides the reviewed target. Run a full scan and review the new preview.".into());
        }
        if arg.starts_with("--builder=") || arg == "--builder" && argv.get(i + 1) != pinned.get(2) {
            return Err("Docker builder does not match the reviewed context. Run a full scan and review the new preview.".into());
        }
    }
    Ok(argv)
}

/// The command an item runs, with {path}, {id} and {name} filled in. Never through a shell.
pub fn command_argv(item: &Item) -> Option<Vec<String>> {
    let cmd = item.action.command.clone()?;
    Some(
        cmd.iter()
            .map(|a| {
                a.replace("{path}", &item.path)
                    .replace("{id}", item.meta.get("udid").and_then(|v| v.as_str()).unwrap_or(&item.id))
                    .replace("{name}", &item.name)
            })
            .collect(),
    )
}

/// A command for messages: the tool's name, not its full path.
fn shown(argv: &[String]) -> String {
    crate::util::shown_command(argv)
}

/// What an item's `measure` hint says to look at: its folder's size, or free disk space.
fn measure(item: &Item) -> Option<u64> {
    match item.meta.get("measure").and_then(|m| m.as_str())? {
        "path" => Some(
            crate::fsutil::SizeCtx::default()
                .size_path(Path::new(&item.path), &Default::default())
                .map_or(0, |s| s.0.bytes),
        ),
        "purgeable" => Some(crate::fsutil::disk_info(&home()).free),
        _ => None,
    }
}

/// The rule's probe must say yes before its command runs. Three answers: yes runs, no and
/// "could not tell" (error, timeout, tool missing) both skip, with the reason.
pub fn probe_ok(item: &Item, cat: &Catalog) -> Result<(), String> {
    if item.action.kind != ActionKind::Command {
        return Ok(());
    }
    let Some(probe) = cat.rule(&item.rule).and_then(|r| r.probe.clone()).filter(|p| !p.is_empty()) else { return Ok(()) };
    // A Docker probe asks the daemon the scan measured, and only while the CLI still points at it.
    let docker = item.path.starts_with("docker://") && Path::new(&probe[0]).file_name().and_then(|n| n.to_str()) == Some("docker");
    let argv = if docker {
        docker_argv(item, Some(&probe))?
    } else {
        let mut argv = probe.clone();
        if let Some(bin) = crate::util::which(&argv[0]) {
            argv[0] = bin.to_string_lossy().to_string();
        }
        argv
    };
    // A custom Docker probe may use Buildx, which has its own builder selection.
    let env = docker.then(|| ("BUILDX_BUILDER", argv[2].as_str()));
    let options = crate::util::ProbeOptions { env: env.as_slice(), pinned: docker, ..Default::default() };
    match crate::util::run_probe_capture(&argv, None, PROBE_TIMEOUT_SECS, options) {
        crate::util::Probe::Yes => Ok(()),
        crate::util::Probe::No(msg) => Err(format!(
            "`{}` said no{}; skipped",
            probe.join(" "),
            if msg.is_empty() { String::new() } else { format!(" ({})", msg) }
        )),
        crate::util::Probe::Unknown(why) => Err(format!("could not tell whether `{}` is ready ({}); skipped to be safe", probe.join(" "), why)),
    }
}

/// How long a probe may take before poo treats it as "could not tell".
const PROBE_TIMEOUT_SECS: u64 = 30;

/// Why `clean` would refuse an item before looking at the moment (running processes,
/// guards, probes): report-only, the tier limit, each risk against the mode, and the floor.
/// Plans use it too, so a plan lists only what `clean` with the same flags would clean.
pub fn admit_static(item: &Item, cat: &Catalog, mode: RiskLevel, max_tier: Option<Tier>, allowed_roots: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut warnings = vec![];
    // Report-only items are never cleaned, in any mode.
    let rule = cat.rule(&item.rule);
    if item.report_only || rule.is_some_and(|r| r.report_only) {
        return Err(report_only_message(item));
    }
    if let Some(blocked) = item.risks.iter().find(|r| r.tag == "protected-contents") {
        return Err(blocked.message.clone());
    }
    // A cached report can predate a rule split. Session data moved out of
    // a scratch rule, for example, has lost that rule's approval.
    if let Some(r) = rule.filter(|r| r.kind == RuleKind::Path) {
        let p = Path::new(&item.path);
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let base = if r.each { p.parent() } else { Some(p) };
        if r.path_excluded(p) || r.exclude.matches(&name) || (r.each && name == ".DS_Store")
            || !base.is_some_and(|b| r.paths.iter().any(|pattern| crate::fsutil::matches_path_glob(&expand(pattern), b))) {
            return Err("this path is no longer covered by its rule. Scan again".into());
        }
    }
    // A Docker item from a scan that did not record its daemon (an older report) is refused.
    if item.path.starts_with("docker://") && item.action.kind == ActionKind::Command {
        crate::providers::saved_docker_target(item)?;
    }
    if let Some(limit) = max_tier {
        // The default limit (warm) is what --include-in-use lifts. A lower one was set on
        // purpose (--max-tier, an agent's autonomy tier, a schedule's cap) and holds in every mode.
        let lifts = limit.rank() >= Tier::Warm.rank();
        if item.tier.rank() > limit.rank() && (mode == RiskLevel::Standard || !lifts) {
            // One that only the dangerous mode cleans says so now, not one flag at a time.
            if let Some(r) = item.risks.iter().filter(|r| lifts && r.level > RiskLevel::Force).max_by_key(|r| r.level) {
                return Err(format!("{} (needs {})", r.message, r.level.flag()));
            }
            let what = match item.tier {
                Tier::Hot if lifts => "in use right now".to_string(),
                Tier::Review if lifts => "marked check first".to_string(),
                Tier::Protected if lifts => "kept".to_string(),
                t => format!("{} is above this run's limit ({})", t.label(), limit.label()),
            };
            return Err(if lifts { format!("{}; add --include-in-use to clean it anyway", what) } else { what });
        }
    }
    for r in &item.risks {
        if r.level > mode {
            return Err(format!("{} (needs {})", r.message, r.level.flag()));
        }
        if r.level > RiskLevel::Standard {
            warnings.push(format!("{}: {}", r.tag, r.message));
        }
    }
    warnings.extend(floor_check_rule(item, rule, mode, allowed_roots)?);
    Ok(warnings)
}

/// Why an item cannot be cleaned in this mode, or the warnings accepted to clean it.
pub fn admit(item: &Item, cat: &Catalog, opts: &CleanOptions, procs_list: &[Proc]) -> Result<Vec<String>, String> {
    // Snapshots are backups: never removed by a schedule or a hook, only when someone asks.
    let snapshot_cmd = item.action.command.as_ref().is_some_and(|c| c.iter().any(|a| a == "deletelocalsnapshots"));
    let report_only = item.report_only || cat.rule(&item.rule).is_some_and(|r| r.report_only);
    if snapshot_cmd && !report_only && (opts.actor.starts_with("schedule") || opts.actor.starts_with("hook")) {
        return Err("Time Machine snapshots are only removed when you ask, never on a schedule".into());
    }
    // Check-first and kept items (simulator runtimes, SDKs, models, data) are only removed
    // when someone picks them: never by a schedule or a hook, whatever plan or mode it runs.
    let scheduled = opts.actor.starts_with("schedule") || opts.actor.starts_with("hook");
    if matches!(item.tier, Tier::Review | Tier::Protected) && scheduled {
        return Err(format!("{}; only removed when you pick it, never on a schedule", if item.tier == Tier::Review { "marked check first" } else { "kept" }));
    }
    // Your own lists, as they are now.
    if !opts.safety.is_empty() {
        let tags = cat.rule(&item.rule).map(|r| r.tags.as_slice()).unwrap_or(&[]);
        let subject = crate::safety::Subject::of(item, tags);
        if let Some(why) = opts.safety.kept(&subject) {
            if opts.mode < RiskLevel::Danger || scheduled {
                return Err(format!("{} (safety.keep; needs --dangerously-include-protected)", why));
            }
        }
        if let Some(why) = opts.safety.check_first(&subject) {
            if scheduled || opts.unattended {
                return Err(format!("{}; only removed when someone picks it (safety.check_first)", why));
            }
            if opts.mode < RiskLevel::Force {
                return Err(format!("{} (safety.check_first; needs --include-in-use)", why));
            }
        }
    }
    let mut warnings = admit_static(item, cat, opts.mode, opts.max_tier, &opts.allowed_roots)?;
    // Nobody picked it: the limit holds whatever mode was asked for, warm included.
    if let (true, Some(limit)) = (opts.unattended, opts.max_tier) {
        if item.tier.rank() > limit.rank() {
            return Err(format!("{} is above this run's limit ({}); only removed when someone picks it", item.tier.label(), limit.label()));
        }
    }
    item_mount_check(item)?;
    if !item.path.contains("://") {
        check_orphan(item, cat)?;
        if let Some(rule) = cat.rule(&item.rule) {
            let orphan = item.meta.get("orphan_root").and_then(|v| v.as_str()).map(Path::new);
            // A container can acquire a private cache after the scan. Always
            // walk it again here, even when the user accepted all warnings.
            let path = Path::new(&item.path);
            check_container(rule, path, item.meta.get("inner"))?;
            artifact_index_check(rule, path, orphan, || crate::hints::tracked_in_checkout(path, orphan))?;
            if rule.kind == RuleKind::Artifact && item.meta.contains_key("checkout_head") {
                let wt = Path::new(item.project.as_deref().ok_or("missing checkout path")?);
                checkout_check(item, wt)?;
            }
        }
        if let Err(e) = still_matches(item, cat) {
            // An ignored folder or a cache recognized solely by its contents
            // could now contain a person's work, even at the identical path.
            if opts.mode < RiskLevel::Danger || e == "no longer exists"
                || cat.rule(&item.rule).is_some_and(|r| r.ignored || r.provider.as_deref() == Some("go-build-cache")) {
                return Err(e);
            }
            warnings.push(e);
        }
    }
    if let Err(e) = run_guards(item, cat, procs_list) {
        if opts.mode < RiskLevel::Danger {
            return Err(format!("{} (needs --dangerously-include-protected)", e));
        }
        warnings.push(e);
    }
    // An app the rule names, started since the scan: same level as the scan's risk.
    let running_app = cat.rule(&item.rule).and_then(|r| r.running_apps.iter().find(|a| procs_list.iter().any(|p| &p.name == *a)));
    if let Some(app) = running_app {
        let e = format!("{} is open and may rewrite or crash on a missing cache", app);
        if opts.mode < RiskLevel::Danger {
            return Err(format!("{} (needs --dangerously-include-protected)", e));
        }
        warnings.push(format!("app-running: {}", e));
    }
    // A program started from inside it since the scan.
    if !item.path.contains("://") {
        if let Some(p) = crate::procs::running_from(procs_list, Path::new(&item.path)) {
            let e = format!("{} (pid {}) runs a program from here; deleting it breaks that process", p.name, p.pid);
            if opts.mode < RiskLevel::Danger {
                return Err(format!("{} (needs --dangerously-include-protected)", e));
            }
            warnings.push(format!("app-running: {}", e));
        }
    }
    if let Some(rule) = cat.rule(&item.rule) {
        warnings.extend(crate::credentials::admit(item, rule, opts)?);
    }
    if item.action.kind == ActionKind::WorktreeRemove {
        warnings.extend(worktree_admit(item, cat, opts, procs_list)?);
    }
    // Used since the scan measured it: the report may be minutes old. Last, as it walks it.
    warnings.extend(crate::recent::admit(item, cat.rule(&item.rule), opts)?);
    Ok(warnings)
}

/// A clean cancelled before it started (while waiting for another clean): nothing done.
pub fn not_started(opts: &CleanOptions) -> CleanResult {
    let free = crate::fsutil::disk_info(&home()).free;
    CleanResult {
        cancelled: true,
        background_delete: false,
        erasing_bytes: 0,
        dry_run: opts.dry_run,
        mode: opts.mode,
        freed_bytes: 0,
        cleaned: 0,
        skipped: 0,
        failed: 0,
        disk_free_before: free,
        disk_free_after: free,
        results: vec![],
        snapshot_note: None,
        read_only: None,
    }
}

pub fn clean(items: &[Item], cat: &Catalog, opts: &CleanOptions) -> CleanResult {
    clean_with(items, cat, opts, None)
}

pub fn clean_with(items: &[Item], cat: &Catalog, opts: &CleanOptions, progress: Option<&dyn Fn(&CleanProgress)>) -> CleanResult {
    // Windows: every item is refused before anything runs (no staging recovery, no backup,
    // no command). The floor refuses there too, for callers that skip this function.
    if cfg!(windows) {
        let results: Vec<ItemResult> = items
            .iter()
            .map(|i| ItemResult {
                id: i.id.clone(),
                path: i.path.clone(),
                name: i.name.clone(),
                status: "skipped".into(),
                bytes: i.total_bytes,
                reason: Some(NOT_ON_WINDOWS.into()),
                warnings: vec![],
                notes: vec![],
            })
            .collect();
        return CleanResult { cancelled: false, skipped: results.len(), results, ..not_started(opts) };
    }
    let forced;
    let opts = if read_only() && !opts.dry_run {
        forced = CleanOptions { dry_run: true, ..opts.clone() };
        &forced
    } else {
        opts
    };
    let total_count = items.len();
    let total_bytes = crate::plan::freed_total(&items.iter().collect::<Vec<_>>());
    let mut cancelled = false;
    let started = now();
    if !opts.dry_run {
        crate::backup::enforce(&opts.backup, &opts.actor);
        // Folders an interrupted clean moved aside go back (or to the reaper) first.
        crate::delete::recover_staging();
    }
    // Hints turned off since this process loaded its catalog (a long-running MCP server or
    // app session) are off for this clean too. Turning them on takes a reload.
    if crate::hints::enabled() && !crate::config::Config::load().is_ok_and(|c| c.hints.enabled) {
        crate::hints::set_enabled(false);
    }
    let before = crate::fsutil::disk_info(&home()).free;
    // Unknown means skip: without the process list poo cannot tell whether a build or an
    // app is using an item.
    let procs_known = procs::try_list();
    let mut procs_unknown = procs_known.is_none();
    let mut procs_list = procs_known.unwrap_or_default();
    // A long clean lists processes again, so a build started meanwhile is still seen.
    let mut procs_at = Instant::now();
    let mut results: Vec<ItemResult> = vec![];
    let mut freed = 0u64;
    let mut erasing_bytes = 0u64;
    // Always see the result for a selected child before considering an
    // enclosing worktree, including an orphan removed as a plain folder.
    let mut ordered: Vec<&Item> = items.iter().collect();
    ordered.sort_by_key(|i| std::cmp::Reverse(i.path.len()));
    for item in ordered {
        if CANCEL.load(std::sync::atomic::Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if let Some(cb) = progress {
            cb(&CleanProgress { event: "clean-progress", done: results.len(), total: total_count, freed_bytes: freed, total_bytes, current: item.name.clone(), status: "working".into() });
        }
        let mut res = ItemResult {
            id: item.id.clone(),
            path: item.path.clone(),
            name: item.name.clone(),
            status: "skipped".into(),
            bytes: item.total_bytes,
            reason: None,
            warnings: vec![],
            notes: vec![],
        };
        if item.takes_nested() {
            let prefix = format!("{}/", item.path);
            for child in results.iter().filter(|r| r.path.starts_with(&prefix)) {
                if matches!(child.status.as_str(), "cleaned" | "would-clean") {
                    res.bytes = res.bytes.saturating_sub(child.bytes);
                } else {
                    res.reason = Some(format!("kept because the selected item inside it was not cleaned: {}", child.name));
                    break;
                }
            }
            if res.reason.is_some() {
                results.push(res);
                continue;
            }
        }
        if procs_at.elapsed() >= std::time::Duration::from_secs(2) {
            let fresh = procs::try_list();
            procs_unknown = fresh.is_none();
            procs_list = fresh.unwrap_or_default();
            procs_at = Instant::now();
        }
        let admitted = if procs_unknown {
            Err("could not read the list of running processes, so poo cannot tell whether something is using this; skipped to be safe".to_string())
        } else {
            admit(item, cat, opts, &procs_list)
        };
        match admitted {
            Err(e) => {
                let unsure = e.contains("could not tell") || procs_unknown;
                if !opts.dry_run && unsure {
                    crate::telemetry::clean_skipped(item, &e, opts);
                }
                res.reason = Some(e);
                if !opts.dry_run && unsure {
                    log_result(item, &mut res, opts);
                }
                results.push(res);
                continue;
            }
            Ok(w) => res.warnings = w,
        }
        if let Err(e) = probe_ok(item, cat) {
            let unsure = e.contains("could not tell");
            if !opts.dry_run && unsure {
                crate::telemetry::clean_skipped(item, &e, opts);
            }
            res.reason = Some(e);
            if !opts.dry_run && unsure {
                log_result(item, &mut res, opts);
            }
            results.push(res);
            continue;
        }
        if opts.dry_run {
            res.status = "would-clean".into();
            freed += res.bytes;
            results.push(res);
            continue;
        }
        let mut notes = vec![];
        let mut erasing = false;
        match perform(item, cat, opts, &mut notes, &mut erasing) {
            // The owner's command ran but its folder did not shrink: what is left is what the
            // tool keeps on purpose (Homebrew keeps recent downloads). Not a clean, and not a
            // failure; the item stays listed with the reason.
            Ok(Some(0)) if item.total_bytes > 0 && item.meta.get("measure").and_then(|m| m.as_str()) == Some("path") => {
                let cmd = command_argv(item).map(|a| shown(&a)).unwrap_or_else(|| "its command".into());
                let why = format!("`{}` ran but removed nothing; what is left is what the tool keeps for now", cmd);
                // Until the folder grows, scans stop offering what the tool will not let go.
                remember_kept(&item.path, item.total_bytes, &cmd);
                res.bytes = 0;
                res.reason = Some(why);
            }
            Ok(measured) => {
                if let Some(m) = measured {
                    res.bytes = m;
                }
                res.status = "cleaned".into();
                forget_kept(&item.path);
                freed += res.bytes;
                if erasing {
                    erasing_bytes += res.bytes;
                }
            }
            Err(e) if e == GONE => {
                res.bytes = 0;
                res.reason = Some(e);
            }
            Err(e) => {
                crate::telemetry::clean_failed(item, &e, opts);
                res.status = "failed".into();
                res.reason = Some(e);
            }
        }
        res.notes = notes;
        if res.reason.as_deref() != Some(GONE) {
            log_result(item, &mut res, opts);
        }
        results.push(res);
    }
    if let Some(cb) = progress {
        let status = if cancelled { "cancelled" } else { "done" };
        cb(&CleanProgress { event: "clean-progress", done: results.len(), total: total_count, freed_bytes: freed, total_bytes, current: String::new(), status: status.into() });
    }
    if !opts.dry_run {
        // New backups may push past the budget; the ones this clean made stay (it just said so).
        crate::backup::enforce_keeping(&opts.backup, started, &opts.actor);
    }
    // A detached reaper erases what this clean (or an interrupted earlier one) buried.
    let graveyard_busy = !opts.dry_run && opts.background_delete && !crate::delete::pending().is_empty();
    if graveyard_busy {
        crate::delete::spawn_reaper();
    }
    let after = crate::fsutil::disk_info(&home()).free;
    let cleaned_bytes: u64 = results.iter().filter(|r| r.status == "cleaned").map(|r| r.bytes).sum();
    // Bytes the reaper is still erasing cannot show up as free space yet.
    let erased_bytes = cleaned_bytes.saturating_sub(erasing_bytes);
    let snapshot_note = (!opts.dry_run && erased_bytes > 2_000_000_000 && after < before + erased_bytes / 4)
        .then(snapshot_hint)
        .flatten();
    CleanResult {
        cancelled,
        background_delete: graveyard_busy,
        erasing_bytes,
        dry_run: opts.dry_run,
        mode: opts.mode,
        freed_bytes: freed,
        cleaned: results.iter().filter(|r| r.status == "cleaned" || r.status == "would-clean").count(),
        skipped: results.iter().filter(|r| r.status == "skipped").count(),
        failed: results.iter().filter(|r| r.status == "failed").count(),
        disk_free_before: before,
        disk_free_after: after,
        results,
        snapshot_note,
        read_only: (read_only() && opts.dry_run).then(|| READ_ONLY_NOTE.to_string()),
    }
}

/// Local Time Machine snapshots keep deleted files on disk until macOS thins them.
pub fn snapshot_hint() -> Option<String> {
    let out = run_capture(&["tmutil", "listlocalsnapshots", "/"], 10)?;
    snapshot_hint_for(&out)
}

/// Only Time Machine snapshots count: macOS update snapshots (com.apple.os.update-*) are
/// not thinned by tmutil, so naming them would point at a command that frees nothing.
fn snapshot_hint_for(listing: &str) -> Option<String> {
    let n = crate::providers::snapshots::parse_tmutil(listing).len();
    (n > 0).then(|| {
        format!(
            "Free space grew less than expected. {} may still hold deleted files until macOS thins them. To reclaim it now: tmutil thinlocalsnapshots / 999999999999 4",
            crate::util::plural(n as u64, "local Time Machine snapshot")
        )
    })
}

#[cfg(test)]
#[test]
fn docker_commands_match_the_pinned_program_and_context() {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let pinned = v(&["/usr/local/bin/docker", "--context", "default"]);
    // As 0.1.24 stored it, and as 0.1.25's scan stores it (the docker it found, by full path).
    assert_eq!(pinned_docker_argv(v(&["docker", "--context", "default", "builder", "prune", "-f"]), &pinned).unwrap()[0], pinned[0]);
    assert!(pinned_docker_argv(v(&["/usr/local/bin/docker", "--context", "default", "image", "prune", "-a", "-f"]), &pinned).is_ok());
    // Another program, another context, no context, or nothing to run.
    for bad in [
        v(&["/tmp/not-docker", "--context", "default", "image", "prune"]),
        v(&["/tmp/docker", "--context", "default", "image", "prune"]),
        v(&["/usr/local/bin/docker", "--context", "remote", "image", "prune"]),
        v(&["docker", "--context", "default", "--context=remote", "image", "prune"]),
        v(&["docker", "--context", "default", "--config", "/other", "image", "prune"]),
        v(&["docker", "--context", "default", "-c", "another", "image", "prune"]),
        v(&["docker", "--context", "default", "-Dcanother", "info"]),
        v(&["docker", "--context", "default", "-DH", "unix:///other.sock", "info"]),
        v(&["docker", "--context", "default", "builder", "prune", "--builder", "another"]),
        v(&["docker", "--context", "default", "builder", "prune", "--builder=another"]),
        v(&["/usr/local/bin/docker", "image", "prune", "-a", "-f"]),
        v(&["/usr/local/bin/docker", "--context", "default"]),
    ] {
        assert!(pinned_docker_argv(bad.clone(), &pinned).is_err(), "{:?}", bad);
    }
}

#[cfg(test)]
#[test]
fn external_volume_roots_are_folders_on_a_non_boot_volume() {
    let (boot, ext) = (16777229, 16777240);
    let on = |p: &str, dev| on_external_volume(Path::new(p), dev, &[boot]);
    assert!(on("/Volumes/Storage/dev", ext));
    assert!(on("/Volumes/Storage/dev/apps", ext));
    // The boot disk under another name, or a folder made under /Volumes while nothing is mounted.
    assert!(!on("/Volumes/Storage/dev", boot));
    assert!(!on("/Volumes/Macintosh HD/Users/me/dev", boot));
    // The volume itself, /Volumes, and anything else outside home.
    assert!(!on("/Volumes/Storage", ext));
    assert!(!on("/Volumes", ext));
    assert!(!on("/", ext));
    for p in ["/opt/dev", "/usr/local/dev", "/private/var/dev", "/Library/dev", "/Users/Shared/dev"] {
        assert!(!on(p, ext), "{}", p);
    }
    // Exact case, no `..`, absolute only.
    assert!(!on("/volumes/Storage/dev", ext));
    assert!(!on("/Volumes/Storage/../../opt/dev", ext));
    assert!(!on("Volumes/Storage/dev", ext));
}

#[cfg(test)]
#[test]
fn snapshot_hint_counts_only_time_machine_snapshots() {
    let updates = "Snapshots for disk /:\ncom.apple.os.update-5D8B1E2C\ncom.apple.os.update-9A0F3B7D\n";
    assert_eq!(snapshot_hint_for(updates), None);
    let mixed = format!("{}com.apple.TimeMachine.2026-12-05-101500.local\n", updates);
    assert!(snapshot_hint_for(&mixed).unwrap().contains("1 local Time Machine snapshot may"));
}

/// How long a folder whose owner's command removed nothing stays off the offer list.
pub const KEPT_FOR: i64 = 7 * 86400;

/// A folder its owner's clean command ran on and left as it was.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct Kept {
    pub at: i64,
    pub bytes: u64,
    /// The command, as shown (`brew cleanup --prune=14`).
    pub command: String,
}

impl Kept {
    /// Still kept: recent, and the folder has not grown past what the tool left (10% slack).
    pub fn holds(&self, bytes_now: u64, now: i64) -> bool {
        now - self.at < KEPT_FOR && bytes_now <= self.bytes + self.bytes / 10
    }
}

fn kept_file() -> PathBuf {
    state_dir().join("kept-by-tool.json")
}

/// Folders, by path, whose owner's command last removed nothing.
pub fn kept_by_tool() -> std::collections::HashMap<String, Kept> {
    std::fs::read(kept_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_kept(m: &std::collections::HashMap<String, Kept>) {
    let f = kept_file();
    let _ = std::fs::create_dir_all(f.parent().unwrap());
    if let Ok(data) = serde_json::to_vec(m) {
        let _ = crate::util::replace_file(&f, data);
    }
}

fn remember_kept(path: &str, bytes: u64, command: &str) {
    let mut m = kept_by_tool();
    let t = now();
    m.retain(|_, k| t - k.at < KEPT_FOR);
    m.insert(path.to_string(), Kept { at: t, bytes, command: command.to_string() });
    save_kept(&m);
}

fn forget_kept(path: &str) {
    let mut m = kept_by_tool();
    if m.remove(path).is_some() {
        save_kept(&m);
    }
}

/// The history moves aside past this size, replacing the part moved before: at least this
/// much of the latest is always there, and never much more than twice it.
pub const HISTORY_BYTES: u64 = 5_000_000;

/// The history's two files, newest first.
fn history_files() -> [PathBuf; 2] {
    ["history.jsonl", "history.old.jsonl"].map(|n| state_dir().join(n))
}

/// Appends one line in a single write, so cleans running side by side never interleave.
pub(crate) fn append_history(line: &serde_json::Value) -> std::io::Result<()> {
    let [p, old] = history_files();
    std::fs::create_dir_all(p.parent().unwrap())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&p)?;
    f.write_all(format!("{}\n", line).as_bytes())?;
    // A rename loses no line another clean is appending. Ask the path again under the lock:
    // moving the short file that follows would drop everything before it.
    let full = |m: std::io::Result<std::fs::Metadata>| m.is_ok_and(|m| m.len() > HISTORY_BYTES);
    if full(f.metadata()) && crate::util::try_lock(&f) && full(std::fs::metadata(&p)) {
        let _ = std::fs::rename(&p, &old);
    }
    Ok(())
}

/// The trace of one item poo acted on: what it did and the evidence it went by, so a wrong
/// or surprising delete can be explained once the item and the report that listed it are gone.
/// Cleans carry no `status`. Every other line has one, with zero bytes: a failure, or an item
/// left because a probe or guard could not answer.
fn log_result(item: &Item, res: &mut ItemResult, opts: &CleanOptions) {
    use serde_json::json;
    let cleaned = res.status == "cleaned";
    let action = if opts.trash && item.action.kind == ActionKind::Delete { ActionKind::Trash } else { item.action.kind };
    let mut line = json!({
        "at": now(),
        "version": crate::VERSION,
        "actor": opts.actor,
        "mode": opts.mode,
        "id": item.id,
        "path": item.path,
        "name": item.name,
        "rule": item.rule,
        "bucket": item.bucket,
        "tier": item.tier,
        "bytes": if cleaned { res.bytes } else { 0 },
        "action": action,
        "why": item.reasons,
        "notes": res.notes,
    });
    let mut add = |key: &str, v: serde_json::Value| {
        if !v.is_null() {
            line[key] = v;
        }
    };
    if !cleaned {
        add("status", json!(res.status));
    }
    add("reason", json!(res.reason));
    add("last_used", json!(item.last_used));
    if !res.warnings.is_empty() {
        add("accepted", json!(res.warnings));
    }
    if opts.unattended {
        add("unattended", json!(true));
    }
    match action {
        ActionKind::Command => add("command", json!(command_argv(item))),
        // What `git worktree add` needs, for a removal that had nothing to back up.
        ActionKind::WorktreeRemove => {
            add("repo", json!(item.repo));
            add("branch", json!(item.meta.get("branch")));
            add("head", json!(item.meta.get("checkout_head")));
        }
        _ => {}
    }
    if let Err(e) = append_history(&line) {
        res.notes.push(format!("not in `poo history`: {}", e));
    }
}

fn read_history() -> impl Iterator<Item = serde_json::Value> {
    history_files().into_iter().flat_map(|p| {
        let text = std::fs::read_to_string(p).unwrap_or_default();
        text.lines().rev().map(String::from).collect::<Vec<_>>()
    }).filter_map(|l| serde_json::from_str(&l).ok())
}

/// What poo did, newest first.
pub fn history(limit: usize) -> Vec<serde_json::Value> {
    read_history().take(limit).collect()
}

/// What poo did to one item id, or at a path: that path, anything inside it, and any folder
/// above it that went as a whole. The path is usually gone, so only what is left of it resolves.
pub fn history_of(key: &str, limit: usize) -> Vec<serde_json::Value> {
    let asked = if key.contains("://") { PathBuf::from(key) } else { std::path::absolute(expand(key)).unwrap_or_else(|_| expand(key)) };
    let path = asked
        .ancestors()
        .find_map(|a| Some(crate::util::canonicalize(a).ok()?.join(asked.strip_prefix(a).ok()?)))
        .unwrap_or_else(|| asked.clone());
    // An id is not also a name in the current folder.
    let is_id = read_history().any(|e| e["id"] == key);
    read_history()
        .filter(|e| {
            let at = Path::new(e["path"].as_str().unwrap_or_default());
            if is_id { e["id"] == key } else { !at.as_os_str().is_empty() && (at.starts_with(&path) || path.starts_with(at)) }
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn mount_table_escapes_are_read() {
        assert_eq!(super::unescape_mount("/home/a\\040b/c\\011d"), "/home/a b/c\td");
        assert_eq!(super::unescape_mount("/x\\134y"), "/x\\y");
        // Not an escape: kept as written.
        assert_eq!(super::unescape_mount("/x\\9y\\04"), "/x\\9y\\04");
        assert_eq!(super::unescape_mount("/x\\777"), "/x\\777");
    }
}
