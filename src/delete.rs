//! Deleting fast without giving up safety.
//!
//! Once `clean` has re-checked an item, its folder is renamed into the graveyard: one
//! `rename(2)` on the same volume, so the item is gone from where it was at once. A detached
//! reaper (`poo gc`) then erases the graveyard in parallel, survives the clean returning, and
//! picks up whatever an earlier reaper left when it was interrupted.
//!
//! Erasing works relative to open folder descriptors (`openat`, `unlinkat`): no path is looked
//! up twice, no symlink is ever followed (a symlink is removed, never what it points to), and
//! it never crosses into another volume mounted inside the tree.

use crate::config::state_dir;
use rayon::prelude::*;
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(windows)]
use crate::windows::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::Mutex;
use std::sync::OnceLock;

/// Where deleted folders wait to be erased.
pub fn graveyard() -> PathBuf {
    state_dir().join("graveyard")
}

/// What erasing a tree removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Erased {
    pub files: u64,
    pub dirs: u64,
    /// Allocated bytes of the files, when asked to measure.
    pub bytes: u64,
}

/// An open folder, closed on drop.
#[cfg(unix)]
struct Dir(libc::c_int);

#[cfg(unix)]
impl Drop for Dir {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

#[cfg(unix)]
fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(unix)]
fn strerror(e: i32) -> String {
    io::Error::from_raw_os_error(e).to_string()
}

#[cfg(unix)]
#[derive(Default)]
struct Tally {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    first_error: Mutex<Option<String>>,
}

#[cfg(unix)]
impl Tally {
    fn fail(&self, name: &CStr, what: String) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut first = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
        if first.is_none() {
            *first = Some(format!("{}: {}", name.to_string_lossy(), what));
        }
    }
}

#[cfg(unix)]
const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

#[cfg(unix)]
fn fstat(fd: libc::c_int) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

#[cfg(unix)]
fn lstat_at(dir: libc::c_int, name: &CStr) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0).then_some(st)
}

/// Why macOS refused to remove an entry with "Operation not permitted", when the entry says
/// so: a lock flag, System Integrity Protection, or another user's file in a sticky folder.
/// Names no path, so error reports can carry it.
#[cfg(unix)]
fn not_permitted(parent: &Dir, name: &CStr, e: i32) -> String {
    let mut why = strerror(e);
    if e != libc::EPERM {
        return why;
    }
    let Some(st) = lstat_at(parent.0, name) else { return why };
    let sticky = fstat(parent.0).is_some_and(|p| p.st_mode & libc::S_ISVTX as libc::mode_t != 0);
    let reason = flag_reason(&st).or_else(|| (sticky && st.st_uid != unsafe { libc::geteuid() }).then_some("another user owns it in a sticky folder"));
    if let Some(r) = reason {
        why = format!("{}; {}", why, r);
    }
    why
}

/// The file flag that makes macOS refuse to remove an entry, if any.
#[cfg(target_os = "macos")]
fn flag_reason(st: &libc::stat) -> Option<&'static str> {
    let flags = st.st_flags;
    if flags & (libc::SF_IMMUTABLE | libc::SF_APPEND) != 0 {
        Some("it is system-locked (schg)")
    } else if flags & 0x0008_0000 != 0 {
        // SF_RESTRICTED
        Some("System Integrity Protection protects it")
    } else if flags & (libc::UF_IMMUTABLE | libc::UF_APPEND) != 0 {
        Some("it is locked (uchg)")
    } else {
        None
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn flag_reason(_: &libc::stat) -> Option<&'static str> {
    None
}

#[cfg(target_os = "linux")]
fn mount_id(fd: libc::c_int) -> Result<u64, i32> {
    // Missing fdinfo is a failed check, not an ENOENT on the entry being erased.
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).map_err(|_| libc::EIO)?;
    info.lines().find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok()).ok_or(libc::EIO)
}

/// Linux bind mounts can have the same st_dev as their parent. A mount may also
/// arrive after the initial check, even while a folder waits in the graveyard.
#[cfg(unix)]
fn open_on_mount(parent: libc::c_int, name: &CStr, flags: libc::c_int) -> Result<Dir, i32> {
    #[cfg(target_os = "linux")]
    {
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = flags as u64;
        how.resolve = libc::RESOLVE_NO_XDEV;
        let fd = unsafe {
            libc::syscall(libc::SYS_openat2, parent, name.as_ptr(), &how, std::mem::size_of_val(&how))
        } as libc::c_int;
        if fd >= 0 {
            return Ok(Dir(fd));
        }
        let e = errno();
        if !matches!(e, libc::ENOSYS | libc::EPERM) {
            return Err(e);
        }
    }
    open_at_checked(parent, name, flags)
}

/// Older Linux kernels and sandboxes without openat2: compare the two open
/// descriptors and refuse to proceed if either mount id is unavailable.
#[cfg(unix)]
fn open_at_checked(parent: libc::c_int, name: &CStr, flags: libc::c_int) -> Result<Dir, i32> {
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(errno());
    }
    let child = Dir(fd);
    #[cfg(target_os = "linux")]
    if mount_id(parent)? != mount_id(child.0)? {
        return Err(libc::EXDEV);
    }
    Ok(child)
}

/// Opens a folder inside `parent` without following a symlink. A folder without read or
/// search permission (the Go module cache makes these) gets rwx for its owner, set on the
/// entry itself and never through a symlink, and is opened again.
#[cfg(unix)]
fn open_dir_at(parent: libc::c_int, name: &CStr) -> Result<Dir, i32> {
    let mut fixed = false;
    loop {
        match open_on_mount(parent, name, DIR_FLAGS) {
            Ok(child) => return Ok(child),
            Err(libc::EINTR) => continue,
            Err(libc::EACCES) if !fixed => {
                fixed = true;
                #[cfg(target_os = "linux")]
                {
                    // Pin the exact directory before chmod, including on the fallback path.
                    use std::os::unix::fs::PermissionsExt;
                    let fd = open_on_mount(parent, name, DIR_FLAGS | libc::O_PATH)?;
                    std::fs::set_permissions(format!("/proc/self/fd/{}", fd.0), std::fs::Permissions::from_mode(0o700))
                        .map_err(|e| e.raw_os_error().unwrap_or(libc::EACCES))?;
                }
                #[cfg(not(target_os = "linux"))]
                unsafe { libc::fchmodat(parent, name.as_ptr(), libc::S_IRWXU as libc::mode_t, libc::AT_SYMLINK_NOFOLLOW) };
            }
            Err(e) => return Err(e),
        }
    }
}

/// Removes one entry of an open folder. A read-only folder is made writable for its owner
/// (through its descriptor, so no path is looked up) and the removal tried again.
#[cfg(unix)]
fn unlink_at(dir: &Dir, name: &CStr, flags: libc::c_int) -> Result<(), i32> {
    let mut fixed = false;
    loop {
        if unsafe { libc::unlinkat(dir.0, name.as_ptr(), flags) } == 0 {
            return Ok(());
        }
        match errno() {
            // Already gone: another reaper got there first.
            libc::ENOENT => return Ok(()),
            libc::EINTR => continue,
            libc::EACCES | libc::EPERM if !fixed => {
                fixed = true;
                let Some(st) = fstat(dir.0) else { return Err(libc::EACCES) };
                let want = (st.st_mode as u32 & 0o7777) | libc::S_IRWXU as u32;
                if want == st.st_mode as u32 & 0o7777 {
                    return Err(errno_or(libc::EPERM));
                }
                unsafe { libc::fchmod(dir.0, want as libc::mode_t) };
            }
            e => return Err(e),
        }
    }
}

#[cfg(unix)]
fn errno_or(e: i32) -> i32 {
    match errno() {
        0 => e,
        x => x,
    }
}

/// The names in an open folder, and whether each is a folder (never through a symlink).
#[cfg(unix)]
fn list(dir: &Dir) -> Result<Vec<(CString, bool)>, i32> {
    let fd = unsafe { libc::dup(dir.0) };
    if fd < 0 {
        return Err(errno());
    }
    let d = unsafe { libc::fdopendir(fd) };
    if d.is_null() {
        let e = errno();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    unsafe { libc::rewinddir(d) };
    let mut out = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(d) };
        if ent.is_null() {
            break;
        }
        let (name, kind) = unsafe { (CStr::from_ptr((*ent).d_name.as_ptr()), (*ent).d_type) };
        let b = name.to_bytes();
        if b == b"." || b == b".." {
            continue;
        }
        let is_dir = match kind {
            libc::DT_DIR => true,
            libc::DT_UNKNOWN => lstat_at(dir.0, name).is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR),
            _ => false,
        };
        out.push((name.to_owned(), is_dir));
    }
    unsafe { libc::closedir(d) };
    Ok(out)
}

/// Files of one folder are removed in chunks across threads, which helps large flat folders.
#[cfg(unix)]
const FILE_CHUNK: usize = 256;

/// Empties an open folder: files first, then each subfolder in parallel.
#[cfg(unix)]
fn clear(dir: &Dir, dev: libc::dev_t, t: &Tally, measure: bool) {
    let entries = match list(dir) {
        Ok(v) => v,
        Err(e) => return t.fail(c".", format!("could not list a folder: {}", strerror(e))),
    };
    let (dirs, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(_, d)| *d);
    files.par_chunks(FILE_CHUNK).for_each(|chunk| {
        for (name, _) in chunk {
            let size = if measure { lstat_at(dir.0, name).map_or(0, |st| st.st_blocks as u64 * 512) } else { 0 };
            match unlink_at(dir, name, 0) {
                Ok(()) => {
                    t.files.fetch_add(1, Ordering::Relaxed);
                    t.bytes.fetch_add(size, Ordering::Relaxed);
                }
                // The entry turned into a folder after the listing; erase it as one.
                Err(libc::EPERM) | Err(libc::EISDIR) if lstat_at(dir.0, name).is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR) => {
                    remove_entry(dir, name, dev, t, measure)
                }
                Err(e) => t.fail(name, not_permitted(dir, name, e)),
            }
        }
    });
    dirs.par_iter().for_each(|(name, _)| remove_entry(dir, name, dev, t, measure));
}

/// Removes `name` from an open folder: a folder is emptied and removed, anything else
/// (files, symlinks) is unlinked as the entry itself.
#[cfg(unix)]
fn remove_entry(parent: &Dir, name: &CStr, dev: libc::dev_t, t: &Tally, measure: bool) {
    match open_dir_at(parent.0, name) {
        Ok(child) => {
            // Never cross into another volume mounted inside the tree.
            match fstat(child.0) {
                Some(st) if st.st_dev == dev => {}
                Some(_) => return t.fail(name, "another volume is mounted here; left it".into()),
                None => return t.fail(name, strerror(errno())),
            }
            clear(&child, dev, t, measure);
            drop(child);
            match unlink_at(parent, name, libc::AT_REMOVEDIR) {
                Ok(()) => {
                    t.dirs.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => t.fail(name, not_permitted(parent, name, e)),
            }
        }
        // A file or a symlink (O_NOFOLLOW): remove the entry, never what a link points to.
        Err(libc::ENOTDIR) | Err(libc::ELOOP) => {
            let size = if measure { lstat_at(parent.0, name).map_or(0, |st| st.st_blocks as u64 * 512) } else { 0 };
            match unlink_at(parent, name, 0) {
                Ok(()) => {
                    t.files.fetch_add(1, Ordering::Relaxed);
                    t.bytes.fetch_add(size, Ordering::Relaxed);
                }
                Err(e) => t.fail(name, not_permitted(parent, name, e)),
            }
        }
        Err(libc::ENOENT) => {}
        Err(libc::EXDEV) => t.fail(name, "another volume is mounted here; left it".into()),
        Err(e) => t.fail(name, strerror(e)),
    }
}

/// APFS serializes much of unlinking: on a 10-core Mac, 300k files erase in 8s with 4 threads,
/// 18s with `rm -rf`, and slower again past 6 threads as they fight over the volume's locks.
const ERASE_THREADS: usize = 4;

/// Threads with room for deep trees.
fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, ERASE_THREADS);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .stack_size(64 << 20)
            .thread_name(|i| format!("poo-erase-{}", i))
            .build()
            .expect("erase thread pool")
    })
}

/// Each folder being erased holds a descriptor; macOS starts processes at 256.
#[cfg(unix)]
fn raise_fd_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            let want = rl.rlim_max.min(8192);
            if rl.rlim_cur < want {
                rl.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            }
        }
    });
}

/// Erases `path` (a folder tree or a single entry) in parallel. The last component is never
/// followed: a symlink there is removed itself. Folders above it are trusted, so callers pass
/// paths they have checked (the clean floor) or own (the graveyard). Errors do not stop the
/// rest; the first one is reported with a count.
#[cfg(unix)]
pub fn erase(path: &Path, measure: bool) -> Result<Erased, String> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("cannot erase {}", path.display()));
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let cparent = CString::new(parent.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let cname = CString::new(name.as_bytes()).map_err(|e| e.to_string())?;
    raise_fd_limit();
    let pfd = unsafe { libc::open(cparent.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if pfd < 0 {
        let e = errno();
        return if e == libc::ENOENT { Ok(Erased::default()) } else { Err(format!("{}: {}", parent.display(), strerror(e))) };
    }
    let pdir = Dir(pfd);
    let dev = fstat(pdir.0).map(|st| st.st_dev).ok_or_else(|| strerror(errno()))?;
    let t = Tally::default();
    pool().install(|| remove_entry(&pdir, &cname, dev, &t, measure));
    let done = Erased {
        files: t.files.load(Ordering::Relaxed),
        dirs: t.dirs.load(Ordering::Relaxed),
        bytes: t.bytes.load(Ordering::Relaxed),
    };
    match t.errors.load(Ordering::Relaxed) {
        0 => Ok(done),
        n => {
            let first = t.first_error.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
            Err(if n == 1 { format!("could not erase {}", first) } else { format!("could not erase {} entries (first: {})", n, first) })
        }
    }
}

/// Windows: poo deletes nothing there yet.
#[cfg(windows)]
pub fn erase(_path: &Path, _measure: bool) -> Result<Erased, String> {
    Err(crate::clean::NOT_ON_WINDOWS.into())
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh graveyard name; it carries the item's size so the reaper can report it freed
/// without measuring the tree again.
fn grave_name(p: &Path, bytes: Option<u64>) -> String {
    let base = format!(
        "{}-{}-{}-{}",
        crate::util::now(),
        crate::util::short_hash(&p.to_string_lossy()),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    match bytes {
        Some(b) => format!("{}-b{}", base, b),
        None => base,
    }
}

/// The size a graveyard entry was buried with.
fn grave_bytes(name: &str) -> Option<u64> {
    name.rsplit_once("-b").and_then(|(_, b)| b.parse().ok())
}

/// Renames without ever replacing what is already at `to`.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let f = CString::new(from.as_os_str().as_bytes())?;
        let t = CString::new(to.as_os_str().as_bytes())?;
        if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(windows)]
    {
        let _ = (from, to);
        Err(io::Error::new(io::ErrorKind::Unsupported, crate::clean::NOT_ON_WINDOWS))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        std::fs::rename(from, to)
    }
}

/// Moves `p` into the graveyard in one rename. Fails without touching `p` when that cannot
/// be done, for example when `p` is on another volume.
pub fn bury(p: &Path, bytes: Option<u64>) -> io::Result<PathBuf> {
    let g = graveyard();
    std::fs::create_dir_all(&g)?;
    let to = g.join(grave_name(p, bytes));
    rename_new(p, &to)?;
    Ok(to)
}

/// A folder in the graveyard the reaper leaves alone (its name starts with a dot) until it is
/// committed, for moves that may have to be undone.
pub struct Staging {
    dir: PathBuf,
    moved: Vec<(PathBuf, PathBuf)>,
    reapable: bool,
}

/// Written into a staging folder before each move: which process staged what from where, so
/// the next clean or `poo gc` can put things back after that process died mid-way.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Manifest {
    pid: u32,
    /// (original path, name inside the staging folder)
    moved: Vec<(PathBuf, String)>,
}

const MANIFEST: &str = "poo-staging.json";

fn write_manifest(dir: &Path, moved: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let m = Manifest {
        pid: std::process::id(),
        moved: moved.iter().map(|(from, to)| (from.clone(), to.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())).collect(),
    };
    let data = serde_json::to_vec(&m).map_err(io::Error::other)?;
    let tmp = dir.join(format!("{}.tmp", MANIFEST));
    std::fs::write(&tmp, data)?;
    std::fs::rename(tmp, dir.join(MANIFEST))
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    crate::windows::pid_alive(pid)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    pid > 0 && (unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 || errno() == libc::EPERM)
}

impl Staging {
    /// A staging folder the reaper leaves alone until `commit`.
    pub fn new(label: &Path) -> io::Result<Self> {
        let g = graveyard();
        std::fs::create_dir_all(&g)?;
        let dir = g.join(format!(".staging-{}", grave_name(label, None)));
        std::fs::create_dir(&dir)?;
        if let Err(e) = write_manifest(&dir, &[]) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        Ok(Self { dir, moved: vec![], reapable: false })
    }

    /// A graveyard entry that is filled in place: a running reaper may start on it at once.
    pub fn grave(label: &Path, bytes: Option<u64>) -> io::Result<Self> {
        let g = graveyard();
        std::fs::create_dir_all(&g)?;
        let dir = g.join(grave_name(label, bytes));
        std::fs::create_dir(&dir)?;
        Ok(Self { dir, moved: vec![], reapable: true })
    }

    /// Moves `p` in, or fails without touching it.
    pub fn take(&mut self, p: &Path) -> io::Result<()> {
        let to = self.dir.join(self.moved.len().to_string());
        if !self.reapable {
            // Recorded before the move: a move the manifest does not name could not go back.
            let mut planned = self.moved.clone();
            planned.push((p.to_path_buf(), to.clone()));
            write_manifest(&self.dir, &planned)?;
        }
        rename_new(p, &to)?;
        self.moved.push((p.to_path_buf(), to));
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.moved.is_empty()
    }

    /// Hands everything to the reaper.
    pub fn commit(self, bytes: Option<u64>) -> io::Result<PathBuf> {
        if self.reapable {
            return Ok(self.dir);
        }
        let to = graveyard().join(grave_name(&self.dir, bytes));
        rename_new(&self.dir, &to)?;
        Ok(to)
    }

    /// Puts everything back. What cannot go back stays in the staging folder, which the
    /// reaper never erases; the error says where.
    pub fn undo(self) -> Result<(), String> {
        let mut stuck = 0;
        for (from, to) in self.moved.iter().rev() {
            if rename_new(to, from).is_err() {
                stuck += 1;
            }
        }
        if stuck == 0 {
            let _ = std::fs::remove_file(self.dir.join(MANIFEST));
            let _ = std::fs::remove_dir(&self.dir);
            Ok(())
        } else {
            // This clean explicitly failed. Leave the original paths for manual
            // recovery, even if the user later removes the checkout. A live
            // staging manifest would let the next reaper infer Git removed it.
            let _ = rename_new(&self.dir.join(MANIFEST), &self.dir.join("poo-restore.json"));
            Err(format!("could not put back {}. The files remain in {}", crate::util::plural(stuck, "folder"), self.dir.display()))
        }
    }
}

/// What a reaper pass erased.
#[derive(Debug, Default, Clone, Copy)]
pub struct Reaped {
    pub freed: u64,
    pub entries: usize,
    pub failed: usize,
}

/// Graveyard entries waiting to be erased (staging folders and the lock are not).
pub fn pending() -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(graveyard()) else { return vec![] };
    rd.flatten().filter(|e| !e.file_name().as_bytes().starts_with(b".")).map(|e| e.path()).collect()
}

fn staging_dirs() -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(graveyard()) else { return vec![] };
    rd.flatten().filter(|e| e.file_name().as_bytes().starts_with(b".staging-")).map(|e| e.path()).collect()
}

fn read_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_slice(&std::fs::read(dir.join(MANIFEST)).ok()?).ok()
}

/// What `recover_staging` did with staging folders an interrupted clean left behind.
#[derive(Debug, Default, Clone)]
pub struct Recovered {
    /// Folders put back where they were.
    pub restored: usize,
    /// Folders whose place is gone (the worktree was removed), handed to the reaper.
    pub buried: usize,
}

/// Staging folders whose clean died before it committed or undid them (a worktree's ignored
/// folders, moved aside before `git worktree remove`): each folder goes back when the folder
/// it came from is still there and nothing took its name. Only a missing parent
/// allows burial. Keep conflicts and failed moves for a later retry or inspection.
pub fn recover_staging() -> Recovered {
    let mut out = Recovered::default();
    for dir in staging_dirs() {
        let Some(m) = read_manifest(&dir) else { continue };
        if pid_alive(m.pid) {
            continue;
        }
        let mut stuck = 0;
        for (from, name) in &m.moved {
            let staged = dir.join(name);
            if name.is_empty() || name.contains('/') || std::fs::symlink_metadata(&staged).is_err() {
                continue;
            }
            match from.parent().map(std::fs::symlink_metadata) {
                Some(Ok(md)) if md.is_dir() && rename_new(&staged, from).is_ok() => out.restored += 1,
                Some(Err(e)) if e.kind() == io::ErrorKind::NotFound
                    && rename_new(&staged, &graveyard().join(grave_name(from, None))).is_ok() => {
                    out.buried += 1;
                    let _ = crate::clean::append_history(&serde_json::json!({
                        "at": crate::util::now(), "version": crate::VERSION, "actor": "recovery", "status": "leftover",
                        "reason": "an earlier clean stopped right after removing the checkout this ignored folder was in",
                        "path": from, "name": from.file_name().map(|n| n.to_string_lossy()), "bytes": 0,
                    }));
                }
                _ => stuck += 1,
            }
        }
        if stuck == 0 {
            let _ = std::fs::remove_file(dir.join(MANIFEST));
            let _ = std::fs::remove_dir(&dir);
        }
    }
    out
}

/// Staging folders nothing will deal with on its own: no manifest, or ones whose clean died
/// and whose folders could not be put back or buried. `poo doctor` lists them.
pub fn staging_leftovers() -> Vec<PathBuf> {
    staging_dirs().into_iter().filter(|d| read_manifest(d).is_none_or(|m| !pid_alive(m.pid))).collect()
}

/// Holds the reaper lock until dropped. One reaper erases at a time; another waits its turn.
#[cfg(unix)]
struct ReaperLock(libc::c_int);

#[cfg(unix)]
impl Drop for ReaperLock {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

#[cfg(unix)]
fn reaper_lock() -> Option<ReaperLock> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let p = CString::new(dir.join("graveyard.lock").as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(p.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600) };
    if fd < 0 {
        return None;
    }
    loop {
        if unsafe { libc::flock(fd, libc::LOCK_EX) } == 0 {
            return Some(ReaperLock(fd));
        }
        if errno() != libc::EINTR {
            unsafe { libc::close(fd) };
            return None;
        }
    }
}

/// Windows: no reaper runs (nothing is ever buried there).
#[cfg(windows)]
fn reaper_lock() -> Option<()> {
    None
}

/// Erases everything in the graveyard, entries in parallel, until it stays empty. Entries that
/// fail are left for a later run.
pub fn reap() -> Reaped {
    let mut out = Reaped::default();
    let Some(_lock) = reaper_lock() else { return out };
    // What an interrupted clean left staged goes back, or joins what this pass erases.
    recover_staging();
    let mut failed: std::collections::HashSet<PathBuf> = Default::default();
    loop {
        let todo: Vec<PathBuf> = pending().into_iter().filter(|p| !failed.contains(p)).collect();
        if todo.is_empty() {
            break;
        }
        let done: Vec<(PathBuf, Result<u64, String>)> = pool().install(|| {
            todo.par_iter()
                .map(|p| {
                    let known = p.file_name().and_then(|n| grave_bytes(&n.to_string_lossy()));
                    (p.clone(), erase(p, known.is_none()).map(|e| known.unwrap_or(e.bytes)))
                })
                .collect()
        });
        for (p, r) in done {
            match r {
                Ok(b) => {
                    out.freed += b;
                    out.entries += 1;
                }
                Err(e) => {
                    if out.failed == 0 {
                        crate::telemetry::warning("gc", &format!("erasing a graveyard entry failed: {}", e), &[]);
                    }
                    out.failed += 1;
                    failed.insert(p);
                }
            }
        }
    }
    out
}

/// Windows: nothing waits in the graveyard there.
#[cfg(windows)]
pub fn spawn_reaper() -> bool {
    false
}

/// Starts a detached `poo gc` when the graveyard has work. It runs in its own session, so
/// the clean returning, ^C in the terminal or the app quitting does not stop it. Only a
/// binary named `poo` spawns one (never a test harness).
#[cfg(unix)]
pub fn spawn_reaper() -> bool {
    use std::os::unix::process::CommandExt;
    if pending().is_empty() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    if exe.file_stem().is_none_or(|n| !n.as_encoded_bytes().starts_with(b"poo")) {
        return false;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["gc", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_mount_cannot_be_opened_for_erasure() {
        use std::os::fd::AsRawFd;
        let root = std::fs::File::open("/").unwrap();
        assert!(matches!(open_dir_at(root.as_raw_fd(), c"proc"), Err(libc::EXDEV)));
        assert!(matches!(open_at_checked(root.as_raw_fd(), c"proc", DIR_FLAGS), Err(libc::EXDEV)));
        let same = open_at_checked(root.as_raw_fd(), c".", DIR_FLAGS).unwrap();
        assert_eq!(mount_id(root.as_raw_fd()).unwrap(), mount_id(same.0).unwrap());
        assert_eq!(mount_id(-1), Err(libc::EIO));
    }

    #[test]
    fn grave_names_carry_sizes() {
        let n = grave_name(Path::new("/a/b"), Some(1234));
        assert_eq!(grave_bytes(&n), Some(1234));
        assert_eq!(grave_bytes(&grave_name(Path::new("/a/b-b9"), None)), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_locked_file_says_why_it_stays() {
        // Seen on 43 Macs (POO-5): files the trash cannot erase, "Operation not permitted".
        let dir = std::env::temp_dir().join(format!("poo-locked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("entry")).unwrap();
        let f = dir.join("entry/Updater.pkg");
        std::fs::write(&f, "x").unwrap();
        let c = std::ffi::CString::new(f.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE as _) }, 0);
        let e = super::erase(&dir.join("entry"), false).unwrap_err();
        assert!(e.contains("Updater.pkg: Operation not permitted (os error 1); it is locked (uchg)"), "{}", e);
        assert!(f.exists(), "a locked file stays");
        unsafe { libc::chflags(c.as_ptr(), 0) };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
