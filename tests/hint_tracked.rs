//! Git's index can retain an earlier spelling after a case-only rename.
#![cfg(unix)]

use poo::{hints, providers::git::git};
use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

#[test]
fn tracked_names_stay_literal_and_survive_case_only_renames() {
    let base = std::env::temp_dir().join(format!("poo-hint-tracked-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let repo = base.join("repo");
    fs::create_dir(&repo).unwrap();
    std::env::set_var("HOME", &base);
    std::env::set_var("POO_HOME", base.join("poo"));
    std::env::set_var("POO_NO_TELEMETRY", "1");
    std::env::set_var("POO_NO_UPDATE_CHECK", "1");
    let run = |args: &[&str]| assert!(git(&repo, args, 20).is_some(), "git {args:?}");
    run(&["init", "-q"]);
    for name in [":Cache[1]", "build/École"] {
        let dir = repo.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("README"), "tracked").unwrap();
    }
    fs::write(repo.join("   "), "tracked").unwrap();
    run(&["add", "--", "."]);
    // Magic and wildcard characters in these names are literal.
    for name in ["*", ":Cache1", "build/étoile"] {
        fs::create_dir(repo.join(name)).unwrap();
        assert!(!hints::tracked(&repo, &repo.join(name)), "{name}");
    }
    for (old, new) in [(":Cache[1]", ":cache[1]"), ("build/École", "build/école")] {
        fs::rename(repo.join(old), repo.join(new)).unwrap();
        assert_eq!(hints::tracked(&repo, &repo.join(new)), repo.join(old).exists(), "{new}");
    }
    assert!(hints::tracked(&repo, &repo.join("   ")));
    let invalid = repo.join(OsStr::from_bytes(b"bad-\xff"));
    if fs::create_dir(&invalid).is_ok() {
        assert!(hints::tracked(&repo, &invalid));
    }
    fs::remove_dir_all(&base).unwrap();
}
