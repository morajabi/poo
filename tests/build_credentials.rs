use poo::{
    catalog,
    clean::{self, CleanOptions},
    config::Config,
    model::RiskLevel,
};

#[test]
#[cfg_attr(windows, ignore = "cleaning is not supported on Windows yet")]
fn credentials_added_after_scan_are_rechecked() {
    let base = std::env::temp_dir().join(format!("poo-credential-recheck-{}", std::process::id()));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(self.0.join("home/project/target/release/a/b"), std::fs::Permissions::from_mode(0o700));
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(base.clone());
    let home = base.join("home");
    let target = home.join("project/target");
    std::fs::create_dir_all(target.join("release/a/b")).unwrap();
    std::fs::write(home.join("project/Cargo.toml"), "").unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_CLEAN_ONLY_UNDER", &home);
    let mut cfg = Config::load().unwrap();
    cfg.scan.min_item_bytes = 1;
    let cat = catalog::load(&cfg);
    std::fs::write(target.join("release/blob"), "synthetic build output").unwrap();
    let options = poo::scan::ScanOptions { roots: Some(vec![home.join("project")]), roots_only: true, no_providers: true, ..Default::default() };
    let report = poo::scan::scan(&cfg, &cat, &options);
    let item = report.items.iter().find(|i| i.rule == "rust.target").expect("target in report").clone();
    assert!(clean::admit(&item, &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() }, &[]).is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let blocked = target.join("release/a/b");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged users can still read the directory, so this case requires non-root.
        if std::fs::read_dir(&blocked).is_err() {
            let force = CleanOptions { mode: RiskLevel::Force, ..Default::default() };
            assert!(clean::admit(&item, &cat, &CleanOptions::default(), &[]).is_err());
            assert!(clean::admit(&item, &cat, &force, &[]).is_ok());
            assert!(clean::admit(&item, &cat, &CleanOptions { unattended: true, ..force }, &[]).is_err());
        } else {
            eprintln!("skipping unreadable-directory checks: directory is readable");
        }
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let late_key = target.join("release/release.key");
    std::fs::write(&late_key, "synthetic").unwrap();
    assert!(clean::admit(&item, &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() }, &[]).is_err());
    std::fs::remove_file(late_key).unwrap();
    std::fs::write(target.join("release/.env.local"), "synthetic").unwrap();
    for opts in [
        CleanOptions { actor: "schedule:test".into(), mode: RiskLevel::Force, ..Default::default() },
        CleanOptions { unattended: true, mode: RiskLevel::Force, ..Default::default() },
        CleanOptions { actor: "hook:test".into(), mode: RiskLevel::Force, ..Default::default() },
    ] {
        let error = clean::admit(&item, &cat, &opts, &[]).unwrap_err();
        assert!(error.contains("only removed when someone picks it"), "{error}");
    }
    let mut owner = item.clone();
    owner.action.kind = poo::model::ActionKind::Command;
    owner.meta.insert("owner_cleanup".into(), true.into());
    let err = clean::admit(&owner, &cat, &CleanOptions { actor: "schedule:test".into(), mode: RiskLevel::Force, ..Default::default() }, &[]).unwrap_err();
    assert!(err.contains("likely credential"), "{err}");
    let error = clean::admit(&item, &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() }, &[]).unwrap_err();
    assert!(error.contains("rescan"), "{error}");
    // An incomplete-check risk must not stand in for a credential risk.
    let mut incomplete_risk_item = item.clone();
    incomplete_risk_item.risks.push(poo::model::Risk::new("credential-check-incomplete", RiskLevel::Force, "incomplete"));
    let error = clean::admit(&incomplete_risk_item, &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() }, &[]).unwrap_err();
    assert!(error.contains("rescan"), "{error}");
    // Scans keep a folder's answer while its sizes stay the same. A rename into a credential's
    // name changes none of them: cleaning still finds it and the next scan looks again.
    std::fs::remove_file(target.join("release/.env.local")).unwrap();
    let report = poo::scan::scan(&cfg, &cat, &options);
    let unflagged = report.items.iter().find(|i| i.rule == "rust.target").expect("target in report").clone();
    assert!(!unflagged.risks.iter().any(|r| r.tag == "credential"));
    std::fs::rename(target.join("release/blob"), target.join("release/.env")).unwrap();
    let report = poo::scan::scan(&cfg, &cat, &options);
    let cached = report.items.iter().find(|i| i.rule == "rust.target").unwrap().clone();
    assert!(!cached.risks.iter().any(|r| r.tag == "credential"), "the kept answer stands");
    let error = clean::admit(&cached, &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() }, &[]).unwrap_err();
    assert!(error.contains("rescan"), "{error}");
    let report = poo::scan::scan(&cfg, &cat, &options);
    assert!(report.items.iter().any(|i| i.rule == "rust.target" && i.risks.iter().any(|r| r.tag == "credential")));
    std::fs::rename(target.join("release/.env"), target.join("release/blob")).unwrap();
    std::fs::write(target.join("private.key"), "synthetic secret sentinel").unwrap();
    let report = poo::scan::scan(&cfg, &cat, &options);
    let found = report.items.iter().find(|i| i.rule == "rust.target").expect("target in report");
    assert!(found.tier.rank() >= poo::model::Tier::Review.rank());
    assert!(found.reasons.iter().any(|r| r == "holds a likely credential"));
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("synthetic secret sentinel"));
    let warning = serde_json::to_string(&(found.reasons.clone(), found.risks.clone())).unwrap();
    assert!(!warning.contains("private.key"));
    assert!(!warning.contains(&target.to_string_lossy().to_string()));
    let result = clean::clean(&[found.clone()], &cat, &CleanOptions { mode: RiskLevel::Force, ..Default::default() });
    assert_eq!(result.cleaned, 1, "{:?}", result.results);
    assert!(!target.exists());
}
