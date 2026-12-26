//! Some agents point GOCACHE and GOMODCACHE at arbitrary folders. Look for Go's
//! layout after the cheap rule markers match, without running Go or following links.
//! See cmd/go/internal/cache/cache.go and cmd/go/internal/clean/clean.go.

use std::{fs, path::Path};

/// Only clean the reviewed module cache. GOFLAGS can add independent targets
/// such as -cache and -fuzzcache. Go treats an empty variable as unset and
/// falls back to go.env, so use whitespace, which parses as zero flags.
pub(crate) fn owner_env<'a>(item: &'a crate::model::Item, argv: &[String]) -> Vec<(&'static str, &'a str)> {
    let [bin, op, flag] = argv else { return Vec::new() };
    // which() can resolve go to an executable or a command shim on Windows.
    let name = Path::new(bin).file_name().and_then(|s| s.to_str());
    if matches!(name, Some("go" | "go.exe" | "go.cmd")) && op == "clean" && flag == "-modcache"
        && item.meta.get("owner_cleanup").and_then(|v| v.as_bool()) == Some(true)
    {
        vec![("GOMODCACHE", &item.path), ("GOFLAGS", " "), ("GOENV", "off"), ("GOTOOLCHAIN", "local")]
    } else {
        Vec::new()
    }
}

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn hex(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A broad cache rule must not swallow a Go cache missed by a more specific
/// rule. These are reasons to keep data, never sufficient reasons to delete it.
/// Check inexpensive names first since the caller is already walking a tree.
pub(crate) fn cache_root(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    match path.file_name()?.to_str()? {
        "download" if parent.ends_with("cache") => parent.parent(),
        // `go clean -cache` removes the shards and deliberately leaves fuzz/.
        "fuzz" if regular(&parent.join("README")) || regular(&parent.join("trim.txt")) => Some(parent),
        "00" if directory(&parent.join("ff")) && (regular(&parent.join("README")) || regular(&parent.join("trim.txt"))) => Some(parent),
        // The downloaded zip can be gone while extracted, edited modules remain.
        name if module_version(name).is_some() && regular(&path.join("go.mod")) => Some(path),
        _ => None,
    }
}

/// A whole-worktree removal should stop for module sources, fuzz inputs and
/// unfamiliar compiler-cache contents, even if the user disabled these rules.
pub(crate) fn cache_marker(path: &Path) -> bool {
    cache_root(path).is_some_and(|root| !path.ends_with("00") || !build_cache(root))
}

/// Go's `DiskCache.PutExecutable` stores one named binary under `<output ID>-d`.
/// Check the file against the output ID without loading the binary into memory.
#[cfg(unix)]
fn cached_executable(dir: &Path, hash: &str, dev: u64) -> bool {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.dev() == dev) {
        return false;
    }
    let Ok(mut entries) = fs::read_dir(dir) else { return false };
    let Some(Ok(entry)) = entries.next() else { return false };
    if entries.next().is_some() || !entry.file_type().is_ok_and(|t| t.is_file()) {
        return false;
    }
    let Ok(file) = fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(entry.path()) else {
        return false;
    };
    let Ok(md) = file.metadata() else { return false };
    if !md.is_file() || md.dev() != dev || md.nlink() != 1 || md.mode() & 0o111 == 0 || md.len() == 0 {
        return false;
    }
    let mut digest = Sha256::new();
    std::io::copy(&mut file.take(md.len().saturating_add(1)), &mut digest).is_ok_and(|n| n == md.len())
        && format!("{:x}", digest.finalize()) == hash
}

/// Go creates all 256 shards. A shard holds only action and data entries whose
/// first two digits match the directory. Fail closed on new layouts, extra
/// files, unreadable directories, symlinks and the separately managed fuzz corpus.
pub fn build_cache(path: &Path) -> bool {
    let Some(dev) = crate::fsutil::dev_of(path) else { return false };
    if !directory(path) || !regular(&path.join("README")) {
        return false;
    }
    let timestamp = |file: &Path| {
        fs::symlink_metadata(file).is_ok_and(|m| m.is_file() && m.len() <= 32)
            && fs::read_to_string(file).is_ok_and(|t| t.trim().parse::<u64>().is_ok())
    };
    if !timestamp(&path.join("trim.txt")) {
        return false;
    }
    let mut shards = 0;
    let Ok(entries) = fs::read_dir(path) else { return false };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { return false };
        let dir = entry.path();
        if name == "testexpire.txt" {
            if !timestamp(&dir) {
                return false;
            }
            continue;
        }
        if matches!(name, "README" | "trim.txt" | "log.txt" | ".DS_Store") {
            if !regular(&dir) {
                return false;
            }
            continue;
        }
        if name.len() != 2 || !hex(name) || !directory(&dir) || crate::fsutil::dev_of(&dir) != Some(dev) {
            return false;
        }
        let Ok(files) = fs::read_dir(&dir) else { return false };
        for file in files {
            let Ok(file) = file else { return false };
            let id = file.file_name();
            let Some(id) = id.to_str() else { return false };
            let Some(hash) = id.strip_suffix("-a").or_else(|| id.strip_suffix("-d")) else { return false };
            if hash.len() != 64 || !hash.starts_with(name) || !hex(hash) {
                return false;
            }
            match file.file_type() {
                Ok(t) if t.is_file() => {}
                #[cfg(unix)]
                Ok(t) if t.is_dir() && id.ends_with("-d") && cached_executable(&file.path(), hash, dev) => {}
                _ => return false,
            }
        }
        shards += 1;
    }
    shards == 256
}

/// Module caches contain source code. Only report them, even when a downloaded
/// module and its extracted, versioned directory agree. A dotted name alone
/// beside `cache/download` could just as easily be someone's results folder.
pub fn module_cache(path: &Path) -> bool {
    let download = path.join("cache/download");
    if !directory(path) || !directory(&path.join("cache")) || !directory(&download) {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else { return false };
    let mut found = false;
    let mut budget = 1024;
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let host = entry.file_name();
        if host == "cache" || (host == ".DS_Store" && regular(&entry.path())) {
            continue;
        }
        let Some(name) = host.to_str() else { return false };
        let archives = download.join(name);
        if name.starts_with('.') || !name.contains('.') || !directory(&entry.path()) || !directory(&archives) {
            return false;
        }
        if !found {
            found = has_module(&entry.path(), &archives, 0, &mut budget);
        }
    }
    found
}

fn module_version(name: &str) -> Option<(&str, &str)> {
    let (module, version) = name.split_once("@v")?;
    (crate::catalog::is_single_name(module) && version.starts_with(|c: char| c.is_ascii_digit())).then_some((module, version))
}

// Walk only matching components of the extraction and download trees together.
fn has_module(dir: &Path, archives: &Path, depth: usize, left: &mut usize) -> bool {
    if depth >= 10 || *left == 0 {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        if *left == 0 {
            return false;
        }
        *left -= 1;
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((module, version)) = module_version(name) {
            let source = archives.join(module);
            let versions = source.join("@v");
            if directory(&source)
                && directory(&versions)
                && ["mod", "zip", "ziphash"].iter().all(|ext| regular(&versions.join(format!("v{version}.{ext}"))))
            {
                return true;
            }
        } else {
            let child = archives.join(name);
            if directory(&child) && has_module(&entry.path(), &child, depth + 1, left) {
                return true;
            }
        }
    }
    false
}

#[cfg(all(test, unix))]
#[test]
fn executable_entries_require_one_binary_matching_the_output_id() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let base = std::env::temp_dir().join(format!("poo-go-executable-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let cache = base.join("cache");
    for n in 0..256 {
        fs::create_dir_all(cache.join(format!("{n:02x}"))).unwrap();
    }
    fs::write(cache.join("README"), "This directory holds cached build artifacts from the Go build system.\n").unwrap();
    fs::write(cache.join("trim.txt"), "1735689600").unwrap();
    let data = b"example cached executable";
    let hash = crate::util::sha256_hex(data);
    let shard = cache.join(&hash[..2]);
    let dir = shard.join(format!("{hash}-d"));
    let bin = dir.join("main");
    fs::create_dir(&dir).unwrap();
    assert!(!build_cache(&cache));
    fs::write(&bin, data).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!build_cache(&cache));
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(build_cache(&cache));
    assert!(!cached_executable(&dir, &hash, crate::fsutil::dev_of(&dir).unwrap() ^ 1));

    let action = shard.join(format!("{hash}-a"));
    fs::rename(&dir, &action).unwrap();
    assert!(!build_cache(&cache));
    fs::rename(&action, &dir).unwrap();
    fs::write(dir.join("notes"), "keep").unwrap();
    assert!(!build_cache(&cache));
    fs::remove_file(dir.join("notes")).unwrap();
    fs::write(&bin, b"changed cached executable").unwrap();
    assert!(!build_cache(&cache));
    fs::write(&bin, data).unwrap();
    assert!(build_cache(&cache));

    let outside = base.join("copy");
    fs::hard_link(&bin, &outside).unwrap();
    assert!(!build_cache(&cache));
    fs::remove_file(&bin).unwrap();
    symlink(&outside, &bin).unwrap();
    assert!(!build_cache(&cache));
    fs::remove_file(&bin).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::rename(&outside, bin.join("nested")).unwrap();
    assert!(!build_cache(&cache));
    fs::remove_dir_all(&base).unwrap();
}
