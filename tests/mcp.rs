//! `poo mcp` over a real stdio session: the handshake, the tool list agents see, and
//! tools and previews. Each session runs against a disposable home.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn sandbox(case: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let home = std::env::temp_dir().join(format!("poo-mcp-{case}-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    home.canonicalize().unwrap()
}

fn poo(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
    cmd.env("HOME", home)
        .env("POO_HOME", home.join(".poo"))
        .env("POO_ISOLATED", "1")
        .env("POO_CLEAN_ONLY_UNDER", home)
        .env("POO_NO_TELEMETRY", "1")
        .env("POO_NO_UPDATE_CHECK", "1");
    cmd
}

struct Session {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Session {
    fn start(home: &std::path::Path) -> Session {
        let mut child = poo(home)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Session { child, out, next: 0 }
    }

    fn send(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let msg = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        writeln!(self.child.stdin.as_mut().unwrap(), "{}", msg).unwrap();
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], json!(self.next), "response id");
        v
    }

    fn notify(&mut self, method: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{}", json!({"jsonrpc": "2.0", "method": method})).unwrap();
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.send("tools/call", json!({"name": name, "arguments": args}))["result"].clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn handshake_tools_and_cheap_calls() {
    let home = sandbox("test");
    let mut s = Session::start(&home);
    let init = s.send("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "poo");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("overview"));
    s.notify("notifications/initialized");

    let tools = s.send("tools/list", json!({}))["result"]["tools"].as_array().unwrap().clone();
    assert!(tools.len() >= 10);
    let listed = serde_json::to_string(&tools).unwrap();
    assert!(listed.len() < 16_000, "tools/list grew to {} bytes; every byte is in each agent's context", listed.len());
    for t in &tools {
        let name = t["name"].as_str().unwrap();
        let desc = t["description"].as_str().unwrap_or("");
        assert!(desc.len() >= 30 && desc.len() <= 600, "{}: description of {} chars", name, desc.len());
        assert_eq!(t["inputSchema"]["type"], "object", "{}", name);
        let ann = &t["annotations"];
        assert!(ann["readOnlyHint"].as_bool().unwrap_or(false) || ann["destructiveHint"].as_bool().unwrap_or(false), "{} says neither read-only nor destructive", name);
    }

    let h = s.call("history", json!({}));
    assert_eq!(h["isError"], false);
    assert_eq!(h["structuredContent"]["history"], json!([]));

    let c = s.call("catalog", json!({}));
    assert_eq!(c["isError"], false);
    let text = c["content"][0]["text"].as_str().unwrap();
    assert!(text.len() < 24_000, "catalog summary is {} bytes", text.len());

    let bad = s.call("no_such_tool", json!({}));
    assert_eq!(bad["isError"], true);
    let msg = bad["structuredContent"]["error"]["message"].as_str().unwrap();
    assert!(msg.contains("list_items"), "unknown tool error should list the tools: {}", msg);

    // recover: an unknown id and a relative `to` are errors, never a write.
    let r = s.call("backups", json!({"action": "recover", "id": "nope", "dry_run": false, "approved_by_user": true}));
    assert_eq!(r["isError"], true, "{r}");
    let r = s.call("backups", json!({"action": "recover", "id": "nope", "to": "rel/dir"}));
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["structuredContent"]["error"]["message"].as_str().unwrap().contains("absolute"), "{r}");

    assert_eq!(s.send("ping", json!({}))["result"], json!({}));
    drop(s);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn enabling_a_schedule_previews_the_proposed_state_without_saving_it() {
    let home = sandbox("enable");
    let config = home.join(".poo/config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let before = "[[schedule]]\nid='daily'\nplan='quick'\nevery='1d'\nenabled=false\nwhen_free_below='0%'\n";
    std::fs::write(&config, before).unwrap();
    let mut s = Session::start(&home);
    let response = s.call("schedules", json!({"action": "enable", "id": "daily"}));
    let preview = &response["structuredContent"];
    assert_eq!(preview["status"], "needs_approval", "{response}");
    assert_eq!(preview["schedule"]["enabled"], true);
    assert_eq!(preview["would_clean_now"]["count"], 0);
    assert!(preview["would_clean_now"]["reason"].is_string());
    assert_eq!(std::fs::read_to_string(config).unwrap(), before);
    drop(s);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn an_agent_tunes_one_setting_of_a_schedule_with_the_users_yes() {
    let home = sandbox("set-schedule");
    let config = home.join(".poo/config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // Not due and turned off, so saving it installs no scheduler.
    let before = "[[schedule]]\nid='low'\nplan='emergency'\nevery='15m'\nwhen_free_below='1%'\ntarget_free='2%'\nexclude_buckets=['ai']\nenabled=false\n";
    std::fs::write(&config, before).unwrap();
    let mut s = Session::start(&home);
    let listed = s.call("schedules", json!({"action": "list"}))["structuredContent"]["schedules"][0].clone();
    assert!(listed["does"].as_str().unwrap().contains("also cleans things in use"), "{listed}");
    assert_eq!(listed["effective"]["clean_in_use_when_free_below"], "1%", "the trigger is lower than 5G");
    assert!(s.call("schedules", json!({"action": "presets"}))["structuredContent"]["settings"]["clean_in_use_when_free_below"].is_string());

    let mut change = json!({"action": "set", "id": "low", "clean_in_use_when_free_below": "never", "notify": false});
    let asked = s.call("schedules", change.clone())["structuredContent"].clone();
    assert_eq!(asked["status"], "needs_approval", "{asked}");
    assert!(asked["does"].as_str().unwrap().contains("Never cleans things in use"), "{asked}");
    let tried = s.call("schedules", json!({"action": "preview", "id": "low", "if_free": "0%", "clean_in_use_when_free_below": "never"}))["structuredContent"].clone();
    assert_eq!((tried["free"].as_u64(), tried["in_use_count"].as_u64()), (Some(0), Some(0)), "{tried}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before, "asking and previewing save nothing");

    change["approved_by_user"] = json!(true);
    let saved = s.call("schedules", change)["structuredContent"]["schedules"][0].clone();
    assert_eq!((&saved["clean_in_use_when_free_below"], &saved["notify"], &saved["target_free"], &saved["exclude_buckets"], &saved["enabled"]), (&json!("never"), &json!(false), &json!("2%"), &json!(["ai"]), &json!(false)), "{saved}");
    for bad in [json!({"action": "set", "id": "low"}), json!({"action": "set", "id": "nope", "every": "1h"}), json!({"action": "set", "id": "low", "target_free": "0.5%", "approved_by_user": true})] {
        assert_eq!(s.call("schedules", bad.clone())["isError"], true, "{bad}");
    }
    drop(s);
    std::fs::remove_dir_all(&home).unwrap();
}

#[cfg(unix)]
#[test]
fn orphan_advice_and_approval_cover_the_whole_folder() {
    let home = sandbox("orphan");
    let root = home.join("dev");
    let orphan = root.join("orphan");
    let target = orphan.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan\n").unwrap();
    std::fs::write(orphan.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(target.join("debug/app"), vec![1u8; 2_000_000]).unwrap();
    let cli = |args: &[&str]| -> Value {
        let out = poo(&home).args(args).arg("--json").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    cli(&["scan", "--root", root.to_str().unwrap()]);
    let list = cli(&["ls"]);
    let item = |path: &std::path::Path| list["items"].as_array().unwrap().iter().find(|i| i["path"].as_str() == path.to_str()).unwrap();
    let folder = item(&orphan);
    let id = folder["id"].as_str().unwrap();
    let output = item(&target);
    assert!(folder["total_bytes"].as_u64().unwrap() > folder["bytes"].as_u64().unwrap());
    let mut s = Session::start(&home);
    let inspect = s.call("inspect", json!({"id": id}));
    let show = cli(&["show", id]);
    assert_eq!(inspect["structuredContent"], show);
    assert!(show["rule"]["rebuild"].is_null());
    for detail in [show, cli(&["prompt", id])] {
        let text = detail.to_string();
        assert!(text.contains("only copy"), "{text}");
        assert!(!text.contains("git worktree remove") && !text.contains("git worktree add") && !text.contains("backs up what removal would lose"), "{text}");
    }

    // Older reports copied the worktree rule onto the orphan.
    let mut stale: poo::model::Item = serde_json::from_value(folder.clone()).unwrap();
    stale.rebuild = Some("git worktree add".into());
    stale.safeguards = vec!["Its branch stays".into()];
    let reviewed = poo::ops::inspect(&stale, None);
    assert!(reviewed["item"]["rebuild"].is_null());
    assert!(reviewed["item"]["safeguards"][0].as_str().unwrap().contains("Scan again"));

    // The parent contains the build whether or not the child id was selected.
    for ids in [json!([id]), json!([id, output["id"]])] {
        let response = s.call("clean", json!({"ids": ids, "dry_run": true, "mode": "in-use"}));
        let preview = &response["structuredContent"];
        assert_eq!(preview["needs_approval"]["bytes"], folder["total_bytes"], "{response}");
        assert_eq!(preview["freed_bytes"], folder["total_bytes"], "{response}");
    }
    assert!(target.join("debug/app").is_file());
    drop(s);
    std::fs::remove_dir_all(&home).unwrap();
}
