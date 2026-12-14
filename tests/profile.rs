//! Profile tests use only synthetic homes and agent files.
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("poo-profile-{}-{}", std::process::id(), name));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn file(&self, text: &str) -> PathBuf {
        let p = self.0.join("profile.toml");
        std::fs::write(&p, text).unwrap();
        p
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[])
    }
    fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_poo"));
        c.args(args)
            .env("HOME", &self.0)
            .env("POO_HOME", self.0.join("poo"))
            .env("XDG_CONFIG_HOME", self.0.join("xdg-config"))
            .env("XDG_STATE_HOME", self.0.join("xdg-state"))
            .env("PATH", self.0.join("empty-path"))
            .env("POO_ISOLATED", "1")
            .env("POO_NO_LAUNCHD", "1")
            .env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_AGENT", "0");
        for key in [
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
            "PI_CODING_AGENT_DIR",
            "POO_CONFIG_DIR",
            "POO_STATE_DIR",
            "POO_READ_ONLY",
        ] {
            c.env_remove(key);
        }
        c.envs(env.iter().copied());
        c.output().unwrap()
    }
    fn apply(&self, p: &Path, extra: &[&str]) -> Output {
        let mut args = vec!["profile", "apply", p.to_str().unwrap(), "--json"];
        args.extend_from_slice(extra);
        self.run(&args)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn json(o: &Output) -> serde_json::Value {
    assert!(o.status.success(), "stdout: {} stderr: {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn profile_apply_is_idempotent_and_keeps_schedule_separate() {
    let f = Fixture::new("apply");
    let p = f.file("version = 1\nintegrations = ['agents']\n[config]\nroots = ['/no-such-poo-profile-root']\n[config.scan]\nwarm_days = 12\n[[config.schedule]]\nid = 'weekly'\nplan = 'stale'\nevery = '7d'\n");
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(v["plan"]["missing"].to_string().contains("agents"));
    assert!(v["plan"]["missing"].to_string().contains("root"));
    assert_eq!(v["plan"]["scheduler"], "not installed");
    assert!(std::fs::read_to_string(f.0.join("poo/config/config.toml"))
        .unwrap()
        .contains("weekly"));
    assert!(!f.0.join("Library/LaunchAgents").exists());
    let v = json(&f.apply(&p, &["--yes"]));
    assert_eq!(v["changes"].as_array().unwrap().len(), 0);
}

#[test]
fn profile_preview_and_backup_restore() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("backup");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    let original = "# comment\n[scan]\nwarm_days = 7\n";
    let config = f.0.join("poo/config/config.toml");
    std::fs::write(&config, original).unwrap();
    let p = f.file("version=1\n[config.scan]\nwarm_days=12\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert_eq!(v["changes"][0]["old"], 7);
    assert_eq!(v["changes"][0]["action"], "replaces");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    assert_eq!(f.apply(&p, &[]).status.code(), Some(5));
    let v = json(&f.apply(&p, &["--yes"]));
    let backup = std::fs::read_dir(f.0.join("poo/state/profile"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(v["undo"].to_string().contains(backup.to_str().unwrap()));
    std::fs::copy(backup, &config).unwrap();
    assert_eq!(std::fs::read_to_string(config).unwrap(), original);
}

#[test]
fn profile_variables_and_invalid_inputs() {
    let f = Fixture::new("invalid");
    std::fs::create_dir_all(f.0.join("dev")).unwrap();
    let p = f.file("version=1\n[config]\nroots=['${dev}']\n");
    let binding = format!("dev={}", f.0.join("dev").display());
    let v = json(&f.apply(&p, &["--dry-run", "--var", &binding]));
    assert!(v["changes"].to_string().contains("dev"));
    assert_eq!(f.apply(&p, &["--dry-run"]).status.code(), Some(2));
    for text in [
        "version=2",
        "version=1\n[config.setup]\nnotes='private'",
        "version=1\n[config.backup]\nmax_file_bytes='hunter2'",
    ] {
        let p = f.file(text);
        let o = f.apply(&p, &["--yes"]);
        assert_eq!(o.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&o.stderr).contains("hunter2"));
    }
}

#[test]
fn profile_leaves_existing_components_untouched() {
    let f = Fixture::new("existing");
    let codex = f.0.join(".codex");
    std::fs::create_dir_all(codex.join("skills/poo")).unwrap();
    let skill = codex.join("skills/poo/SKILL.md");
    let mcp = codex.join("config.toml");
    let hook = codex.join("hooks.json");
    std::fs::write(&skill, "local skill").unwrap();
    std::fs::write(&mcp, "[mcp_servers.poo]\ncommand='custom'\n[features]\nhooks=true\n").unwrap();
    std::fs::write(
        &hook,
        r#"{"hooks":{"Stop":[{"hooks":[{"command":"poo hook agent-done"}]}]}}"#,
    )
    .unwrap();
    let before: Vec<_> = [&skill, &mcp, &hook]
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();
    let p = f.file(
        "version=1\nintegrations=['codex']\nagent_hooks=['codex']\n[config.scan]\nwarm_days=12\n",
    );
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(v["plan"]["left_alone"].to_string().contains("differs"));
    for (p, b) in [&skill, &mcp, &hook].iter().zip(before) {
        assert_eq!(std::fs::read(p).unwrap(), b);
    }
}

#[test]
fn profile_preview_shows_fixture_components_and_agent_gate() {
    let f = Fixture::new("preview");
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    let p = f.file("version=1\nintegrations=['codex']\nagent_hooks=['codex']\n[config.safety]\nauto_max_tier='warm'\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    let changes = v["changes"].to_string();
    assert!(
        changes.contains("skill.codex")
            && changes.contains("mcp.codex")
            && changes.contains("hook.codex")
    );
    assert!(!f.0.join(".codex/config.toml").exists());
    let mut c = Command::new(env!("CARGO_BIN_EXE_poo"));
    c.args(["profile", "apply", p.to_str().unwrap(), "--json"])
        .env("HOME", &f.0)
        .env("POO_HOME", f.0.join("poo"))
        .env("XDG_CONFIG_HOME", f.0.join("xdg-config"))
        .env("XDG_STATE_HOME", f.0.join("xdg-state"))
        .env("PATH", f.0.join("empty-path"))
        .env("POO_ISOLATED", "1")
        .env("POO_NO_LAUNCHD", "1")
        .env("POO_NO_UPDATE_CHECK", "1")
        .env("POO_AGENT", "fixture");
    for key in [
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "PI_CODING_AGENT_DIR",
        "POO_CONFIG_DIR",
        "POO_STATE_DIR",
        "POO_READ_ONLY",
    ] {
        c.env_remove(key);
    }
    assert_eq!(c.output().unwrap().status.code(), Some(5));
}

#[test]
fn profile_schedule_merge_preserves_other_ids() {
    let f = Fixture::new("merge");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "[[schedule]]\nid='one'\nplan='stale'\nevery='1d'\n[[schedule]]\nid='two'\nplan='quick'\nevery='1d'\n").unwrap();
    let p = f.file("version=1\n[[config.schedule]]\nid='one'\nplan='stale'\nevery='7d'\n");
    json(&f.apply(&p, &["--yes"]));
    let config: toml::Value = std::fs::read_to_string(f.0.join("poo/config/config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let schedules = config["schedule"].as_array().unwrap();
    assert_eq!(schedules.len(), 2);
    assert!(schedules
        .iter()
        .any(|s| s["id"].as_str() == Some("one") && s["every"].as_str() == Some("7d")));
    assert!(schedules.iter().any(|s| s["id"].as_str() == Some("two")));
    assert!(json(&f.apply(&p, &["--yes"]))["changes"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn profile_preserves_local_paths_and_expands_project_keys() {
    let f = Fixture::new("local-paths");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::create_dir_all(f.0.join("existing")).unwrap();
    std::fs::create_dir_all(f.0.join("new")).unwrap();
    let old = f.0.join("existing");
    std::fs::write(f.0.join("poo/config/config.toml"), format!("roots=['{}']\n[safety]\nkeep=['~/local']\ncheck_first=['~/review']\n", old.display())).unwrap();
    let p = f.file("version=1\n[config]\nroots=['${dev}', '/missing-profile-root']\n[config.safety]\nkeep=['~/shared']\ncheck_first=['~/shared-review']\n[config.projects.'${dev}/foo.bar']\npolicy='protected'\n");
    let binding = format!("dev={}", f.0.join("new").display());
    json(&f.apply(&p, &["--yes", "--var", &binding]));
    let cfg: toml::Value = std::fs::read_to_string(f.0.join("poo/config/config.toml")).unwrap().parse().unwrap();
    assert_eq!(cfg["roots"].as_array().unwrap().len(), 2);
    assert_eq!(cfg["safety"]["keep"].as_array().unwrap().len(), 2);
    assert_eq!(cfg["safety"]["check_first"].as_array().unwrap().len(), 2);
    assert!(cfg["projects"].get(format!("{}/foo.bar", f.0.join("new").display())).is_some());
}

#[test]
fn profile_agent_noop_and_missing_claude_cli() {
    let f = Fixture::new("claude-missing");
    std::fs::create_dir_all(f.0.join(".claude")).unwrap();
    let p = f.file("version=1\nintegrations=['claude']\n");
    let first = json(&f.apply(&p, &["--yes"]));
    assert!(first["plan"]["missing"].to_string().contains("claude CLI"));
    assert!(!first["completed"].to_string().contains("mcp claude"));
    let o = f.run_with(&["profile", "apply", p.to_str().unwrap(), "--json"], &[("POO_AGENT", "fixture")]);
    let second = json(&o);
    assert!(second["changes"].as_array().unwrap().is_empty());
}

#[test]
fn profile_read_only_and_conflicting_codex_hook() {
    let f = Fixture::new("readonly");
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    std::fs::write(f.0.join(".codex/config.toml"), "[features]\nhooks = false\n").unwrap();
    let p = f.file("version=1\nagent_hooks=['codex']\n[config.scan]\nwarm_days=12\n");
    let preview = json(&f.apply(&p, &["--dry-run"]));
    assert!(preview["left_alone"].to_string().contains("features.hooks"));
    assert!(!preview["changes"].to_string().contains("hook.codex"));
    let o = f.run_with(&["profile", "apply", p.to_str().unwrap(), "--json", "--yes"], &[("POO_READ_ONLY", "1")]);
    assert_eq!(o.status.code(), Some(6));
    let result: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(result["completed"].as_array().unwrap().is_empty());
    assert!(!f.0.join("poo/config/config.toml").exists());
    assert!(!f.0.join(".codex/hooks.json").exists());
}

#[test]
fn profile_reports_partial_hook_write_and_undo() {
    let f = Fixture::new("partial-hook");
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    let config = f.0.join(".codex/config.toml");
    use std::os::unix::fs::{symlink, PermissionsExt};
    let locked = f.0.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("config.toml"), "# local config\n").unwrap();
    symlink(locked.join("config.toml"), &config).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let p = f.file("version=1\nagent_hooks=['codex']\n");
    let o = f.apply(&p, &["--yes"]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(o.status.code(), Some(6));
    let result: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(result["errors"].to_string().contains("hook codex"));
    assert!(result["undo"].to_string().contains("poo hooks uninstall codex"));
    assert!(f.0.join(".codex/hooks.json").exists());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "# local config\n");
    let retry = json(&f.apply(&p, &["--yes"]));
    assert!(retry["completed"].to_string().contains("hook codex"));
    assert!(std::fs::read_to_string(config).unwrap().contains("hooks = true"));
    assert!(json(&f.apply(&p, &["--yes"]))["changes"].as_array().unwrap().is_empty());
}

#[test]
fn profile_rejects_invalid_filters_and_newer_versions() {
    let f = Fixture::new("validation");
    for (input, expected) in [
        ("version=2\nunknown='${missing}'", "newer poo"),
        ("version=1\n[config.rule_overrides.misspelled]\nenabled=false", "misspelled"),
        ("version=1\n[config.bucket_overrides.misspelled]\nhidden=true", "misspelled"),
        ("version=1\n[[config.schedule]]\nid='weekly'\nplan='stale'\nevery='7d'\nexclude_buckets=['misspelled']", "misspelled"),
        ("version=1\n[config.scan]\nwarm_days='bad'", "invalid config"),
        ("version=1\n[config.backup]\nsecret_reference='fixture'", "secret_reference"),
    ] {
        let p = f.file(input);
        let o = f.apply(&p, &["--yes"]);
        assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains(expected), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(!f.0.join("poo/config/config.toml").exists());
    }
}

#[test]
fn profile_preflights_codex_and_json_without_writes() {
    let f = Fixture::new("preflight");
    let codex = f.0.join(".codex");
    std::fs::create_dir_all(&codex).unwrap();
    let hook = codex.join("hooks.json");
    std::fs::write(&hook, r#"{"hooks":{"Stop":[{"hooks":[{"command":"poo hook agent-done"}]}]}}"#).unwrap();
    for input in ["[mcp_servers.\"poo\"]\ncommand='custom'\n[features]\nhooks=false\n", "mcp_servers=4\nfeatures = { other = true }\n", "mcp_servers = {}\nfeatures = { other = true }\n", "not valid toml"] {
        std::fs::write(codex.join("config.toml"), input).unwrap();
        let p = f.file("version=1\nintegrations=['codex']\nagent_hooks=['codex']\n");
        let v = json(&f.apply(&p, &["--dry-run"]));
        assert!(v["left_alone"].to_string().contains("codex"));
        assert!(!v["changes"].to_string().contains("mcp.codex"));
        assert!(!v["changes"].to_string().contains("hook.codex"));
        json(&f.apply(&p, &["--yes"]));
        assert_eq!(std::fs::read_to_string(codex.join("config.toml")).unwrap(), input);
    }
    let desktop = f.0.join("Library/Application Support/Claude");
    std::fs::create_dir_all(&desktop).unwrap();
    for input in ["{bad", r#"{"poo": true, "mcpServers": []}"#, r#"{"mcpServers": []}"#, "[]"] {
        let target = desktop.join("claude_desktop_config.json");
        std::fs::write(&target, input).unwrap();
        let p = f.file("version=1\nintegrations=['claude-desktop']\n[config.scan]\nwarm_days=12\n");
        let v = json(&f.apply(&p, &["--yes"]));
        assert!(v.get("plan").unwrap_or(&v)["left_alone"].to_string().contains("MCP"));
        assert_eq!(std::fs::read_to_string(target).unwrap(), input);
    }
}

#[test]
fn profile_reports_detected_roots_and_preserves_schedule_order() {
    let f = Fixture::new("detected-roots");
    std::fs::create_dir_all(f.0.join("dev")).unwrap();
    std::fs::create_dir_all(f.0.join("other")).unwrap();
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "[[schedule]]\nid='one'\nplan='stale'\nevery='1d'\n[[schedule]]\nid='two'\nplan='quick'\nevery='1d'\n").unwrap();
    let p = f.file("version=1\n[config]\nroots=['~/other']\n[[config.schedule]]\nid='one'\nplan='stale'\nevery='1d'\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert!(v["left_alone"].to_string().contains("/dev"));
    assert!(!v["changes"].to_string().contains("schedule"));
    assert!(v.get("note").is_none());
}

#[test]
fn profile_installs_fixture_components_once() {
    let f = Fixture::new("install-components");
    std::fs::create_dir_all(f.0.join(".agents")).unwrap();
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    std::fs::create_dir_all(f.0.join("Library/Application Support/Claude")).unwrap();
    let p = f.file("version=1\nintegrations=['agents','claude-desktop']\nagent_hooks=['codex']\n");
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(v["completed"].to_string().contains("skill agents"));
    assert!(v["completed"].to_string().contains("mcp claude-desktop"));
    assert!(v["completed"].to_string().contains("hook codex"));
    assert!(json(&f.apply(&p, &["--yes"]))["changes"].as_array().unwrap().is_empty());
}

#[test]
fn profile_review_regressions() {
    let f = Fixture::new("review");
    for text in [
        "version=1\n[config.safety]\nauto_max_tier='hunter2'",
        "version=1\n[[config.schedule]]\nid='weekly'\nplan='stale'\nevery= '7d'\nenabled='hunter2'",
    ] {
        let p = f.file(text);
        let o = f.apply(&p, &["--yes"]);
        assert_eq!(o.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&o.stderr).contains("hunter2"));
    }
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    let p = f.file("version=1\nintegrations=['codex']\nagent_hooks=['codex']\n");
    json(&f.apply(&p, &["--yes"]));
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(v["changes"].as_array().unwrap().is_empty());
    assert!(v["left_alone"].as_array().unwrap().is_empty());
}

#[test]
fn profile_mcp_checks_actual_server_key() {
    let f = Fixture::new("mcp-keys");
    for (id, path, contents) in [
        ("claude-desktop", "Library/Application Support/Claude/claude_desktop_config.json", r#"{"other":{"poo":true}}"#),
        ("opencode", "xdg-config/opencode/opencode.json", r#"{"other":{"poo":true}}"#),
        ("codex", ".codex/config.toml", "[other]\npoo=true\n"),
    ] {
        let path = f.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        let p = f.file(&format!("version=1\nintegrations=['{}']\n", id));
        let v = json(&f.apply(&p, &["--dry-run"]));
        assert!(v["changes"].to_string().contains(&format!("mcp.{}", id)), "{}", v);
    }
}

#[test]
fn profile_deduplicates_equivalent_roots_and_reports_json_hint() {
    let f = Fixture::new("root-forms");
    std::fs::create_dir_all(f.0.join("dev")).unwrap();
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "roots=['~/dev']\n").unwrap();
    let p = f.file(&format!("version=1\n[config]\nroots=['{}/dev/']\n[config.scan]\nwarm_days=12\n", f.0.display()));
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(v["note"].as_str().unwrap().contains("poo scan"));
    let config: toml::Value = std::fs::read_to_string(f.0.join("poo/config/config.toml")).unwrap().parse().unwrap();
    assert_eq!(config["roots"].as_array().unwrap().len(), 1);
}

#[test]
fn profile_mcp_ignores_unrelated_hook_setting() {
    let f = Fixture::new("mcp-features");
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    std::fs::write(f.0.join(".codex/config.toml"), "[features]\nhooks='local'\n").unwrap();
    let p = f.file("version=1\nintegrations=['codex']\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert!(v["changes"].to_string().contains("mcp.codex"));
}

#[test]
fn profile_review_existing_default_is_replaced() {
    let f = Fixture::new("review-default");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "[scan]\nwarm_days=7\n").unwrap();
    let p = f.file("version=1\n[config.scan]\nwarm_days=12\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert_eq!(v["changes"][0]["action"], "replaces");
    assert_eq!(v["changes"][0]["old"], 7);
}

#[test]
fn profile_review_append_is_an_addition() {
    let f = Fixture::new("review-append");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "[safety]\nkeep=['~/old']\n").unwrap();
    let p = f.file("version=1\n[config.safety]\nkeep=['~/new']\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert!(v["changes"].as_array().unwrap().iter().any(|c| c["key"] == "safety.keep" && c["action"] == "adds" && c["new"] == "~/new"), "{v}");
}

#[test]
fn profile_review_schedule_fields_are_visible() {
    let f = Fixture::new("review-schedule-fields");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    std::fs::write(f.0.join("poo/config/config.toml"), "[[schedule]]\nid='weekly'\nplan='stale'\nevery='1d'\nat='03:30'\ntags=['old']\nenabled=false\nnotify=false\n").unwrap();
    let p = f.file("version=1\n[[config.schedule]]\nid='weekly'\nplan='stale'\nevery='7d'\ntags=['new']\n");
    let v = json(&f.apply(&p, &["--dry-run"]));
    assert!(v["changes"].as_array().unwrap().iter().any(|c| c["key"] == "schedule.weekly.tags" && c["action"] == "removes" && c["old"] == "old"), "{v}");
    assert!(v["changes"].as_array().unwrap().iter().any(|c| c["key"] == "schedule.weekly.at" && c["action"] == "removes" && c["old"] == "03:30"), "{v}");
    for field in ["every", "enabled", "notify"] {
        assert!(v["changes"].as_array().unwrap().iter().any(|c| c["key"] == format!("schedule.weekly.{field}") && c["action"] == "replaces" && !c["old"].is_null()), "{v}");
    }
}

#[test]
fn profile_review_undo_keeps_existing_hook() {
    let f = Fixture::new("review-hook-undo");
    std::fs::create_dir_all(f.0.join(".codex")).unwrap();
    let hook = f.0.join(".codex/hooks.json");
    let original = r#"{"hooks":{"Stop":[{"hooks":[{"command":"poo hook agent-done"}]}]}}"#;
    std::fs::write(&hook, original).unwrap();
    let p = f.file("version=1\nagent_hooks=['codex']\n");
    let preview = json(&f.apply(&p, &["--dry-run"]));
    assert!(!preview["undo"].to_string().contains("hooks uninstall"));
    let v = json(&f.apply(&p, &["--yes"]));
    assert!(!v["undo"].to_string().contains("hooks uninstall"));
    assert_eq!(std::fs::read_to_string(hook).unwrap(), original);
}

#[test]
fn profile_rechecks_config_after_confirmation() {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    use std::process::Stdio;
    let f = Fixture::new("prompt-edit");
    std::fs::create_dir_all(f.0.join("poo/config")).unwrap();
    let config = f.0.join("poo/config/config.toml");
    std::fs::write(&config, "[scan]\nwarm_days=8\n").unwrap();
    let p = f.file("version=1\n[config.scan]\nwarm_days=12\n");
    let (mut master, mut slave) = (-1, -1);
    assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let mut command = Command::new(env!("CARGO_BIN_EXE_poo"));
    command.args(["profile", "apply", p.to_str().unwrap()])
        .env("HOME", &f.0).env("POO_HOME", f.0.join("poo"))
        .env("XDG_CONFIG_HOME", f.0.join("xdg-config")).env("XDG_STATE_HOME", f.0.join("xdg-state"))
        .env("PATH", f.0.join("empty-path")).env("POO_ISOLATED", "1")
        .env("POO_NO_LAUNCHD", "1").env("POO_NO_UPDATE_CHECK", "1").env("POO_AGENT", "0")
        .stdin(Stdio::from(slave)).stdout(Stdio::piped()).stderr(Stdio::piped());
    for key in ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "PI_CODING_AGENT_DIR", "POO_CONFIG_DIR", "POO_STATE_DIR", "POO_READ_ONLY"] {
        command.env_remove(key);
    }
    let mut child = command.spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut prompt = Vec::new();
    while !prompt.ends_with(b"[y/N] ") {
        let mut byte = [0];
        assert_eq!(stderr.read(&mut byte).unwrap(), 1);
        prompt.push(byte[0]);
    }
    let edited = "# edited during confirmation\n[scan]\nwarm_days=9\n";
    std::fs::write(&config, edited).unwrap();
    master.write_all(b"y\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read_to_string(config).unwrap(), edited);
    assert!(!f.0.join("poo/state/profile").exists());
}
