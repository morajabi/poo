//! Agent history contains user data. Exercise the path rules against a disposable HOME.
#![cfg(unix)]
use poo::{catalog, clean, config::Config, model::*, ops, plan, scan::{self, ScanOptions}};
use std::{fs, path::Path};

#[test]
fn pastes_need_review_and_cursor_state_is_report_only() {
    let base = std::env::temp_dir().join(format!("poo-agent-history-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let home = base.join("home");
    let cursor = "Library/Application Support/Cursor/User/globalStorage";
    for path in [".claude/paste-cache/paste", ".claude/session-env/vars", ".claude/projects/project/log",
                 &format!("{cursor}/state.vscdb"), &format!("{cursor}/state.vscdb-wal"), &format!("{cursor}/state.vscdb-shm"),
                 &format!("{cursor}/state.vscdb.backup")] {
        let p = home.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![1u8; 100_000]).unwrap();
    }
    fs::create_dir_all(base.join("root")).unwrap();
    fs::create_dir_all(base.join("tmp")).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("TMPDIR", base.join("tmp"));
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_ISOLATED", "1");
    std::env::set_var("POO_NO_TELEMETRY", "1");
    let mut cfg = Config::default();
    cfg.scan.min_item_bytes = 1;
    let cat = catalog::load(&cfg);
    let opts = ScanOptions { roots: Some(vec![base.join("root")]), no_providers: true, ..Default::default() };
    let report = scan::scan(&cfg, &cat, &opts);
    let item = |rel: &str| {
        let path = home.join(rel);
        let i = report.items.iter().find(|i| Path::new(&i.path) == path).unwrap_or_else(|| panic!("missing {rel}"));
        assert_eq!(i.cost, Cost::Data);
        assert!(i.bytes > 0);
        assert!(!cat.plans.iter().any(|p| plan::eligible(p, i)));
        i
    };
    for rel in [".claude/paste-cache", ".claude/session-env"] {
        let i = item(rel);
        assert_eq!(i.tier, Tier::Review);
        assert!(clean::admit_static(i, &cat, RiskLevel::Standard, Some(Tier::Warm), &[]).is_err());
        // A pre-upgrade report still names the old scratch rule and has no warning.
        let mut old = i.clone();
        old.rule = "claude.scratch".into();
        old.tier = Tier::Junk;
        old.cost = Cost::None;
        old.risks.clear();
        old.meta.insert("contents".into(), true.into());
        assert!(clean::admit_static(&old, &cat, RiskLevel::Standard, None, &[]).unwrap_err().contains("no longer covered"));
    }
    let tip = item(".claude/projects/project").recommend.as_deref().unwrap();
    assert!(tip.contains("cleanupPeriodDays") && tip.contains("--dry-run"));
    for suffix in ["", "-wal", "-shm", ".backup"] {
        let i = item(&format!("{cursor}/state.vscdb{suffix}"));
        assert_eq!(i.action.kind, ActionKind::None);
        assert!(cat.bucket(&i.bucket).unwrap().report_only);
        assert!(i.report_only && i.recommend.as_deref().unwrap().contains("GC Agent KV Blobs"));
        assert!(ops::resolve_ids(&report, std::slice::from_ref(&i.id)).is_err());
        assert!(clean::admit_static(i, &cat, RiskLevel::Danger, None, &[]).is_err());
    }
    // A wildcard elsewhere in the rule cannot authorize an arbitrary old
    // path, or cross a directory boundary. The same holds for each children.
    let mut cached = item(".claude/paste-cache").clone();
    cached.rule = "claude.scratch".into();
    let mut cat = cat;
    let scratch = cat.rules.iter_mut().find(|r| r.id == cached.rule).unwrap();
    scratch.paths.push("~/.claude/*-cache".into());
    let covered = |i: &Item| {
        clean::admit_static(i, &cat, RiskLevel::Danger, None, &[]).is_ok()
    };
    assert!(covered(&cached));
    for rel in [".claude/session-env", ".claude/nested/paste-cache", ".claude/paste-cache/sub"] {
        cached.path = home.join(rel).to_string_lossy().into();
        assert!(!covered(&cached), "{rel}");
    }
    cached.rule = "codex.tmp".into();
    for rel in [".codex/.tmp/foo.lock", ".codex/.tmp/foo/bar", ".codex/not-tmp/foo"] {
        cached.path = home.join(rel).to_string_lossy().into();
        assert!(!covered(&cached), "{rel}");
    }
    fs::remove_dir_all(&base).unwrap();
}
