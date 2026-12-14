//! `poo mcp` over a real stdio session: the handshake, the tool list agents see, and
//! calls that need no scan. Runs against an empty home.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

struct Session {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
    next: u64,
    cleanup: Option<std::path::PathBuf>,
}

impl Session {
    fn start() -> Session {
        let home = std::env::temp_dir().join(format!("poo-mcp-test-{}", std::process::id()));
        let mut session = Self::start_at(&home);
        session.cleanup = Some(home);
        session
    }

    fn start_at(home: &std::path::Path) -> Session {
        std::fs::create_dir_all(home).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_poo"))
            .arg("mcp")
            .env("HOME", &home)
            .env("POO_HOME", home.join(".poo"))
            .env("POO_NO_UPDATE_CHECK", "1")
            .env("POO_ISOLATED", "1")
            .env_remove("POO_CONFIG_DIR")
            .env_remove("POO_STATE_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("PI_CODING_AGENT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Session { child, out, next: 0, cleanup: None }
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
        if let Some(home) = &self.cleanup { let _ = std::fs::remove_dir_all(home); }
    }
}

#[test]
fn handshake_tools_and_cheap_calls() {
    let mut s = Session::start();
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
        if name == "plan" {
            assert_eq!(ann["readOnlyHint"], false);
            assert_eq!(ann["destructiveHint"], false);
        }
        assert!(name == "plan" || ann["readOnlyHint"].as_bool().unwrap_or(false) || ann["destructiveHint"].as_bool().unwrap_or(false), "{} says neither read-only nor destructive", name);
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

    assert_eq!(s.send("ping", json!({}))["result"], json!({}));
}

#[test]
fn preview_rejects_mixed_selectors_before_scan() {
    let home = std::env::temp_dir().join(format!("poo-mcp-preview-invalid-{}", std::process::id()));
    let mut s = Session::start_at(&home);
    for (key, value) in [("ids", json!(null)), ("plan", json!(42)), ("bucket", json!(null)), ("min_size", json!("1G"))] {
        let mut args = json!({"preview": "not-an-id"});
        args[key] = value;
        let response = s.call("clean", args);
        assert_eq!(response["isError"], true, "{response}");
        assert!(response["structuredContent"]["error"]["message"].as_str().unwrap().contains("not several"), "{response}");
    }
    let old_plan = s.call("clean", json!({"ids": null, "plan": "stale"}));
    assert_eq!(old_plan["isError"], false, "{old_plan}");
    let old_ids = s.call("clean", json!({"ids": ["missing"], "bucket": "build"}));
    assert_eq!(old_ids["structuredContent"]["error"]["kind"], "not_found", "{old_ids}");
    drop(s);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn preview_mcp_round_trip() {
    let home = std::env::temp_dir().join(format!("poo-mcp-preview-{}", std::process::id()));
    let root = home.join("sandbox");
    let app = root.join("app");
    std::fs::create_dir_all(app.join("target/debug")).unwrap();
    std::fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(app.join("target/debug/big"), vec![1u8; 3_000_000]).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 60);
    for path in [app.join("target/debug/big"), app.join("target/debug"), app.join("target")] {
        std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_modified(old).set_accessed(old)).unwrap();
    }
    let scan = Command::new(env!("CARGO_BIN_EXE_poo")).args(["scan", "--root", root.to_str().unwrap(), "--json"])
        .env("HOME", &home).env("POO_HOME", home.join(".poo")).env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1")
        .env_remove("POO_CONFIG_DIR").env_remove("POO_STATE_DIR").env_remove("CODEX_HOME").env_remove("CLAUDE_CONFIG_DIR").env_remove("PI_CODING_AGENT_DIR")
        .output().unwrap();
    assert!(scan.status.success(), "{}", String::from_utf8_lossy(&scan.stderr));
    let mut session = Session::start_at(&home);
    let plan = session.call("plan", json!({"plan": "deep", "mode": "dangerous"}));
    assert_eq!(plan["isError"], false, "{plan}");
    let plan = &plan["structuredContent"];
    assert!(!plan["items"].as_array().unwrap().is_empty(), "{plan}");
    let result = session.call("clean", json!({"preview": plan["preview"], "mode": "dangerous", "dry_run": true}));
    assert_eq!(result["isError"], false, "{result}");
    let rows = result["structuredContent"]["results"].as_array().unwrap();
    let ids: Vec<_> = rows.iter().map(|row| &row["id"]).collect();
    let planned: Vec<_> = plan["items"].as_array().unwrap().iter().map(|row| &row["id"]).collect();
    assert_eq!(ids, planned);
    drop(session);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn preview_save_failure_is_visible_in_mcp() {
    use std::os::unix::fs::symlink;
    let home = std::env::temp_dir().join(format!("poo-mcp-preview-failure-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".poo/state")).unwrap();
    std::fs::create_dir_all(home.join("other")).unwrap();
    symlink(home.join("other"), home.join(".poo/state/previews")).unwrap();
    let root = home.join("sandbox");
    std::fs::create_dir_all(&root).unwrap();
    let scan = Command::new(env!("CARGO_BIN_EXE_poo")).args(["scan", "--root", root.to_str().unwrap(), "--json"])
        .env("HOME", &home).env("POO_HOME", home.join(".poo")).env("POO_ISOLATED", "1").env("POO_NO_UPDATE_CHECK", "1")
        .env_remove("POO_CONFIG_DIR").env_remove("POO_STATE_DIR").env_remove("CODEX_HOME").env_remove("CLAUDE_CONFIG_DIR").env_remove("PI_CODING_AGENT_DIR")
        .output().unwrap();
    assert!(scan.status.success());
    let mut s = Session::start_at(&home);
    let result = s.call("plan", json!({"plan": "stale"}));
    assert_eq!(result["isError"], false, "{result}");
    assert!(result["structuredContent"]["preview"].is_null());
    assert!(result["structuredContent"]["preview_warning"].as_str().unwrap().contains("Could not save"));
    drop(s);
    std::fs::remove_dir_all(home).unwrap();
}
