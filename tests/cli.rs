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
    assert!(roots(&home)["roots"].as_array().unwrap().iter().any(|r| std::path::Path::new(r.as_str().unwrap()).ends_with("dev")));
    // What `poo setup` writes when ~/dev is turned down.
    std::fs::write(home.join(".poo/config/config.toml"), "[scan]\nexclude = [\"~/dev\"]\n").unwrap();
    assert_eq!(roots(&home)["roots"], serde_json::json!([]));
    // Adding it on purpose takes it back out of the exclusions.
    let o = poo_in(&home, &["roots", "add", "~/dev", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(roots(&home)["roots"].as_array().unwrap().iter().any(|r| std::path::Path::new(r.as_str().unwrap()).ends_with("dev")));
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
    let root = poo::util::canonicalize(home.join("sandbox")).unwrap();
    assert!(paths.iter().any(|p| std::path::Path::new(p).ends_with("app/target")), "{:?}", paths);
    assert!(paths.iter().all(|p| p.starts_with(root.to_str().unwrap())), "outside the root: {:?}", paths);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
#[cfg(unix)]
fn scan_skips_index_checks_below_the_display_threshold() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir().join(format!("poo-cli-threshold-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let home = fs::canonicalize(&base).unwrap();
    let root = home.join("dev");
    let state = home.join(".poo");
    fs::create_dir_all(state.join("config")).unwrap();
    fs::write(state.join("config/config.toml"), "[scan]\nmin_item_bytes = 1000000\n").unwrap();
    for (name, bytes) in [("tiny", 64), ("generated", 1_500_000), ("tracked", 1_500_000)] {
        let project = root.join(name);
        fs::create_dir_all(project.join("node_modules")).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("node_modules/vendor.js"), vec![b'x'; bytes]).unwrap();
    }
    let git = poo::util::which("git").unwrap();
    for args in [["init", "-q"], ["add", "tracked/node_modules/vendor.js"]] {
        let status = Command::new(&git).current_dir(&root).env_clear().env("HOME", &home).args(args).status().unwrap();
        assert!(status.success());
    }
    let shim = home.join("git");
    fs::write(&shim, "#!/bin/sh\necho \"$*\" >>\"$HOME/calls\"\nexec \"$REAL_GIT\" \"$@\"\n").unwrap();
    fs::set_permissions(shim, fs::Permissions::from_mode(0o755)).unwrap();
    let scan = Command::new(env!("CARGO_BIN_EXE_poo"))
        .args(["scan", "--json", "--root"])
        .arg(&root)
        .env_clear()
        .env("HOME", &home)
        .env("POO_HOME", &state)
        .env("REAL_GIT", git)
        .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", home.display()))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_GH", "1")
        .env("POO_NO_TELEMETRY", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .output()
        .unwrap();
    assert!(scan.status.success(), "{}", String::from_utf8_lossy(&scan.stderr));
    let report: poo::model::Report = serde_json::from_slice(&fs::read(state.join("state/report.json")).unwrap()).unwrap();
    assert_eq!(report.items.len(), 2);
    for (name, protected) in [("tracked", true), ("generated", false)] {
        let path = root.join(name).join("node_modules");
        let item = report.items.iter().find(|i| std::path::Path::new(&i.path) == path).unwrap();
        assert_eq!(item.report_only, protected);
    }
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert!(calls.contains("tracked/node_modules") && !calls.contains("tiny/node_modules"), "{calls}");
    fs::remove_dir_all(base).unwrap();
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
fn a_schedule_shows_every_setting_and_mistakes_say_what_to_do() {
    let home = std::env::temp_dir().join(format!("poo-cli-schedule-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".poo/config")).unwrap();
    let config = home.join(".poo/config/config.toml");
    std::fs::write(&config, "[[schedule]]\nid = \"guard\"\nplan = \"emergency\"\nevery = \"15m\"\nwhen_free_below = \"20G\"\ntarget_free = \"50G\"\nmax_bytes = \"30G\"\nenabled = false\n").unwrap();
    let run = |args: &[&str], agent: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_poo"));
        c.args(args).env("HOME", &home).env("POO_HOME", home.join(".poo")).env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1").env("COLUMNS", "100");
        c.env("POO_AGENT", if agent { "test" } else { "0" });
        let o = c.output().unwrap();
        (o.status.code(), String::from_utf8(o.stdout).unwrap() + &String::from_utf8(o.stderr).unwrap())
    };
    let (code, shown) = run(&["schedule", "show", "guard", "--text"], false);
    assert_eq!(code, Some(0), "{shown}");
    for (k, _) in poo::schedule::KEYS {
        assert!(shown.contains(&format!("  {k} ")), "{k} is missing:\n{shown}");
    }
    assert!(shown.contains("5G (default)") && shown.contains("30G"), "{shown}");
    assert!(widest(&shown) <= 104, "{shown}");

    let before = std::fs::read_to_string(&config).unwrap();
    for (args, code, says) in [
        (&["schedule", "set", "guard", "clean_in_use=never"][..], 2, "clean_in_use_when_free_below"),
        (&["schedule", "set", "guard", "target_free=10G"], 2, "at least when_free_below"),
        (&["schedule", "set", "nope", "every=1d"], 3, "poo schedule presets"),
        (&["config", "set", "schedule.guard.target_free", "60G"], 2, "poo schedule set guard"),
    ] {
        let (got, text) = run(args, false);
        assert!(got == Some(code) && text.contains(says), "{args:?}: {got:?} {text}");
    }
    // An agent has to ask first, and gets told what the schedule would do.
    let (code, text) = run(&["schedule", "set", "guard", "clean_in_use_when_free_below=never"], true);
    assert!(code == Some(5) && text.contains("Never cleans things in use"), "{code:?} {text}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before, "nothing was saved");

    let (code, text) = run(&["schedule", "set", "guard", "clean_in_use_when_free_below=never"], false);
    assert_eq!(code, Some(0), "{text}");
    let saved = std::fs::read_to_string(&config).unwrap();
    for line in ["clean_in_use_when_free_below = \"never\"", "max_bytes = \"30G\"", "target_free = \"50G\"", "enabled = false"] {
        assert!(saved.contains(line), "{line}:\n{saved}");
    }
    let _ = std::fs::remove_dir_all(&home);
}
