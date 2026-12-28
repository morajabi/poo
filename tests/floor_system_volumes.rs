//! The floor's one exception (standard cleans below a configured root on an external volume)
//! covers drives and volumes the user added, never the ones macOS mounts for itself under
//! /Volumes (Recovery, mounted `nobrowse` from the boot container). Read-only: only the floor
//! is asked; nothing is deleted.
#![cfg(target_os = "macos")]

use poo::model::*;
use std::path::{Path, PathBuf};
use std::process::Command;

fn item(path: &Path) -> Item {
    serde_json::from_value(serde_json::json!({
        "id": "x", "path": path, "name": "x", "rule": "rust.target",
        "bucket": "build", "group": "G", "bytes": 1, "total_bytes": 1, "total_frees": 1, "files": 0, "tier": "cold",
        "cost": "rebuild", "reasons": [], "action": {"kind": "delete"},
    }))
    .unwrap()
}

/// A small APFS image attached under /Volumes, detached on drop.
struct Mounted(PathBuf);
impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil").args(["detach", "-quiet", "-force"]).arg(&self.0).status();
    }
}

fn attach(img: &Path, browse: bool) -> Option<Mounted> {
    let mut args = vec!["attach", "-quiet", "-plist"];
    if !browse {
        args.push("-nobrowse");
    }
    let out = Command::new("hdiutil").args(&args).arg(img).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mp = text.split("<key>mount-point</key>").nth(1)?.split("<string>").nth(1)?.split("</string>").next()?;
    Some(Mounted(PathBuf::from(mp)))
}

#[test]
fn only_volumes_the_user_added_count_as_external() {
    // macOS's own Recovery volume, when this Mac shows one.
    if let Some(dir) = std::fs::read_dir("/Volumes/Recovery").ok().and_then(|rd| rd.flatten().map(|e| e.path()).find(|p| p.is_dir())) {
        let roots = poo::clean::safe_configured_roots(&[dir.to_string_lossy().to_string()]);
        assert!(roots.is_empty(), "Recovery volume accepted as a configured root: {:?}", roots);
        let target = dir.join("usr/standalone");
        assert!(poo::clean::floor_check_rule(&item(&target), None, RiskLevel::Standard, &roots).is_err());
    }

    let tmp = std::env::temp_dir().join(format!("poo-vol-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let img = tmp.join("v.dmg");
    let name = format!("PooVol{}", std::process::id());
    let ok = Command::new("hdiutil")
        .args(["create", "-quiet", "-size", "8m", "-fs", "APFS", "-volname", &name])
        .arg(&img)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("hdiutil create failed; skipping the disk image half");
        return;
    }
    for browse in [true, false] {
        let Some(m) = attach(&img, browse) else {
            eprintln!("hdiutil attach failed; skipping");
            return;
        };
        let root = m.0.join("dev");
        std::fs::create_dir_all(root.join("app/target")).unwrap();
        let roots = poo::clean::safe_configured_roots(&[root.to_string_lossy().to_string()]);
        let res = poo::clean::floor_check_rule(&item(&root.join("app/target")), None, RiskLevel::Standard, &roots);
        if browse {
            assert_eq!(roots.len(), 1, "a volume the user mounted counts");
            assert!(res.is_ok(), "{:?}", res);
        } else {
            assert!(roots.is_empty(), "a nobrowse (system) volume counted: {:?}", roots);
            assert!(res.is_err());
        }
        drop(m);
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
