//! What the scan offers is what a clean would take. The clean refuses some items however
//! often it is asked (outside home and temp, reached through a symlink), so the report says so
//! up front instead of counting them as space to free.

use crate::catalog::Catalog;
use crate::clean::{standing_refusal, symlinked_ancestor, StandingRefusal};
use crate::model::*;
use crate::providers::Raw;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Applies the clean's safety floor to every item it could be asked to clean.
///
/// - Needs a riskier mode: that risk, so plans, the app and agents all see it. An item that
///   counted as not in use is kept instead: poo never cleans it on its own.
/// - Refused in every mode: shown, never offered.
pub(super) fn settle(items: &mut [Item], cat: &Catalog, allowed_roots: &[PathBuf]) {
    items.par_iter_mut().for_each(|i| {
        // A refused hint already says why, from the same check.
        if i.report_only || i.action.kind == ActionKind::None || i.risks.iter().any(|r| r.tag == "hint-refused") {
            return;
        }
        match standing_refusal(i, cat, allowed_roots) {
            None => {}
            Some(StandingRefusal::Below(level, why)) => {
                if i.tier.rank() < Tier::Warm.rank() {
                    i.tier = Tier::Protected;
                }
                i.reasons.insert(0, why.clone());
                i.risks.push(Risk::new("safety-floor", level, why));
            }
            Some(StandingRefusal::Always(why)) => {
                i.tier = Tier::Protected;
                i.action = Action { kind: ActionKind::None, command: None };
                i.report_only = true;
                i.safeguards = vec![format!("poo shows it but never cleans it: {}", why)];
                i.reasons.insert(0, why.clone());
                i.recommend = Some(why);
                i.rebuild = None;
            }
        }
    });
}

/// Drops what was reached through a symlinked folder when the same folder is listed (or is
/// inside something listed) at its real path. The clean only takes the real path, and counting
/// both would count its bytes twice. One listed nowhere else stays, and `settle` says why it
/// cannot be cleaned.
pub(super) fn drop_symlinked_copies(raws: &mut Vec<Raw>) {
    let mut parents: HashMap<PathBuf, bool> = HashMap::new();
    let linked: Vec<bool> = raws
        .iter()
        .map(|r| match r.path.parent() {
            Some(dir) if !r.is_virtual => {
                if let Some(known) = parents.get(dir) {
                    return *known;
                }
                let through = symlinked_ancestor(&r.path).is_some();
                parents.insert(dir.to_path_buf(), through);
                through
            }
            _ => false,
        })
        .collect();
    if !linked.contains(&true) {
        return;
    }
    let mut listed: HashSet<PathBuf> =
        raws.iter().zip(&linked).filter(|(r, l)| !**l && !r.is_virtual).map(|(r, _)| short(&r.path)).collect();
    let mut at = linked.into_iter();
    raws.retain(|r| {
        if at.next() != Some(true) {
            return true;
        }
        let real = match (r.path.parent().and_then(|d| std::fs::canonicalize(d).ok()), r.path.file_name()) {
            (Some(dir), Some(name)) => short(&dir.join(name)),
            _ => return true,
        };
        if real.ancestors().any(|a| listed.contains(a)) {
            return false;
        }
        listed.insert(real);
        true
    });
}

/// macOS's own links at the top of the disk (/tmp is /private/tmp) are one place, not two.
fn short(p: &Path) -> PathBuf {
    match p.strip_prefix("/private") {
        Ok(rest) if ["var", "tmp", "etc"].iter().any(|d| rest.starts_with(d)) => Path::new("/").join(rest),
        _ => p.to_path_buf(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn raw(p: &Path) -> Raw {
        Raw { path: p.to_path_buf(), ..Default::default() }
    }

    #[test]
    fn a_symlinked_copy_goes_only_when_the_real_folder_is_listed() {
        let dir = std::env::temp_dir().join(format!("poo-offer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real/traces/a")).unwrap();
        std::fs::create_dir_all(dir.join("real/other/b")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link2")).unwrap();
        let kept = |paths: &[&str]| {
            let mut raws: Vec<Raw> = paths.iter().map(|p| raw(&dir.join(p))).collect();
            drop_symlinked_copies(&mut raws);
            raws.iter().map(|r| r.path.strip_prefix(&dir).unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        assert_eq!(kept(&["link/traces/a", "real/traces/a"]), ["real/traces/a"]);
        // Already part of a folder listed around it.
        assert_eq!(kept(&["link/traces/a", "real/traces"]), ["real/traces"]);
        // Listed nowhere else: it stays, once.
        assert_eq!(kept(&["link/other/b", "link2/other/b", "real/traces/a"]), ["link/other/b", "real/traces/a"]);
        // The link itself is not something reached through it.
        assert_eq!(kept(&["link", "real/traces/a"]), ["link", "real/traces/a"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn macos_links_are_one_place() {
        assert_eq!(short(Path::new("/private/tmp/x")), Path::new("/tmp/x"));
        assert_eq!(short(Path::new("/private/other/x")), Path::new("/private/other/x"));
    }
}
