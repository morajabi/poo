use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Persist Homebrew's upgrade-stable link only if it selects this installation.
pub(crate) fn poo_bin() -> std::io::Result<PathBuf> {
    Ok(stable_bin(std::env::current_exe()?.canonicalize()?))
}

pub(crate) fn poo_command() -> String {
    poo_bin()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "poo".into())
}

pub(crate) fn brew_link(exe: &Path) -> Option<PathBuf> {
    let formula = exe.ancestors().nth(3)?;
    if !exe.ends_with("bin/poo") || !formula.ends_with("Cellar/poo") {
        return None;
    }
    Some(formula.parent()?.parent()?.join("bin/poo"))
}

fn stable_bin(exe: PathBuf) -> PathBuf {
    let Some(link) = brew_link(&exe) else { return exe };
    if link.canonicalize().ok().as_ref() == Some(&exe) { link } else { exe }
}

/// "1 item", "3 items".
pub fn plural(n: u64, one: &str) -> String {
    format!("{} {}{}", n, one, if n == 1 { "" } else { "s" })
}

pub fn home() -> PathBuf {
    let var = std::env::var_os("HOME");
    // Windows sets USERPROFILE; HOME only when a test or Git Bash sets it.
    #[cfg(windows)]
    let var = var.or_else(|| std::env::var_os("USERPROFILE"));
    var.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `std::fs::canonicalize`, but on Windows without the `\\?\` prefix on a drive path
/// (`C:\Users\me`, not `\\?\C:\Users\me`), so roots, report paths and the home folder
/// compare and read the same.
pub fn canonicalize(p: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let c = std::fs::canonicalize(p)?;
    #[cfg(windows)]
    if let Some(rest) = c.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if rest.as_bytes().get(1) == Some(&b':') {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(c)
}

/// Folders only Full Disk Access can list, in the order they are tried. macOS 27 no longer
/// has the per-user TCC folder, so the ones after it carry the check there.
pub const FULL_DISK_ACCESS_PROBES: [&str; 4] =
    ["Library/Application Support/com.apple.TCC", "Library/Safari", "Library/Mail", "Library/Messages"];

/// Whether this process has Full Disk Access: the first probe folder that exists decides,
/// since the grant covers all of them at once. Never prompts.
pub fn has_full_disk_access() -> bool {
    full_disk_access_in(&home())
}

fn full_disk_access_in(home: &Path) -> bool {
    for rel in FULL_DISK_ACCESS_PROBES {
        match std::fs::read_dir(home.join(rel)) {
            Ok(_) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
#[test]
fn full_disk_access_skips_missing_probe_folders() {
    let home = std::env::temp_dir().join(format!("poo-fda-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    assert!(!full_disk_access_in(&home));
    // No TCC folder (macOS 27), but a readable Safari folder still answers.
    std::fs::create_dir_all(home.join("Library/Safari")).unwrap();
    assert!(full_disk_access_in(&home));
    std::fs::remove_dir_all(&home).unwrap();
}

/// The per-user cache folder macOS keeps next to $TMPDIR (/var/folders/../C).
pub fn darwin_user_cache_dir() -> Option<PathBuf> {
    let tmp = std::env::var("TMPDIR").ok()?;
    let t = PathBuf::from(tmp.trim_end_matches('/'));
    if t.file_name()? != "T" {
        return None;
    }
    let c = t.parent()?.join("C");
    c.is_dir().then_some(c)
}

/// Expands `~`, `$HOME`, `$TMPDIR` and `$DARWIN_USER_CACHE_DIR` at the start of a path.
pub fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("$DARWIN_USER_CACHE_DIR") {
        if let Some(c) = darwin_user_cache_dir() {
            return PathBuf::from(format!("{}{}", c.display(), rest));
        }
        return PathBuf::from("/nonexistent-darwin-user-cache-dir");
    }
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    let tmp = tmp.trim_end_matches('/').to_string();
    if path == "~" {
        return home();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home().join(rest);
    }
    if let Some(rest) = path.strip_prefix("$HOME") {
        return PathBuf::from(format!("{}{}", home().display(), rest));
    }
    if let Some(rest) = path.strip_prefix("$TMPDIR") {
        return PathBuf::from(format!("{}{}", tmp, rest));
    }
    PathBuf::from(path)
}

/// Shortens a path for display by replacing the home prefix with `~`.
pub fn tilde(path: &Path) -> String {
    let h = home();
    if let Ok(rest) = path.strip_prefix(&h) {
        if rest.as_os_str().is_empty() {
            return "~".into();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn system_time_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Decimal units, matching Finder and `df -H`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B", n)
    } else if v >= 100.0 {
        format!("{:.0} {}", v, UNITS[i])
    } else if v >= 10.0 {
        format!("{:.1} {}", v, UNITS[i])
    } else {
        format!("{:.2} {}", v, UNITS[i])
    }
}

/// "frees at least X", when the space sure to come back reads differently from the size.
pub fn bound(size: u64, frees: u64) -> Option<String> {
    (bytes(size) != bytes(frees)).then(|| format!("frees at least {}", bytes(frees)))
}

pub fn plan_size(size: u64, frees: u64) -> String {
    match bound(size, frees) {
        Some(text) => format!("{} · {text}", bytes(size)),
        None => bytes(size),
    }
}

pub fn freed_size(size: u64, frees: u64) -> String {
    let (size, frees) = (bytes(size), bytes(frees));
    if size == frees { size } else { format!("at least {frees} of {size}") }
}

/// Parses sizes like `20G`, `1.5GB`, `500M`, `2048` (bytes).
pub fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_uppercase().replace(' ', "");
    let (num, unit): (String, String) = s.chars().partition(|c| c.is_ascii_digit() || *c == '.');
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit.trim_end_matches('B').trim_end_matches('I') {
        "" => 1.0,
        "K" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        _ => return None,
    };
    Some((n * mult) as u64)
}

/// What to type instead of a bad size.
pub const SIZE_HINT: &str = "try 20G or 500M";

/// A size a person or agent typed (`poo free 20G`, `--min 500M`). A bare number is refused:
/// `20` would be read as 20 bytes, which nobody means.
pub fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(format!("`{}` needs a unit", t));
    }
    parse_bytes(t).ok_or_else(|| format!("`{}` is not a size", t))
}

pub fn age(secs: i64) -> String {
    let d = (now() - secs).max(0);
    if d < 60 {
        "just now".into()
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86400 {
        format!("{}h ago", d / 3600)
    } else if d < 86400 * 60 {
        format!("{}d ago", d / 86400)
    } else if d < 86400 * 730 {
        format!("{}mo ago", d / (86400 * 30))
    } else {
        format!("{}y ago", d / (86400 * 365))
    }
}

/// A rough duration: 40 minutes, 5 hours, 3 days.
pub fn span(d: i64) -> String {
    let d = d.max(0);
    let (n, unit) = if d < 3600 { ((d / 60).max(1), "minute") } else if d < 2 * 86400 { (d / 3600, "hour") } else { (d / 86400, "day") };
    format!("{} {}{}", n, unit, if n == 1 { "" } else { "s" })
}

/// A short duration: 45s, 3m, 2h 5m.
pub fn ago_secs(d: i64) -> String {
    let d = d.max(0);
    if d < 60 {
        format!("{}s", d)
    } else if d < 3600 {
        format!("{}m", d / 60)
    } else {
        format!("{}h {}m", d / 3600, (d % 3600) / 60)
    }
}

/// Replaces `path` with `data` in one step: written to `<name>.tmp-<pid>` beside it, then
/// renamed over it, so a reader never sees half a file. When either step fails (a full disk)
/// the temporary file goes too, instead of staying behind.
pub fn replace_file(path: &Path, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".tmp-{}", std::process::id()));
    let tmp = path.with_file_name(name);
    let res = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Appends one timestamped line to a log in poo's state folder. A log past 512 KB keeps its
/// newest half first, so a schedule ticking every 15 minutes never grows it without end.
pub fn append_log(path: &Path, line: &str) {
    use std::io::Write;
    const MAX: u64 = 512 * 1024;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX) {
        if let Ok(text) = std::fs::read(path) {
            let cut = text.len().saturating_sub(MAX as usize / 2);
            let start = text[cut..].iter().position(|&b| b == b'\n').map_or(text.len(), |i| cut + i + 1);
            let _ = replace_file(path, &text[start..]);
        }
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {}", iso8601(now()), line);
    }
}

pub fn days_since(secs: i64) -> i64 {
    ((now() - secs).max(0)) / 86400
}

/// RFC 3339 UTC timestamp without external crates.
pub fn iso8601(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn short_hash(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    digest[..6].iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

/// Color for human output: off when NO_COLOR is set to anything non-empty (no-color.org),
/// for TERM=dumb, and when stdout is not a terminal unless CLICOLOR_FORCE asks for it.
pub fn color_enabled() -> bool {
    if no_color() {
        return false;
    }
    let forced = std::env::var("CLICOLOR_FORCE").is_ok_and(|v| !v.is_empty() && v != "0");
    forced || is_tty(1)
}

pub fn no_color() -> bool {
    std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty()) || std::env::var("TERM").is_ok_and(|t| t == "dumb")
}

/// Runs a command with a timeout and returns stdout on success.
pub fn run_capture(cmd: &[&str], timeout_secs: u64) -> Option<String> {
    run_capture_bytes(cmd, timeout_secs).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Background scans running now: while there is one, what poo starts runs at background
/// priority too.
static BACKGROUND_SCANS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held while a scan runs at background priority; the commands started meanwhile (git, gh,
/// the providers' tools) run there too. Dropped, even by a panic, it stops.
pub struct BackgroundChildren(());

impl BackgroundChildren {
    pub fn start() -> Self {
        BACKGROUND_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        BackgroundChildren(())
    }
}

impl Drop for BackgroundChildren {
    fn drop(&mut self) {
        BACKGROUND_SCANS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Puts the calling thread at background priority: lowest CPU priority, the efficiency cores,
/// throttled disk and network I/O (`PRIO_DARWIN_BG`). Only that thread: the interface and the
/// rest of the process keep their priority. Does nothing off macOS.
pub fn lower_thread_priority() {
    #[cfg(target_os = "macos")]
    // SAFETY: setpriority takes plain integers; `who` 0 is the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG);
    }
}

/// Puts a child that just started at background priority while a background scan runs. Set
/// after the spawn, from here: a `pre_exec` hook would make every start a fork instead of a
/// posix_spawn. A child does not take it from the thread that started it, but what the child
/// starts afterwards does take it from the child.
fn background_child(pid: u32) {
    if BACKGROUND_SCANS.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: setpriority takes plain integers; a child that already exited is just an error.
    unsafe {
        libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, libc::PRIO_DARWIN_BG);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
}

pub(crate) fn run_capture_bytes(cmd: &[&str], timeout_secs: u64) -> Option<Vec<u8>> {
    let mut command = std::process::Command::new(cmd.first()?);
    command.args(&cmd[1..]).env("PATH", tool_path(cmd.first()?));
    match run_command(command, timeout_secs)? {
        (status, out) if status.success() => Some(out),
        _ => None,
    }
}

/// Runs a prepared command with a timeout: its exit status and stdout, whatever the status.
/// None when it could not start, timed out or its output could not be read.
pub(crate) fn run_command(command: std::process::Command, timeout_secs: u64) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    run_reading(command, timeout_secs, false).map(|(status, out, _)| (status, out))
}

/// `run_command`, with what the command wrote to stderr as well.
pub(crate) fn run_command_with_stderr(command: std::process::Command, timeout_secs: u64) -> Option<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    run_reading(command, timeout_secs, true)
}

fn run_reading(mut command: std::process::Command, timeout_secs: u64, stderr: bool) -> Option<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    use std::io::Read;
    use std::process::Stdio;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(if stderr { Stdio::piped() } else { Stdio::null() });
    // Its own process group, so a timeout also stops what it started.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().ok()?;
    background_child(child.id());
    // Each pipe is read on its own thread, so a full one never blocks the child.
    fn read(mut r: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Option<Vec<u8>>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = tx.send(r.read_to_end(&mut buf).ok().map(|_| buf));
        });
        rx
    }
    let out_rx = read(child.stdout.take()?);
    let err_rx = child.stderr.take().map(read);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    match wait_until(&mut child, deadline) {
        Waited::Exited(status) => {
            let out = finish_reading(&child, &out_rx, deadline)?;
            let err = match err_rx {
                Some(rx) => finish_reading(&child, &rx, deadline)?,
                None => vec![],
            };
            Some((status, out, err))
        }
        Waited::TimedOut | Waited::Failed(_) => None,
    }
}

enum Waited {
    Exited(std::process::ExitStatus),
    /// Past the deadline: its process group was killed and it was reaped.
    TimedOut,
    Failed(String),
}

/// Waits for `child` to exit, or kills its process group at `deadline`. Returns the moment it
/// exits instead of polling on a timer (a git call takes a few ms; a 20 ms poll tripled it).
/// A helper thread blocks in waitid(WNOWAIT), which sees the exit without reaping: the pid
/// stays the child's until `child.wait()` here, so killing its group on a timeout can never
/// hit a process that reused the number.
#[cfg(unix)]
fn wait_until(child: &mut std::process::Child, deadline: std::time::Instant) -> Waited {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if r == 0 {
                let _ = tx.send(true);
                return;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                let _ = tx.send(false);
                return;
            }
        }
    });
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    match rx.recv_timeout(left) {
        Ok(true) => {}
        // waitid itself failed: watch with try_wait instead, so the deadline still holds.
        Ok(false) => loop {
            match child.try_wait() {
                Ok(Some(status)) => return Waited::Exited(status),
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(5)),
                Ok(None) => {
                    stop_group(child);
                    return Waited::TimedOut;
                }
                Err(e) => {
                    stop_group(child);
                    return Waited::Failed(e.to_string());
                }
            }
        },
        Err(_) => {
            // Still running (unreaped, so the group id is still its own): stop all of it.
            stop_group(child);
            let _ = rx.recv_timeout(std::time::Duration::from_secs(1));
            return Waited::TimedOut;
        }
    }
    match child.wait() {
        Ok(status) => Waited::Exited(status),
        Err(e) => {
            stop_group(child);
            Waited::Failed(e.to_string())
        }
    }
}

/// Windows: no waitid, so it watches with try_wait until `deadline`.
#[cfg(windows)]
fn wait_until(child: &mut std::process::Child, deadline: std::time::Instant) -> Waited {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Waited::Exited(status),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(5)),
            Ok(None) => {
                stop_group(child);
                return Waited::TimedOut;
            }
            Err(e) => {
                stop_group(child);
                return Waited::Failed(e.to_string());
            }
        }
    }
}

/// Kills a child spawned with `process_group(0)` and everything left in its group. On
/// Windows only the child itself: what it started may outlive it.
fn stop_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL)
    };
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits for a reader thread after the child exited. Something it started may still hold
/// the pipe open: past the deadline, that is killed (the group outlives its exited leader
/// while members remain) and whatever was read so far is kept.
fn finish_reading<T>(child: &std::process::Child, rx: &std::sync::mpsc::Receiver<T>, deadline: std::time::Instant) -> T
where
    T: Default,
{
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if let Ok(v) = rx.recv_timeout(left) {
        return v;
    }
    #[cfg(unix)]
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL)
    };
    #[cfg(windows)]
    let _ = child;
    rx.recv_timeout(std::time::Duration::from_millis(500)).unwrap_or_default()
}

/// The local calendar time of unix time `t` (`localtime_r`).
pub fn local_tm(t: i64) -> libc::tm {
    #[cfg(unix)]
    {
        let t = t as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&t, &mut tm) };
        tm
    }
    #[cfg(windows)]
    {
        crate::windows::localtime(t)
    }
}

/// Unix time of a local calendar time, normalizing out-of-range fields (`mktime`).
pub fn mktime(tm: &mut libc::tm) -> i64 {
    #[cfg(unix)]
    {
        unsafe { libc::mktime(tm) as i64 }
    }
    #[cfg(windows)]
    {
        crate::windows::mktime(tm)
    }
}

/// Whether process `pid` exists (`kill(pid, 0)` succeeds).
pub fn pid_running(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        crate::windows::pid_alive(pid)
    }
}

/// Takes an exclusive lock on `f` without waiting: false when another holds it. The lock goes
/// with the file handle (`flock` on Unix, `LockFileEx` on Windows).
pub fn try_lock(f: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }
    #[cfg(windows)]
    {
        f.try_lock().is_ok()
    }
}

/// The answer of a probe or guard command. Anything but a clean yes means skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Exited 0.
    Yes,
    /// Ran and said no (non-zero exit), with what it printed.
    No(String),
    /// Could not tell: missing tool, spawn error or timeout.
    Unknown(String),
}

/// Runs a probe with a timeout, optionally feeding stdin. Never through a shell.
pub fn run_probe(argv: &[String], stdin: Option<&[u8]>, timeout_secs: u64) -> Probe {
    run_probe_capture(argv, stdin, timeout_secs, Default::default())
}

#[derive(Default)]
pub(crate) struct ProbeOptions<'a> {
    pub env: &'a [(&'a str, &'a str)],
    pub stdout: Option<&'a mut String>,
    /// Keep the exact executable and working directory used to inspect the target.
    pub pinned: bool,
}

/// A successful owner command can report its own result, such as Docker's prune total.
pub(crate) fn run_probe_capture(
    argv: &[String], stdin: Option<&[u8]>, timeout_secs: u64, opts: ProbeOptions<'_>,
) -> Probe {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let Some(bin) = argv.first() else { return Probe::Unknown("empty command".into()) };
    // The same tool, wherever poo was started from: a full PATH, and the home folder as the
    // working folder (the app and launchd start in /, where pnpm looks for a store on the
    // read-only system volume).
    let name = Path::new(bin).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| bin.clone());
    // The scan keeps the full path; a tool that moved since (nvm or fnm switched versions)
    // is looked up again by name.
    let moved = Path::new(bin).is_absolute() && !Path::new(bin).is_file();
    if opts.pinned && (!Path::new(bin).is_absolute() || moved) {
        return Probe::Unknown(format!("`{}` is no longer where the scan found it; scan again", name));
    }
    let found = which(bin).or_else(|| moved.then(|| which(&name)).flatten());
    if moved && found.is_none() {
        return Probe::Unknown(format!("`{}` is no longer where the scan found it, and is not installed elsewhere; scan again", name));
    }
    let program = found.map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| bin.clone());
    let mut command = Command::new(&program);
    command.envs(opts.env.iter().copied());
    // Relative Docker configuration (e.g. DOCKER_CONFIG=.docker) must resolve
    // exactly as it did for context inspect, even when HOME has that context too.
    if !opts.pinned {
        command.current_dir(home());
    }
    command
        .args(&argv[1..])
        .env("PATH", tool_path(&program))
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let spawned = command.spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Probe::Unknown(format!("`{}` is not installed", name)),
        Err(e) => return Probe::Unknown(format!("`{}` did not start: {}", name, e)),
    };
    if let (Some(data), Some(mut s)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = s.write_all(&data);
        });
    }
    fn drain<R: Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let _ = r.read_to_string(&mut s);
            }
            s
        })
    }
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (a, b) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        let _ = tx.send((a, b));
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs.max(1));
    match wait_until(&mut child, deadline) {
        Waited::Exited(status) => {
            let (out, err) = finish_reading(&child, &rx, deadline);
            if status.success() {
                if let Some(stdout) = opts.stdout {
                    *stdout = out;
                }
                return Probe::Yes;
            }
            // A failing tool says why on stderr, usually last ("Removing: ..." on stdout is
            // progress, not the reason). Only a tool silent on stderr is quoted from stdout.
            let last = |t: &str| t.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(String::from);
            let line = last(&err).or_else(|| last(&out)).unwrap_or_default().chars().take(300).collect::<String>();
            Probe::No(line)
        }
        Waited::TimedOut => Probe::Unknown(format!("`{}` did not answer within {}s", shown_command(argv), timeout_secs.max(1))),
        Waited::Failed(e) => Probe::Unknown(e),
    }
}

/// Where developer tools live besides PATH. The app and launchd start poo with a minimal
/// PATH (/usr/bin:/bin:...), so a tool the user's shell finds must still be found here.
pub fn tool_dirs() -> Vec<PathBuf> {
    let h = home();
    let mut v: Vec<PathBuf> = [
        ".cargo/bin", ".local/bin", ".bun/bin", ".volta/bin", ".deno/bin", "go/bin", "Library/pnpm",
        ".local/share/pnpm", ".local/share/mise/shims", ".asdf/shims", ".pyenv/shims", ".rbenv/shims",
        ".nix-profile/bin", ".orbstack/bin", ".docker/bin", ".ghcup/bin", ".juliaup/bin", ".nodenv/shims",
        ".local/share/fnm/aliases/default/bin", "Library/Application Support/fnm/aliases/default/bin",
    ]
    .iter()
    .map(|d| h.join(d))
    .collect();
    v.extend(nvm_default_bin(&h));
    v.extend(
        ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin", "/nix/var/nix/profiles/default/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
            .iter()
            .map(PathBuf::from),
    );
    v
}

/// The `bin` folder of nvm's default node: the version `~/.nvm/alias/default` names when it
/// is installed as such, else the newest installed one. nvm adds it to PATH only in a shell.
fn nvm_default_bin(home: &Path) -> Option<PathBuf> {
    let versions = home.join(".nvm/versions/node");
    let named = std::fs::read_to_string(home.join(".nvm/alias/default")).ok().map(|s| s.trim().to_string());
    let key = |n: &str| n.trim_start_matches('v').split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let installed: Vec<String> = std::fs::read_dir(&versions)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| versions.join(n).join("bin/node").is_file())
        .collect();
    // "18.20.0", "v18.20.0" or "20" (the newest 20.x); anything else (lts/*, node) or nothing
    // installed that matches: the newest version.
    let want = named.map(|n| n.trim_start_matches('v').to_string()).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'));
    let matching = |n: &&String| want.as_ref().is_none_or(|w| {
        let v = n.trim_start_matches('v');
        v == w || v.starts_with(&format!("{}.", w))
    });
    let pick = installed.iter().filter(matching).max_by_key(|n| key(n)).or_else(|| installed.iter().max_by_key(|n| key(n)))?;
    Some(versions.join(pick).join("bin"))
}

/// A command for messages: the tool's name, not the full path the scan found it at.
pub fn shown_command(argv: &[String]) -> String {
    let mut v = argv.to_vec();
    if let Some(first) = v.first_mut() {
        if let Some(n) = Path::new(first.as_str()).file_name() {
            *first = n.to_string_lossy().to_string();
        }
    }
    v.join(" ")
}

pub fn which(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') || (cfg!(windows) && bin.contains('\\')) {
        let p = PathBuf::from(bin);
        return p.is_file().then_some(p);
    }
    // Windows finds `git` as git.exe (or a .cmd shim, as npm installs them).
    let names: Vec<String> = if cfg!(windows) { ["", ".exe", ".cmd"].iter().map(|e| format!("{}{}", bin, e)).collect() } else { vec![bin.to_string()] };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).chain(tool_dirs()).flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

/// PATH for a tool poo runs: the tool's own folder first (a `#!/usr/bin/env node` script
/// finds the node installed beside it), then poo's PATH, then the usual tool folders.
pub fn tool_path(program: &str) -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = vec![];
    if let Some(dir) = Path::new(program).parent().filter(|d| d.is_absolute()) {
        dirs.push(dir.to_path_buf());
    }
    // A tool linked from elsewhere into a node install (<prefix>/lib/node_modules/...) runs
    // with that install's node, as it does in the shell that installed it.
    // Only a full path: a bare name would resolve against the folder poo was started in,
    // where anyone could place a link.
    if let Some(real) = Some(Path::new(program)).filter(|p| p.is_absolute()).and_then(|p| std::fs::canonicalize(p).ok()) {
        let real = real.to_string_lossy().to_string();
        if let Some((prefix, _)) = real.split_once("/lib/node_modules/") {
            dirs.push(PathBuf::from(prefix).join("bin"));
        }
    }
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    dirs.extend(tool_dirs());
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| !d.as_os_str().is_empty() && seen.insert(d.clone()));
    std::env::join_paths(dirs).unwrap_or_default()
}

/// A command for a tool found the way `which` finds it, run with `tool_path`: the app and
/// launchd start poo with only the system folders on PATH, so a bare name would not start a
/// tool that lives in ~/.local/bin or Homebrew. None when the tool is not installed.
pub fn tool_command(bin: &str) -> Option<std::process::Command> {
    let program = which(bin)?;
    let mut cmd = std::process::Command::new(&program);
    cmd.env("PATH", tool_path(&program.to_string_lossy()));
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_keep_their_newest_half() {
        let dir = std::env::temp_dir().join(format!("poo-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("scheduler.log");
        append_log(&log, "first");
        assert!(std::fs::read_to_string(&log).unwrap().ends_with(" first\n"));
        // 600 KB of numbered lines, then one more append.
        let old: String = (0..10_000).map(|i| format!("{:059}\n", i)).collect();
        std::fs::write(&log, &old).unwrap();
        append_log(&log, "newest");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.len() < 300 * 1024, "trimmed to about half of 512 KB: {}", text.len());
        assert!(text.lines().next().unwrap().len() == 59, "cut at a line, not inside one");
        assert!(text.contains(&format!("{:059}\n", 9_999)) && text.ends_with(" newest\n"));
        assert!(!dir.join(format!("scheduler.log.tmp-{}", std::process::id())).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_bytes("20G"), Some(20_000_000_000));
        assert_eq!(parse_bytes("1.5gb"), Some(1_500_000_000));
        assert_eq!(parse_bytes("500 MB"), Some(500_000_000));
        assert_eq!(parse_bytes("12"), Some(12));
        assert_eq!(parse_bytes("x"), None);
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(plan_size(1_500_000, 1_499_999), "1.50 MB");
        assert_eq!(plan_size(1_500_000, 0), "1.50 MB · frees at least 0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_500_000), "1.50 MB");
        assert_eq!(bytes(25_300_000_000), "25.3 GB");
    }

    /// A grandchild that keeps stdout open must not hang the caller past its timeout,
    /// and what the command printed before exiting is kept.
    #[test]
    #[cfg_attr(windows, ignore = "runs /bin/sh")]
    fn capture_does_not_wait_for_a_grandchild_holding_stdout() {
        let t0 = std::time::Instant::now();
        let out = run_capture(&["/bin/sh", "-c", "echo hi; sleep 30 &"], 1);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "took {:?}", t0.elapsed());
        assert_eq!(out.as_deref(), Some("hi\n"));
        let t0 = std::time::Instant::now();
        let p = run_probe(&["/bin/sh".into(), "-c".into(), "echo yes; sleep 30 &".into()], None, 1);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "took {:?}", t0.elapsed());
        assert_eq!(p, Probe::Yes);
    }

    /// A timeout kills the whole group, not only the direct child.
    #[test]
    #[cfg_attr(windows, ignore = "runs /usr/bin/true and /bin/echo")]
    fn quick_commands_return_without_waiting_for_a_poll() {
        // A 20 ms poll made 50 runs of `true` take at least a second.
        let t = std::time::Instant::now();
        for _ in 0..50 {
            assert_eq!(run_probe(&["/usr/bin/true".into()], None, 5), Probe::Yes);
            assert!(run_capture(&["/bin/echo", "x"], 5).is_some());
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(900), "{:?}", t.elapsed());
        assert_eq!(run_probe(&["/usr/bin/false".into()], None, 5), Probe::No(String::new()));
    }

    /// Tools run the same from the app or launchd as from a shell: a `#!/usr/bin/env node`
    /// script finds the interpreter installed beside it, in the home folder (Sentry POO-10,
    /// POO-6: `env: node: No such file`, pnpm picking a store on the read-only /).
    #[test]
    #[cfg(unix)] // runs /bin/sh scripts
    fn tools_run_with_their_folder_on_path_and_home_as_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("poo-util-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        write("poofakenode", "#!/bin/sh\nexec /bin/sh \"$@\"\n");
        let tool = write("poofaketool", "#!/usr/bin/env poofakenode\n[ \"$(pwd -P)\" = \"$(cd \"$HOME\" && pwd -P)\" ]\n");
        assert_eq!(run_probe(&[tool.to_string_lossy().to_string()], None, 5), Probe::Yes);
        // A failure is quoted from what the tool said on stderr, not its stdout progress.
        let fails = write("poofakefail", "#!/bin/sh\necho 'Removing: a.tar.gz'\necho 'Error: Permission denied' >&2\nexit 1\n");
        assert_eq!(run_probe(&[fails.to_string_lossy().to_string()], None, 5), Probe::No("Error: Permission denied".into()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(unix)] // runs /bin/sh; Windows stops only the child itself
    fn timeout_kills_grandchildren() {
        let dir = std::env::temp_dir().join(format!("poo-util-pg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidf = dir.join("pid");
        let script = format!("sleep 60 & echo $! > '{}'; wait", pidf.display());
        let t0 = std::time::Instant::now();
        assert_eq!(run_capture(&["/bin/sh", "-c", &script], 1), None);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidf).unwrap().trim().parse().unwrap();
        let gone = (0..50).any(|_| {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if alive {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "grandchild {pid} still running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
