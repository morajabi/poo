//! The `poo` binary as people and scripts meet it: help, errors and exit codes.
//! Nothing here scans past a throwaway HOME (`POO_ISOLATED`).

use std::process::Command;

fn poo(args: &[&str], cols: &str) -> std::process::Output {
    // An empty, isolated home keeps the commands that scan (`ls`, `show`) quick and off real
    // files: no Homebrew, simctl or system-wide paths.
    let home = std::env::temp_dir().join(format!("poo-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(args)
        .env("HOME", &home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("COLUMNS", cols)
        .env_remove("NO_COLOR")
        .output()
        .unwrap()
}

fn widest(s: &str) -> usize {
    s.lines().map(|l| l.chars().count()).max().unwrap_or(0)
}

#[test]
fn help_is_grouped_and_fits_80_columns() {
    let o = poo(&["--help"], "80");
    assert!(o.status.success());
    let h = String::from_utf8(o.stdout).unwrap();
    for heading in ["Look:", "Clean:", "Keep it tidy:", "Agents:", "Set up and extend:", "Options:"] {
        assert!(h.contains(heading), "--help has no `{}` section:\n{}", heading, h);
    }
    assert!(widest(&h) <= 80, "--help is wider than 80 columns:\n{}", h);
    assert!(!h.contains("\x1b["), "--help to a pipe has escape codes");
}

#[test]
fn piped_errors_are_json_with_hints_and_exit_codes() {
    let o = poo(&["show", "nope-not-an-id"], "80");
    assert_eq!(o.status.code(), Some(3));
    let e: serde_json::Value = serde_json::from_slice(&o.stderr).unwrap();
    assert_eq!(e["error"]["kind"], "not_found");
    assert!(e["error"]["hint"].as_str().is_some_and(|h| h.contains("poo ls")));

    let o = poo(&["ls", "no-such-bucket", "--text"], "80");
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8(o.stderr).unwrap();
    assert!(err.starts_with("error: unknown bucket"), "{}", err);
    assert!(err.contains("hint: buckets:"), "{}", err);
}

#[test]
fn unknown_command_suggests_the_close_one() {
    let o = poo(&["lss"], "80");
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("'ls'"));
}

fn poo_in(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(args)
        .env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_AGENT", "0")
        .env_remove("POO_CONFIG_DIR")
        .env_remove("POO_STATE_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .env("COLUMNS", "80")
        .output()
        .unwrap()
}

fn usage_error(o: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert_eq!(o.status.code(), Some(2), "{}", err);
    err
}

#[test]
fn typos_in_ids_fail_with_the_close_one() {
    let err = usage_error(&poo(&["integration", "install", "claud", "--text"], "80"));
    assert!(err.contains("unknown agent `claud`; did you mean `claude`?") && err.contains("hint: agents: claude, codex"), "{}", err);
    let err = usage_error(&poo(&["hooks", "install", "codx", "--text"], "80"));
    assert!(err.contains("did you mean `codex`?"), "{}", err);
    let err = usage_error(&poo(&["mods", "enable", "nope", "--text"], "80"));
    assert!(err.contains("unknown mod `nope`") && err.contains("hint: mods: core"), "{}", err);
    let err = usage_error(&poo(&["config", "set", "foo.bar", "1", "--text"], "80"));
    assert!(err.contains("unknown setting `foo.bar`") && err.contains("poo config keys") && !err.contains("expected one of"), "{}", err);
    let err = usage_error(&poo(&["config", "get", "safety.kep", "--text"], "80"));
    assert!(err.contains("did you mean `safety.keep`?"), "{}", err);
    let err = usage_error(&poo(&["roots", "add", "/no/such/poo/dir", "--text"], "80"));
    assert!(err.contains("does not exist") && err.contains("hint: pass a folder"), "{}", err);
    let err = usage_error(&poo(&["projects", "set", "/no/such/poo/dir", "stale", "--text"], "80"));
    assert!(err.contains("does not exist"), "{}", err);
    // An unknown backup is not found, not "needs --yes".
    let o = poo(&["backups", "restore", "nope", "--text"], "80");
    assert_eq!(o.status.code(), Some(3), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn folders_turned_down_in_setup_stay_out() {
    let home = std::env::temp_dir().join(format!("poo-cli-roots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("dev")).unwrap();
    std::fs::create_dir_all(home.join(".poo/config")).unwrap();
    let roots = |home: &std::path::Path| -> serde_json::Value { serde_json::from_slice(&poo_in(home, &["roots", "--json"]).stdout).unwrap() };
    assert!(roots(&home)["roots"].as_array().unwrap().iter().any(|r| r.as_str().unwrap().ends_with("/dev")));
    // What `poo setup` writes when ~/dev is turned down.
    std::fs::write(home.join(".poo/config/config.toml"), "[scan]\nexclude = [\"~/dev\"]\n").unwrap();
    assert_eq!(roots(&home)["roots"], serde_json::json!([]));
    // Adding it on purpose takes it back out of the exclusions.
    let o = poo_in(&home, &["roots", "add", "~/dev", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(roots(&home)["roots"].as_array().unwrap().iter().any(|r| r.as_str().unwrap().ends_with("/dev")));
    let cfg = std::fs::read_to_string(home.join(".poo/config/config.toml")).unwrap();
    assert!(!cfg.contains("exclude"), "{}", cfg);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn scan_root_walks_only_that_folder() {
    let home = std::env::temp_dir().join(format!("poo-cli-root-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let sandbox = home.join("sandbox/app");
    std::fs::create_dir_all(sandbox.join("target/debug")).unwrap();
    std::fs::write(sandbox.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(sandbox.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    // A global cache that a default scan would list.
    std::fs::create_dir_all(home.join("Library/Caches/com.example.app")).unwrap();
    std::fs::write(home.join("Library/Caches/com.example.app/blob"), vec![1u8; 3_000_000]).unwrap();
    let o = poo_in(&home, &["scan", "--root", sandbox.parent().unwrap().to_str().unwrap(), "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = poo_in(&home, &["ls", "-n", "0", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let paths: Vec<&str> = v["items"].as_array().unwrap().iter().map(|i| i["path"].as_str().unwrap()).collect();
    let root = std::fs::canonicalize(home.join("sandbox")).unwrap();
    assert!(paths.iter().any(|p| p.ends_with("app/target")), "{:?}", paths);
    assert!(paths.iter().all(|p| p.starts_with(root.to_str().unwrap())), "outside the root: {:?}", paths);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn status_words_from_ls_work_as_tier_filters() {
    for t in ["unused", "in use", "in-use", "check-first", "cold"] {
        let o = poo(&["ls", "--tier", t, "--text"], "80");
        assert!(o.status.success(), "--tier {}: {}", t, String::from_utf8_lossy(&o.stderr));
    }
    let o = poo(&["ls", "--tier", "nope", "--text"], "80");
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unused, idle, in-use, active-now, check-first, kept"));
}

#[test]
fn sizes_need_a_unit() {
    for args in [&["free", "20", "--dry-run", "--text"][..], &["ls", "--min", "500", "--text"], &["plan", "emergency", "--free", "20", "--text"]] {
        let o = poo(args, "80");
        assert_eq!(o.status.code(), Some(2), "{:?}", args);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("`") && err.contains("needs a unit") && err.contains("hint: try 20G or 500M"), "{:?}: {}", args, err);
    }
}

#[test]
fn rules_explain_and_show_have_a_text_view() {
    let o = poo(&["rules", "explain", "/no/such/poo/path", "--text"], "80");
    assert!(o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "No rule matches /no/such/poo/path (it does not exist).");
    assert!(o.stderr.is_empty(), "noise on stderr: {}", String::from_utf8_lossy(&o.stderr));

    let o = poo(&["rules", "show", "rust.target", "--text"], "80");
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.starts_with("rust.target  "), "{}", out);
    assert!(out.contains("comes back with cargo build"), "{}", out);
    assert!(!out.contains('{'), "still JSON: {}", out);
}

#[test]
fn saved_preview_pins_items_and_reports_text() {
    let home = std::env::temp_dir().join(format!("poo-preview-cli-{}", std::process::id()));
    let root = home.join("sandbox");
    let app = root.join("app");
    std::fs::create_dir_all(app.join("target/debug")).unwrap();
    std::fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(app.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 60);
    for path in [app.join("target/debug/big"), app.join("target/debug"), app.join("target")] {
        std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_modified(old).set_accessed(old)).unwrap();
    }
    let sibling = root.join("sibling");
    std::fs::create_dir_all(sibling.join("target/debug")).unwrap();
    std::fs::write(sibling.join("Cargo.toml"), "[package]\nname = \"sibling\"\n").unwrap();
    std::fs::write(sibling.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    for path in [sibling.join("target/debug/big"), sibling.join("target/debug"), sibling.join("target")] {
        std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_modified(old).set_accessed(old)).unwrap();
    }
    let scan = |home: &std::path::Path| poo_in(home, &["scan", "--root", root.to_str().unwrap(), "--json"]);
    assert!(scan(&home).status.success());
    let out = poo_in(&home, &["plan", "deep", "--dangerously-include-protected", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = plan["preview"].as_str().unwrap();
    assert!(!plan["items"].as_array().unwrap().is_empty(), "{plan}");
    let previews = home.join(".poo/state/previews");
    let stale_tmp = previews.join(".abcdef123456.12345.tmp");
    let unrelated = previews.join("other.tmp");
    std::fs::write(&stale_tmp, "old").unwrap();
    std::fs::write(&unrelated, "old").unwrap();
    let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for path in [&stale_tmp, &unrelated] {
        std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_modified(stale)).unwrap();
    }
    let text = poo_in(&home, &["plan", "deep", "--dangerously-include-protected", "--text"]);
    assert!(!stale_tmp.exists());
    assert!(unrelated.exists());
    assert!(String::from_utf8_lossy(&text.stdout).contains("poo clean --preview"));
    let new_app = root.join("new");
    std::fs::create_dir_all(new_app.join("target/debug")).unwrap();
    std::fs::write(new_app.join("Cargo.toml"), "[package]\nname = \"new\"\n").unwrap();
    std::fs::write(new_app.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    assert!(scan(&home).status.success());
    let result = poo_in(&home, &["clean", "--preview", id, "--dry-run", "--dangerously-include-protected", "--json"]);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let result: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result["results"].as_array().unwrap().len(), plan["items"].as_array().unwrap().len());
    assert!(!result.to_string().contains("new/target"));
    std::fs::rename(app.join("target"), app.join("old-target")).unwrap();
    std::fs::create_dir_all(app.join("target/debug")).unwrap();
    std::fs::rename(app.join("Cargo.toml"), app.join("Cargo.toml.saved")).unwrap();
    let replaced = poo_in(&home, &["clean", "--preview", id, "--dry-run", "--dangerously-include-protected", "--json"]);
    let replaced: serde_json::Value = serde_json::from_slice(&replaced.stdout).unwrap();
    let rows = replaced["results"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["reason"].as_str().is_some_and(|v| v.contains("replaced since the preview"))), "{replaced}");
    assert!(rows.iter().any(|r| r["path"].as_str().is_some_and(|p| p.ends_with("sibling/target")) && r["status"] == "would-clean"), "{replaced}");
    assert!(!replaced.to_string().contains("new/target"));
    assert!(scan(&home).status.success());
    let missing = poo_in(&home, &["clean", "--preview", id, "--dry-run", "--dangerously-include-protected", "--json"]);
    let missing: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    let replaced_row = missing["results"].as_array().unwrap().iter().find(|r| r["path"].as_str().is_some_and(|p| p.ends_with("app/target"))).unwrap();
    assert!(replaced_row["reason"].as_str().unwrap().contains("replaced since the preview"), "{missing}");
    let file = home.join(".poo/state/previews").join(format!("{id}.json"));
    let original: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for (field, value) in [("made_at", serde_json::json!(0)), ("machine", serde_json::json!("another-boot")), ("version", serde_json::json!(999))] {
        let mut altered = original.clone();
        altered[field] = value;
        let bytes = serde_json::to_vec(&altered).unwrap();
        let other_id = poo::util::sha256_hex(&bytes)[..12].to_string();
        std::fs::write(file.parent().unwrap().join(format!("{other_id}.json")), bytes).unwrap();
        let out = poo_in(&home, &["clean", "--preview", &other_id, "--dry-run", "--json"]);
        assert_eq!(out.status.code(), Some(3));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("poo plan"));
        if field == "machine" { assert!(error.contains("before a restart"), "{error}"); }
        if field == "version" { assert!(error.contains("unsupported version"), "{error}"); }
    }
    let mut unavailable = original.clone();
    let saved = unavailable["items"].as_array_mut().unwrap().iter_mut()
        .find(|item| item["path"].as_str().is_some_and(|path| path.ends_with("sibling/target"))).unwrap();
    saved["file"]["created_ns"] = serde_json::Value::Null;
    let bytes = serde_json::to_vec(&unavailable).unwrap();
    let unavailable_id = poo::util::sha256_hex(&bytes)[..12].to_string();
    std::fs::write(file.parent().unwrap().join(format!("{unavailable_id}.json")), bytes).unwrap();
    let result = poo_in(&home, &["clean", "--preview", &unavailable_id, "--dry-run", "--dangerously-include-protected", "--json"]);
    assert!(String::from_utf8_lossy(&result.stdout).contains("creation time was unavailable at preview"));
    for bytes in [br#"{"version":999,"new_shape":true}"#.as_slice(), br#"{"version":2}"#.as_slice()] {
        let malformed_id = poo::util::sha256_hex(bytes)[..12].to_string();
        std::fs::write(file.parent().unwrap().join(format!("{malformed_id}.json")), bytes).unwrap();
        let out = poo_in(&home, &["clean", "--preview", &malformed_id, "--dry-run", "--json"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3));
        assert!(error.contains(if bytes.windows(3).any(|w| w == b"999") { "unsupported version" } else { "invalid data" }), "{error}");
        assert!(!error.contains("expired"), "{error}");
    }
    std::fs::write(file, "{}").unwrap();
    let altered = poo_in(&home, &["clean", "--preview", id, "--dry-run", "--json"]);
    assert_eq!(altered.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&altered.stderr).contains("changed after"));
    let bad = poo_in(&home, &["clean", "--preview", "../x", "--dry-run", "--json"]);
    assert_eq!(bad.status.code(), Some(3));
    let conflict = poo_in(&home, &["clean", "--preview", id, "--plan", "deep", "--dry-run"]);
    assert_eq!(conflict.status.code(), Some(2));
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn preview_save_failure_is_visible_in_cli() {
    use std::os::unix::fs::symlink;
    let home = std::env::temp_dir().join(format!("poo-preview-failure-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".poo/state")).unwrap();
    std::fs::create_dir_all(home.join("other")).unwrap();
    symlink(home.join("other"), home.join(".poo/state/previews")).unwrap();
    let root = home.join("sandbox");
    std::fs::create_dir_all(&root).unwrap();
    let scan = poo_in(&home, &["scan", "--root", root.to_str().unwrap(), "--json"]);
    assert!(scan.status.success());
    let json = poo_in(&home, &["plan", "stale", "--json"]);
    assert!(json.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(plan["preview"].is_null());
    assert!(plan["preview_warning"].as_str().unwrap().contains("Could not save"));
    let text = poo_in(&home, &["plan", "stale", "--text"]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("Could not save"));
    std::fs::remove_dir_all(home).unwrap();
}
