//! What makes up the space poo does not track: `poo suggest --untracked`. Looks only. It runs
//! on request, never as part of a scan, and nothing it lists becomes an item.

use crate::fsutil::{read_entries, SizeCtx, MEMO_MIN_BYTES};
use crate::model::{Child, Report};
use crate::render::{wrap, Style};
use crate::tui::fmt::fit_mid;
use crate::util::{bytes, home, plural, tilde};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The volume that holds people's files. `/` is the sealed system volume; firmlinks show
/// this one's folders there (`/Users`, `/Library`).
const DATA_VOLUME: &str = "/System/Volumes/Data";
/// Docker Desktop's VM disk: the images, containers and volumes poo lists are inside it.
const DOCKER_DISK: &str = "~/Library/Containers/com.docker.docker/Data/vms/0/data";

#[derive(Debug, Clone, Default, Serialize)]
pub struct Untracked {
    /// Used on the disk now, and the part of it the last report's items cover. Report-only
    /// items count as untracked, as in the app's "Other files".
    pub used_bytes: u64,
    pub tracked_bytes: u64,
    pub untracked_bytes: u64,
    /// The smallest folder listed.
    pub min_bytes: u64,
    /// Biggest first. They never overlap.
    pub folders: Vec<Folder>,
    /// Everything else poo could read, in folders below `min_bytes`.
    pub smaller_bytes: u64,
    /// Volumes that share this disk's space, such as macOS itself and swap.
    pub volumes: Vec<Volume>,
    /// What is left: folders poo may not read, local snapshots, files that share their space
    /// with a copy and file system data. 0 when it cannot be told: items count every copy in
    /// full, so they can claim more than the disk holds.
    pub unseen_bytes: u64,
    /// The parts add up to more than `untracked_bytes`: tracked items share space with copies.
    pub overlaps: bool,
    /// Folders poo may not read.
    pub unreadable: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Folder {
    pub path: String,
    /// What only this folder holds: blocks it shares with a copy elsewhere (APFS clones) are
    /// left out, so a folder of clones never looks huge. Without what poo tracks inside it and,
    /// when `partial`, without the folders in it that are listed on their own.
    pub bytes: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// The biggest folders and files directly inside that are not listed on their own.
    pub largest: Vec<Child>,
    /// The report-only item that covers it, when poo already says what it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Volume {
    pub name: String,
    pub bytes: u64,
}

/// Measures the disk the home folder is on. Takes as long as reading every folder no item
/// covers.
pub fn find(report: &Report, min_bytes: u64) -> Untracked {
    never_download_cloud_files();
    let disk = crate::fsutil::disk_info(&home());
    let (data_used, volumes) = if crate::scan::isolated() { (None, vec![]) } else { volumes() };
    let mut u = measure(report, &tops(), min_bytes);
    u.used_bytes = disk.used;
    u.tracked_bytes = report.total_bytes;
    u.untracked_bytes = disk.used.saturating_sub(report.total_bytes);
    u.volumes = volumes;
    let seen = u.folders.iter().map(|f| f.bytes).sum::<u64>() + u.smaller_bytes;
    u.overlaps = seen + u.volumes.iter().map(|v| v.bytes).sum::<u64>() > u.untracked_bytes;
    // The volume's own count when there is one: it leaves out the other volumes.
    u.unseen_bytes = data_used.unwrap_or(disk.used).saturating_sub(report.total_bytes).saturating_sub(seen);
    u
}

/// Sizes everything under `tops` that no cleanable item covers and picks the folders to name.
pub fn measure(report: &Report, tops: &[PathBuf], min_bytes: u64) -> Untracked {
    let on_disk = |i: &&crate::model::Item| !i.path.contains("://");
    let mut tracked: HashSet<PathBuf> = HashSet::new();
    for i in report.items.iter().filter(on_disk).filter(|i| !i.report_only) {
        tracked.insert(PathBuf::from(&i.path));
        // `/System` and `/usr` are walked by their data volume path.
        tracked.insert(Path::new(DATA_VOLUME).join(i.path.trim_start_matches('/')));
    }
    // Items without a path of their own, by the folder their bytes are really in.
    let images: Vec<(PathBuf, u64)> = report
        .items
        .iter()
        .filter_map(|i| match i.meta.get("image").and_then(|p| p.as_str()) {
            Some(p) => Some((p.into(), i.bytes)),
            None => i.path.starts_with("docker://").then(|| (crate::util::expand(DOCKER_DISK), i.bytes)),
        })
        .collect();
    let left = |folder: &Path, bytes: u64| {
        let folder = from_root(folder);
        bytes.saturating_sub(images.iter().filter(|(p, _)| p.starts_with(&folder)).map(|(_, b)| b).sum())
    };
    let known: HashMap<&Path, &str> = report.items.iter().filter(on_disk).filter(|i| i.report_only).map(|i| (Path::new(&i.path), i.name.as_str())).collect();

    let ctx = SizeCtx::recording(HashMap::new());
    let mut open: Vec<(PathBuf, u64)> = tops
        .par_iter()
        .filter(|p| !tracked.contains(*p))
        .filter_map(|p| ctx.size_path(p, &tracked).map(|(s, _)| (p.clone(), left(p, s.frees))))
        .collect();
    let mut inside: HashMap<PathBuf, Vec<(PathBuf, u64)>> = HashMap::new();
    for (p, s) in ctx.big.into_inner().unwrap() {
        if let Some(parent) = p.parent() {
            let bytes = left(&p, s.frees);
            inside.entry(parent.to_path_buf()).or_default().push((p, bytes));
        }
    }
    for v in inside.values_mut() {
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }

    let min_bytes = min_bytes.max(MEMO_MIN_BYTES);
    let mut out = Untracked { min_bytes, ..Default::default() };
    while let Some((path, bytes)) = open.pop() {
        if bytes < min_bytes {
            out.smaller_bytes += bytes;
            continue;
        }
        let item = known.get(path.as_path()).map(|n| n.to_string());
        let folders = inside.get(&path).map(Vec::as_slice).unwrap_or_default();
        let package = is_package(&path);
        let listed = if item.is_some() || package { 0 } else { worth_opening(folders, bytes, min_bytes) };
        let rest = bytes.saturating_sub(folders[..listed].iter().map(|f| f.1).sum());
        open.extend_from_slice(&folders[..listed]);
        if rest < min_bytes {
            out.smaller_bytes += rest;
            continue;
        }
        let largest = if package { vec![] } else { largest(&path, &folders[listed..], &tracked) };
        out.folders.push(Folder { largest, path: shown(&path), bytes: rest, partial: listed > 0, item });
    }
    out.folders.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    out.unreadable = unreadable(tops);
    out
}

/// How many of a folder's biggest subfolders to list instead of the folder itself. None when
/// it is an even spread (the 256 folders of an iPhone backup): then its own name says more.
fn worth_opening(folders: &[(PathBuf, u64)], bytes: u64, min_bytes: u64) -> usize {
    let n = folders.iter().take_while(|f| f.1 >= min_bytes).count();
    let held: u64 = folders[..n].iter().map(|f| f.1).sum();
    if n > 0 && folders[0].1 >= bytes / 10 && held >= bytes / 2 {
        n
    } else {
        0
    }
}

/// Folders Finder shows as one file, and apps: what is inside means nothing on its own.
fn is_package(p: &Path) -> bool {
    const PACKAGES: &[&str] = &[
        "app", "band", "bundle", "fcpbundle", "framework", "imovielibrary", "logicx", "musiclibrary", "photoslibrary", "pvm", "sparsebundle",
        "tvlibrary", "utm", "vmwarevm",
    ];
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| PACKAGES.contains(&e.to_lowercase().as_str()))
}

/// The three biggest things directly inside: subfolders already sized, and files.
fn largest(path: &Path, folders: &[(PathBuf, u64)], tracked: &HashSet<PathBuf>) -> Vec<Child> {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut v: Vec<Child> = folders.iter().take(3).map(|(p, b)| Child { name: name(p), bytes: *b }).collect();
    v.extend(read_entries(path).into_iter().filter(|e| !e.is_dir && e.private >= MEMO_MIN_BYTES && !tracked.contains(&e.path)).map(|e| Child { name: e.name, bytes: e.private }));
    v.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    v.truncate(3);
    v
}

/// `/System/Library/AssetsV2` instead of its data volume path, where that opens the same folder.
fn shown(p: &Path) -> String {
    let short = from_root(p);
    if same_folder(&short, p) { &short } else { p }.to_string_lossy().into_owned()
}

/// The path as items write it: without the data volume's mount point.
fn from_root(p: &Path) -> PathBuf {
    p.strip_prefix(DATA_VOLUME).map_or_else(|_| p.to_path_buf(), |r| Path::new("/").join(r))
}

#[cfg(unix)]
fn same_folder(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)), (Ok(a), Ok(b)) if a.ino() == b.ino() && a.dev() == b.dev())
}

#[cfg(not(unix))]
fn same_folder(_: &Path, _: &Path) -> bool {
    false
}

/// The top folders of the disk, by the paths items use (`/Users/me`, not
/// `/System/Volumes/Data/Users/me`): the privacy prompts poo avoids are known by those.
fn tops() -> Vec<PathBuf> {
    if crate::scan::isolated() {
        return vec![home()];
    }
    if cfg!(target_os = "macos") {
        let data = Path::new(DATA_VOLUME);
        if crate::fsutil::dev_of(data) == crate::fsutil::dev_of(&home()) {
            return read_entries(data).into_iter().map(|e| PathBuf::from(shown(&e.path))).collect();
        }
        // A home folder on a volume of its own: that volume is the disk in question.
        return vec![home()];
    }
    home().ancestors().last().map(|root| vec![root.to_path_buf()]).unwrap_or_default()
}

/// Folders under `tops` this run could not read, whatever the reason.
fn unreadable(tops: &[PathBuf]) -> Vec<String> {
    let mut v = crate::fsutil::denied_folders();
    v.extend(crate::fsutil::held_back_folders());
    v.extend(crate::fsutil::blocked_folders());
    v.retain(|p| tops.iter().any(|t| p.starts_with(t)));
    v.sort();
    v.dedup();
    v.iter().map(|p| shown(p)).collect()
}

/// Bytes used by the volume the home folder is on, and the other volumes in its container.
fn volumes() -> (Option<u64>, Vec<Volume>) {
    if !cfg!(target_os = "macos") {
        return (None, vec![]);
    }
    crate::util::run_capture(&["diskutil", "apfs", "list", "-plist"], 15)
        .zip(crate::fsutil::device_of(&home()))
        .and_then(|(out, dev)| parse_volumes(out.as_bytes(), &dev))
        .map_or((None, vec![]), |(used, v)| (Some(used), v))
}

/// Reads `diskutil apfs list -plist` for the container that holds `device` (`disk3s5`).
pub fn parse_volumes(plist: &[u8], device: &str) -> Option<(u64, Vec<Volume>)> {
    let v = plist::Value::from_reader(std::io::Cursor::new(plist)).ok()?;
    for c in v.as_dictionary()?.get("Containers")?.as_array()? {
        let Some(list) = c.as_dictionary().and_then(|c| c.get("Volumes")).and_then(|v| v.as_array()) else { continue };
        let (mut own, mut others) = (None, vec![]);
        for vol in list.iter().filter_map(|v| v.as_dictionary()) {
            let bytes = vol.get("CapacityInUse").and_then(|b| b.as_unsigned_integer()).unwrap_or(0);
            if vol.get("DeviceIdentifier").and_then(|d| d.as_string()) == Some(device) {
                own = Some(bytes);
            } else {
                let name = vol.get("Name").and_then(|n| n.as_string()).unwrap_or_default().to_string();
                others.push(Volume { name, bytes });
            }
        }
        if let Some(own) = own {
            others.sort_by(|a, b| b.bytes.cmp(&a.bytes));
            return Some((own, others));
        }
    }
    None
}

/// Listing an iCloud or Dropbox folder whose contents are online only would download them.
/// With this, macOS answers with an error instead. For the whole process: the walk runs on
/// many threads, and a command that looks around never needs those files.
fn never_download_cloud_files() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
        }
        const VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
        const SCOPE_PROCESS: libc::c_int = 0;
        const OFF: libc::c_int = 1;
        // SAFETY: takes three plain integers, documented in setiopolicy_np(3).
        unsafe { setiopolicy_np(VFS_MATERIALIZE_DATALESS_FILES, SCOPE_PROCESS, OFF) };
    }
}

/// What `poo suggest --untracked` prints: the folders, then where the rest of the space is, so
/// the lines add up to the untracked total.
pub fn text(u: &Untracked, rows: usize, w: usize, st: &Style) -> String {
    let mut lines: Vec<String> = vec![];
    let room = w.saturating_sub(11);
    let mut row = |size: u64, title: &str, details: &[String]| {
        for (i, l) in wrap(title, room, 0).into_iter().enumerate() {
            let size = if i == 0 && size > 0 { bytes(size) } else { String::new() };
            lines.push(format!("{}  {}", st.bold(&format!("{:>9}", size)), l));
        }
        for l in details.iter().flat_map(|d| wrap(d, room, 0)) {
            lines.push(format!("{}{}", " ".repeat(11), st.dim(&l)));
        }
    };
    for f in u.folders.iter().take(rows) {
        let mut about = f.largest.iter().map(|c| format!("{} {}", c.name, bytes(c.bytes))).collect::<Vec<_>>().join(", ");
        if f.partial {
            about = if about.is_empty() { "the smaller things in it".into() } else { format!("the smaller things in it: {about}") };
        }
        let mut details = vec![];
        details.extend(f.item.as_ref().map(|i| format!("poo shows it as \"{i}\" and never cleans it")));
        details.extend(Some(about).filter(|a| !a.is_empty()));
        // One word to `wrap`, so a path with spaces stays on its line.
        row(f.bytes, &fit_mid(&tilde(Path::new(&f.path)), room).replace(' ', "\u{a0}"), &details);
    }
    if u.folders.len() > rows {
        let more = &u.folders[rows..];
        row(more.iter().map(|f| f.bytes).sum(), &format!("in {} more {} over {} (--json lists them)", more.len(), if more.len() == 1 { "folder" } else { "folders" }, bytes(u.min_bytes)), &[]);
    }
    row(u.smaller_bytes, &format!("in folders under {} each", bytes(u.min_bytes)), &[]);
    let volumes: Vec<&Volume> = u.volumes.iter().filter(|v| v.bytes >= 100_000_000).collect();
    if !volumes.is_empty() {
        let names = volumes.iter().map(|v| format!("{} {}", v.name, bytes(v.bytes))).collect::<Vec<_>>().join(", ");
        row(u.volumes.iter().map(|v| v.bytes).sum(), "on other volumes that share this disk, such as macOS and swap", &[names]);
    }
    if u.unseen_bytes > 0 || !u.unreadable.is_empty() {
        let mut details = vec![];
        if !u.unreadable.is_empty() {
            let first = u.unreadable.iter().take(3).map(|p| tilde(Path::new(p))).collect::<Vec<_>>().join(", ");
            let more = if u.unreadable.len() > 3 { ", ..." } else { "" };
            details.push(format!("{} poo may not read: {first}{more}", plural(u.unreadable.len() as u64, "folder")));
        }
        row(u.unseen_bytes, "not visible to poo: folders it may not read, local snapshots, space shared between copies, file system data", &details);
    }
    let head = format!("{} of the {} in use is space poo doesn't track:", bytes(u.untracked_bytes), bytes(u.used_bytes));
    let mut tail = String::from("Sizes are as of now; what poo tracks is from the last scan. poo only shows these folders and never cleans them.");
    if u.overlaps {
        tail.push_str(" These add up to more than the total because copies on this disk share space, and what poo tracks counts each copy in full.");
    }
    let mut out = wrap(&head, w, 0);
    out.push(String::new());
    out.append(&mut lines);
    out.push(String::new());
    out.extend(wrap(&tail, w, 0));
    out.join("\n").replace('\u{a0}', " ") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_a_folder_only_when_a_few_subfolders_hold_it() {
        let f = |sizes: &[u64]| sizes.iter().map(|b| (PathBuf::from("/x"), *b)).collect::<Vec<_>>();
        assert_eq!(worth_opening(&f(&[60, 30, 2]), 100, 10), 2);
        // Mostly loose files and small folders: the folder itself is the answer.
        assert_eq!(worth_opening(&f(&[20, 2]), 100, 10), 0);
        // An even spread, like the 256 folders of a phone backup.
        assert_eq!(worth_opening(&f(&[10; 20]), 200, 10), 0);
        assert_eq!(worth_opening(&[], 100, 10), 0);
    }

    #[test]
    fn other_volumes_of_the_same_container() {
        let vol = |dev: &str, name: &str, used: u64| format!("<dict><key>DeviceIdentifier</key><string>{dev}</string><key>Name</key><string>{name}</string><key>CapacityInUse</key><integer>{used}</integer></dict>");
        let container = |vols: String| format!("<dict><key>Volumes</key><array>{vols}</array></dict>");
        let xml = format!(
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Containers</key><array>{}{}</array></dict></plist>",
            container(vol("disk1s1", "iSCPreboot", 5)),
            container(vol("disk3s1", "Macintosh HD", 10) + &vol("disk3s5", "Data", 300) + &vol("disk3s6", "VM", 20)),
        );
        let (own, others) = parse_volumes(xml.as_bytes(), "disk3s5").unwrap();
        assert_eq!(own, 300);
        assert_eq!(others, [Volume { name: "VM".into(), bytes: 20 }, Volume { name: "Macintosh HD".into(), bytes: 10 }]);
        assert!(parse_volumes(xml.as_bytes(), "disk9s1").is_none());
        assert!(parse_volumes(b"not a plist", "disk3s5").is_none());
    }
}
