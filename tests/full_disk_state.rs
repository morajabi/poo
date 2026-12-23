//! A full disk does not stop the low-disk guard: its rescan cannot save the report, so the
//! report says so and the guard goes on to clean (it used to fail with ENOSPC and free
//! nothing, the moment it was needed most). No `*.tmp-<pid>` file stays behind. Dry runs in
//! a throwaway HOME with POO_READ_ONLY, POO_CLEAN_ONLY_UNDER and POO_ISOLATED; poo's state
//! folder sits on a tiny disk image (a real ENOSPC). macOS only: it mounts the image with
//! hdiutil. One test: env vars are process-wide.
#![cfg(target_os = "macos")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Detaches the disk image however the test ends.
struct Mounted(PathBuf);

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").args(["detach", "-force", "-quiet"]).arg(&self.0).status();
    }
}

/// Writes until the volume refuses.
fn fill(vol: &Path) {
    let mut out = std::fs::File::create(vol.join("filler")).unwrap();
    let chunk = vec![0u8; 64 * 1024];
    while matches!(out.write(&chunk), Ok(n) if n > 0) && out.flush().is_ok() {}
    let small = vec![0u8; 4096];
    while matches!(out.write(&small), Ok(n) if n > 0) && out.flush().is_ok() {}
}

fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp-") || n.ends_with(".tmp"))
        .collect()
}

#[test]
fn the_guard_cleans_when_the_state_folder_is_full() {
    let base = std::env::temp_dir().join(format!("poo-full-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(&base).unwrap();
    let home = base.join("home");
    let vol = base.join("vol");
    for d in [home.join("dev"), base.join("poo/config/mods"), vol.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    // A cache unused for a month: the guard's to clean.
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
    std::fs::write(base.join("poo/config/config.toml"), "roots = [\"~/dev\"]\n[scan]\nmin_item_bytes = 1\n").unwrap();

    let img = base.join("state.dmg");
    // APFS, as on a Mac's own disk: full, it still creates empty files, which is how the
    // temporary files of failed writes stayed behind.
    let made = Command::new("hdiutil").args(["create", "-quiet", "-size", "8m", "-fs", "APFS", "-volname", "poo-full-state"]).arg(&img).status().unwrap();
    assert!(made.success(), "hdiutil create");
    let att = Command::new("hdiutil").args(["attach", "-quiet", "-nobrowse", "-mountpoint"]).arg(&vol).arg(&img).status().unwrap();
    assert!(att.success(), "hdiutil attach");
    let _mounted = Mounted(vol.clone());
    let state = vol.join("state");
    std::fs::create_dir_all(&state).unwrap();

    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_STATE_DIR", &state);
    std::env::set_var("POO_READ_ONLY", "1");
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_ISOLATED", "1");

    // Always below its trigger: the guard runs whatever the test machine's disk holds.
    let guard = poo::config::Schedule {
        when_free_below: Some("100%".into()),
        target_free: Some("100%".into()),
        ..poo::schedule::presets().into_iter().find(|p| p.0 == "guard").unwrap().2
    };
    let run = || {
        let ctx = poo::ops::Ctx::load().unwrap();
        poo::schedule::run(&ctx, &guard, true)
    };

    // A run with room leaves its report and lock files, as on any machine that used poo.
    let rec = run().unwrap();
    assert_eq!(rec.cleaned, 1, "{:?}", rec);
    assert!(state.join("report.json").is_file());

    fill(&vol);
    assert!(std::fs::write(state.join("probe"), vec![0u8; 64 * 1024]).is_err(), "the state volume is full");
    let _ = std::fs::remove_file(state.join("probe"));

    let rec = run().unwrap_or_else(|e| panic!("the guard failed on a full disk: {:#}", e));
    assert_eq!(rec.status, "dry-run", "{:?}", rec);
    assert_eq!(rec.cleaned, 1, "the guard still cleans: {:?}", rec);
    assert!(leftovers(&state).is_empty(), "no temporary file stays behind: {:?}", leftovers(&state));

    // A scan says why its report was not saved, and still answers.
    let ctx = poo::ops::Ctx::load().unwrap();
    let r = poo::scan::scan_auto_saved(&ctx.cfg, &ctx.cat, &poo::scan::ScanOptions::default()).unwrap();
    assert!(r.warnings.iter().any(|w| w.starts_with("Could not save this scan")), "{:?}", r.warnings);
    assert!(r.items.iter().any(|i| i.rule == "fake.old"), "the scan still found the cache");
    assert!(leftovers(&state).is_empty(), "no temporary file stays behind: {:?}", leftovers(&state));

    drop(_mounted);
    let _ = std::fs::remove_dir_all(&base);
}
