//! Incremental scans (file-change journal + index) must agree with full walks.
//! Runs the real binary against a throwaway HOME, so nothing real is scanned or touched.
#![cfg(target_os = "macos")]

use poo::model::RuleKind;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("poo-incremental-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "poo/config", "root"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        // Providers shell out to simctl, Docker and Homebrew on the real machine: keep them off.
        let cat = poo::catalog::load(&poo::config::Config::default());
        let off: Vec<String> = cat
            .rules
            .iter()
            .filter(|r| r.kind == RuleKind::Provider && !r.id.starts_with("git."))
            .map(|r| format!("{:?}", r.id))
            .collect();
        std::fs::write(
            dir.join("poo/config/config.toml"),
            format!(
                "roots = [{:?}]\ndisabled_rules = [{}]\n[scan]\nmin_item_bytes = 1000000\n",
                dir.join("root").to_string_lossy(),
                off.join(", ")
            ),
        )
        .unwrap();
        Env { dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("root")
    }

    fn poo(&self, args: &[&str]) -> (serde_json::Value, String) {
        self.poo_with(args, &[])
    }

    fn poo_with(&self, args: &[&str], envs: &[(&str, String)]) -> (serde_json::Value, String) {
        let mut cmd = self.command(args);
        let out = cmd.envs(envs.iter().map(|(k, v)| (k, v))).output().unwrap();
        Env::parse(args, out)
    }

    /// `poo` with these arguments in this environment, not started yet.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_poo"));
        cmd.args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("POO_HOME", self.dir.join("poo"))
            .env("POO_TRACE", "1")
            .env("NO_COLOR", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("POO_CONFIG_DIR")
            .env_remove("POO_STATE_DIR");
        cmd
    }

    fn parse(args: &[&str], out: std::process::Output) -> (serde_json::Value, String) {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "poo {:?} failed: {}", args, stderr);
        (serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null), stderr)
    }

    /// Scans (incrementally unless `full`) and returns item path -> MB under the test root.
    fn items(&self, full: bool) -> (BTreeMap<String, u64>, bool) {
        let (_, stderr) = if full { self.poo(&["scan", "--full", "--json"]) } else { self.poo(&["scan", "--json"]) };
        // Only incremental scans replay the journal; a fallback says why it walked.
        let incremental = stderr.contains("ms  replay") && !stderr.contains("full walk:");
        let (v, _) = self.poo(&["ls", "-n", "0", "--json"]);
        let root = self.root().to_string_lossy().to_string();
        let mut m = BTreeMap::new();
        for i in v["items"].as_array().unwrap() {
            let p = i["path"].as_str().unwrap();
            if let Some(rel) = p.strip_prefix(&root) {
                let kind = i["action"]["kind"].as_str().unwrap_or("");
                m.insert(format!("{} {}", rel, kind), i["bytes"].as_u64().unwrap() / 1_000_000);
            }
        }
        (m, incremental)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write_mb(p: &Path, mb: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let data: Vec<u8> = (0..mb * 1_000_000).map(|i| (i * 7 + 3) as u8).collect();
    std::fs::write(p, data).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {:?}", args);
}

/// Lets the file-change journal record the last change before poo replays it.
fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(1200));
}

#[test]
fn incremental_scans_match_full_scans() {
    let env = Env::new("match");
    let root = env.root();
    let p1 = root.join("app");
    std::fs::create_dir_all(&p1).unwrap();
    std::fs::write(p1.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    std::fs::write(p1.join("main.rs"), "fn main() {}\n").unwrap();
    git(&p1, &["init", "-q"]);
    git(&p1, &["add", "."]);
    git(&p1, &["commit", "-qm", "init"]);
    write_mb(&p1.join("target/debug/a.bin"), 3);
    std::fs::write(p1.join("package.json"), "{}").unwrap();
    write_mb(&p1.join("node_modules/x/b.bin"), 2);

    let (full, _) = env.items(true);
    assert_eq!(full.get("/app/target delete"), Some(&3), "{:?}", full);

    // Nothing changed.
    let (inc, was_inc) = env.items(false);
    assert!(was_inc, "expected an incremental scan");
    assert_eq!(inc, full);

    // Growth deep inside a build folder, a new project, a deleted folder, a new worktree.
    write_mb(&p1.join("target/debug/deps/c.bin"), 4);
    let p2 = root.join("other");
    std::fs::create_dir_all(&p2).unwrap();
    std::fs::write(p2.join("Cargo.toml"), "[package]\n").unwrap();
    git(&p2, &["init", "-q"]);
    write_mb(&p2.join("target/release/x.bin"), 5);
    std::fs::remove_dir_all(p1.join("node_modules")).unwrap();
    git(&p1, &["worktree", "add", "-q", root.join("app-wt").to_str().unwrap(), "-b", "feat"]);
    write_mb(&root.join("app-wt/target/debug/w.bin"), 6);
    settle();
    let (inc, was_inc) = env.items(false);
    assert!(was_inc, "expected an incremental scan");
    assert_eq!(inc.get("/app/target delete"), Some(&7), "{:?}", inc);
    assert_eq!(inc.get("/other/target delete"), Some(&5), "{:?}", inc);
    assert_eq!(inc.get("/app-wt/target delete"), Some(&6), "{:?}", inc);
    assert!(!inc.keys().any(|k| k.contains("node_modules")), "{:?}", inc);

    // Shrink and remove the worktree.
    std::fs::remove_file(p1.join("target/debug/deps/c.bin")).unwrap();
    git(&p1, &["worktree", "remove", "--force", root.join("app-wt").to_str().unwrap()]);
    settle();
    let (inc, _) = env.items(false);
    let (full, _) = env.items(true);
    assert_eq!(inc, full);
    assert_eq!(full.get("/app/target delete"), Some(&3), "{:?}", full);
}

/// An incremental scan lists an orphaned worktree and the build output in it as a full scan
/// does.
#[test]
fn incremental_scans_match_full_scans_for_an_orphaned_worktree() {
    let env = Env::new("orphan");
    let orphan = env.root().join("orphan");
    write_mb(&orphan.join("target/debug/a.bin"), 3);
    std::fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/orphan\n").unwrap();
    std::fs::write(orphan.join("Cargo.toml"), "[package]\n").unwrap();
    settle();
    let (full, _) = env.items(true);
    assert_eq!(full.get("/orphan/target delete"), Some(&3), "{:?}", full);

    let (inc, was_inc) = env.items(false);
    assert!(was_inc, "expected an incremental scan");
    assert_eq!(inc, full);
}

#[test]
fn removing_a_subfolder_is_not_use() {
    let env = Env::new("age");
    let p = env.root().join("lib");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("Cargo.toml"), "[package]\n").unwrap();
    git(&p, &["init", "-q"]);
    let f = p.join("target/debug/old.bin");
    write_mb(&f, 3);
    let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
    std::fs::File::options().write(true).open(&f).unwrap().set_modified(month_ago).unwrap();

    let age = |env: &Env, full: bool| -> i64 {
        let _ = env.items(full);
        let (v, _) = env.poo(&["ls", "-n", "0", "--json"]);
        let item = v["items"].as_array().unwrap().iter().find(|i| i["path"].as_str().unwrap().ends_with("/lib/target")).cloned().expect("target item");
        poo::util::now() - item["last_used"].as_i64().unwrap_or(0)
    };
    assert!(age(&env, true) > 29 * 86400);
    // Something adds and removes a folder inside, without touching any file.
    std::fs::create_dir_all(p.join("target/debug/tmp-x")).unwrap();
    std::fs::remove_dir(p.join("target/debug/tmp-x")).unwrap();
    settle();
    assert!(age(&env, false) > 29 * 86400, "a removed folder must not count as use");
    assert!(age(&env, true) > 29 * 86400, "full scans agree");
}

/// Slow providers (here two exec rules that take a second each) run at the same time, in
/// full walks and in incremental refreshes, and their items land in the report.
#[test]
fn slow_providers_run_at_once() {
    let env = Env::new("slow");
    let log = env.dir.join("slow.log");
    let mut mod_toml = String::new();
    for name in ["a", "b"] {
        let item = env.dir.join(format!("home/slow-{name}"));
        write_mb(&item.join("f.bin"), 2);
        mod_toml.push_str(&format!(
            "[[rule]]\nid = \"slow.{name}\"\nname = \"Slow {name}\"\nbucket = \"caches\"\nkind = \"provider\"\nprovider = \"exec\"\ncost = \"none\"\nparams.command = [\"/bin/sh\", \"-c\", '''echo start {name} >> {log:?}; sleep 1; echo end {name} >> {log:?}; printf '{{\"items\":[{{\"path\":\"{item}\"}}]}}' ''']\n\n",
            log = log.to_string_lossy(),
            item = item.to_string_lossy(),
        ));
    }
    std::fs::create_dir_all(env.dir.join("poo/config/mods")).unwrap();
    std::fs::write(env.dir.join("poo/config/mods/slow.toml"), mod_toml).unwrap();
    // Both started before either ended.
    let overlapped = || {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        std::fs::remove_file(&log).ok();
        lines.len() == 4 && lines[0].starts_with("start") && lines[1].starts_with("start")
    };
    let items = |env: &Env| -> Vec<String> {
        let (v, _) = env.poo(&["ls", "-n", "0", "--json"]);
        v["items"].as_array().unwrap().iter().filter(|i| i["rule"].as_str().unwrap_or("").starts_with("slow.")).map(|i| i["rule"].as_str().unwrap().to_string()).collect()
    };

    let _ = env.items(true);
    assert!(overlapped(), "full walk ran slow providers one after another");
    assert_eq!(items(&env).len(), 2);

    // Due for a refresh: the incremental scan asks them again, at once.
    let index = env.dir.join("poo/state/index.json");
    let mut idx: serde_json::Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    idx["slow_at"] = 0.into();
    std::fs::write(&index, idx.to_string()).unwrap();
    let (_, stderr) = env.poo(&["scan", "--json"]);
    assert!(stderr.contains("slow: slow.a answered") && stderr.contains("slow: slow.b answered"), "{}", stderr);
    assert!(overlapped(), "incremental refresh ran slow providers one after another");
    assert_eq!(items(&env).len(), 2);
}

/// `brew cleanup -n` is the slowest provider. Its answer only changes with what is installed,
/// so a refresh skips it while Cellar and Caskroom look the same.
#[test]
fn homebrew_is_asked_again_only_when_installs_change() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("brew");
    let prefix = env.dir.join("brew");
    let calls = env.dir.join("brew-calls");
    for d in ["bin", "Cellar/wget/1.0", "Caskroom"] {
        std::fs::create_dir_all(prefix.join(d)).unwrap();
    }
    let brew = prefix.join("bin/brew");
    std::fs::write(&brew, format!("#!/bin/sh\necho x >> {:?}\necho 'Would remove: {}/Cellar/wget/0.9 (3 files, 5MB)'\n", calls.to_string_lossy(), prefix.to_string_lossy())).unwrap();
    std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Turn the Homebrew rule back on (the sandbox turns providers off).
    let cfg = env.dir.join("poo/config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap().replace("\"system.homebrew-old\", ", "").replace(", \"system.homebrew-old\"", "");
    std::fs::write(&cfg, text).unwrap();
    let path = vec![("PATH", format!("{}:{}", prefix.join("bin").display(), std::env::var("PATH").unwrap_or_default()))];
    let n = || std::fs::read_to_string(&calls).map_or(0, |s| s.lines().count());
    let refresh = || {
        let index = env.dir.join("poo/state/index.json");
        let mut idx: serde_json::Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        idx["slow_at"] = 0.into();
        std::fs::write(&index, idx.to_string()).unwrap();
        let (_, stderr) = env.poo_with(&["scan", "--json"], &path);
        assert!(stderr.contains("ms  replay"), "{}", stderr);
    };
    let has_item = || {
        let (v, _) = env.poo_with(&["ls", "-n", "0", "--json"], &path);
        v["items"].as_array().unwrap().iter().any(|i| i["rule"] == "system.homebrew-old")
    };

    env.poo_with(&["scan", "--full", "--json"], &path);
    assert_eq!(n(), 1);
    assert!(has_item());
    refresh();
    assert_eq!(n(), 1, "nothing installed changed, yet brew was asked");
    assert!(has_item(), "the last answer stands");
    std::fs::create_dir_all(prefix.join("Cellar/wget/1.1")).unwrap();
    refresh();
    assert_eq!(n(), 2, "a new version is installed: brew must be asked");
}

/// Two scans at once (the app and `poo watch`, a schedule tick) take turns: the second waits
/// for the first and serves its report instead of racing it on index.json.
#[test]
fn concurrent_scans_take_turns() {
    let env = Env::new("turns");
    write_mb(&env.root().join("lib/target/debug/a.bin"), 2);
    std::fs::write(env.root().join("lib/Cargo.toml"), "[package]\n").unwrap();
    // A provider holds the first scan, and with it the lock, until the second waits for it.
    // A sleep in place of these conditions flaked: the first `poo` a test starts can take most
    // of a second to reach `main`, so a scan started after it often got the lock first.
    let started = env.dir.join("tmp/slow-started");
    let go = env.dir.join("tmp/slow-go");
    let script = format!(
        "touch '{}'; i=0; while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; echo '{{\"items\":[]}}'",
        started.display(),
        go.display()
    );
    std::fs::create_dir_all(env.dir.join("poo/config/mods")).unwrap();
    std::fs::write(
        env.dir.join("poo/config/mods/slow.toml"),
        format!(
            "[[rule]]\nid = \"slow.x\"\nname = \"Slow\"\nbucket = \"caches\"\nkind = \"provider\"\nprovider = \"exec\"\ncost = \"none\"\nparams.command = {}\n",
            serde_json::json!(["/bin/sh", "-c", script])
        ),
    )
    .unwrap();
    let dir = env.dir.clone();
    let first = std::thread::spawn(move || {
        let env = Env { dir };
        let out = env.poo(&["scan", "--json"]);
        std::mem::forget(env);
        out
    });
    wait_for("the first scan never ran its provider", || started.exists());
    let args = ["scan", "--json"];
    let second = env.command(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // The second scan opens the lock file only to wait for its turn.
    let lock = env.dir.join("poo/state/scan.lock");
    wait_for("the second scan never waited for the lock", || has_open(second.id(), &lock));
    std::fs::write(&go, "").unwrap();
    let (second, stderr) = Env::parse(&args, second.wait_with_output().unwrap());
    let (first, first_err) = first.join().unwrap();
    assert!(stderr.contains("waited for another scan") && stderr.contains("reused the report"), "{}\n---\n{}", stderr, first_err);
    assert!(!stderr.contains("path candidates"), "the second scan walked anyway: {}", stderr);
    assert_eq!(first["scanned_at"], second["scanned_at"]);
}

/// Polls `cond` until it holds; fails with `what` after 30 seconds.
fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < Duration::from_secs(30), "{}", what);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether process `pid` has `path` open.
fn has_open(pid: u32, path: &Path) -> bool {
    Command::new("/usr/sbin/lsof")
        .args(["-a", "-t", "-p", &pid.to_string(), "--"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

/// Scans run from the app, a terminal and launchd differ in Full Disk Access. That flips the
/// rules gated on it, which must not throw away the index each time.
#[test]
fn full_disk_access_flapping_keeps_the_index() {
    let env = Env::new("fda");
    let p = env.root().join("lib");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("Cargo.toml"), "[package]\n").unwrap();
    write_mb(&p.join("target/debug/a.bin"), 2);
    let (full, _) = env.items(true);
    let index = || -> serde_json::Value { serde_json::from_slice(&std::fs::read(env.dir.join("poo/state/index.json")).unwrap()).unwrap() };
    assert_eq!(index()["full_reason"], "full scan asked for");
    assert!(index()["parts"].as_object().is_some_and(|m| m.contains_key("enabled")));

    // A readable Safari folder is what Full Disk Access looks like to poo.
    let safari = env.dir.join("home/Library/Safari");
    std::fs::create_dir_all(&safari).unwrap();
    settle();
    let (inc, was_inc) = env.items(false);
    assert!(was_inc, "gaining Full Disk Access forced a full walk");
    assert_eq!(inc, full);
    std::fs::remove_dir_all(&safari).unwrap();
    settle();
    let (_, was_inc) = env.items(false);
    assert!(was_inc, "losing Full Disk Access forced a full walk");

    // A real settings change still walks, and says which part changed.
    let cfg = env.dir.join("poo/config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, text.replace("[scan]\n", "[scan]\nexclude = [\"/nowhere\"]\n")).unwrap();
    let (_, stderr) = env.poo(&["scan", "--json"]);
    assert!(stderr.contains("full walk: settings changed: exclude"), "{}", stderr);
    assert_eq!(index()["full_reason"], "settings changed: exclude");
}

/// A folder in a tool's cache that stops being its own item (its hint is removed) counts in
/// the cache folder again after an incremental scan, as after a full one.
#[test]
fn a_child_that_stops_being_an_item_counts_in_its_parent_again() {
    let env = Env::new("unclaim");
    let cfg = env.dir.join("poo/config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{}[hints]\nenabled = true\n", text)).unwrap();
    let cache = env.dir.join("home/.cache/check");
    write_mb(&cache.join("history.bin"), 2);
    write_mb(&cache.join("lab/out/blob"), 3);
    std::fs::write(cache.join("lab/out/.poo.json"), "{\"kind\": \"lab\"}").unwrap();
    let mb = |env: &Env, full: bool| -> (u64, bool) {
        let (_, incremental) = env.items(full);
        let (v, _) = env.poo(&["ls", "-n", "0", "--json"]);
        let item = v["items"].as_array().unwrap().iter().find(|i| i["path"].as_str() == cache.to_str()).cloned().expect("cache item");
        ((item["bytes"].as_u64().unwrap() + 500_000) / 1_000_000, incremental)
    };
    assert_eq!(mb(&env, true).0, 2, "the hinted folder is its own item");
    std::fs::remove_file(cache.join("lab/out/.poo.json")).unwrap();
    settle();
    let (inc, was_incremental) = mb(&env, false);
    assert!(was_incremental, "the second scan replays the journal");
    assert_eq!(inc, 5, "the parent counts the folder again");
    assert_eq!(mb(&env, true).0, 5, "full scans agree");

    // The reverse transition can leave an obsolete, large measurement
    // for lab/ in the index. The old total must not survive the next edit.
    std::fs::write(cache.join("lab/out/blob"), vec![1; 33_000_000]).unwrap();
    assert_eq!(mb(&env, true).0, 35);
    std::fs::write(cache.join("lab/out/.poo.json"), "{\"kind\": \"lab\"}").unwrap();
    settle();
    assert_eq!(mb(&env, false), (2, true));
    std::fs::write(cache.join("build.lock"), "busy").unwrap();
    settle();
    assert_eq!(mb(&env, false), (2, true), "the separate child must not be counted twice");
    assert_eq!(mb(&env, true).0, 2);
}

#[test]
fn swiftpm_nested_output_updates() {
    let env = Env::new("swiftpm-output");
    let items = |full: bool| {
        let args: &[&str] = if full { &["scan", "--full", "--json"] } else { &["scan", "--json"] };
        let (_, stderr) = env.poo_with(args, &[("POO_ISOLATED", "1".into())]);
        let incremental = stderr.contains("ms  replay") && !stderr.contains("full walk:");
        let (v, _) = env.poo_with(&["ls", "-n", "0", "--json"], &[("POO_ISOLATED", "1".into())]);
        let root = env.root().to_string_lossy().to_string();
        let mut m = BTreeMap::new();
        for i in v["items"].as_array().unwrap() {
            if let Some(rel) = i["path"].as_str().unwrap().strip_prefix(&root) {
                let kind = i["action"]["kind"].as_str().unwrap_or("");
                m.insert(format!("{} {}", rel, kind), i["bytes"].as_u64().unwrap() / 1_000_000);
            }
        }
        (m, incremental)
    };
    let package = env.root().join("Kit");
    let build = package.join(".build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(package.join("Package.swift"), "// package").unwrap();
    write_mb(&build.join("out/Products/debug"), 2);
    std::fs::create_dir_all(build.join("arm64-apple-macosx/debug")).unwrap();
    std::fs::write(build.join("arm64-apple-macosx/debug/tiny"), "x").unwrap();
    std::fs::write(build.join("Cargo.toml"), "[package]\nname = 'fixture'\nversion = '0.1.0'\n").unwrap();
    write_mb(&build.join("target/debug/blob"), 2);
    items(true);
    write_mb(&build.join("target/debug/blob"), 3);
    settle();
    let (_, used_index) = items(false);
    assert!(used_index);
    write_mb(&build.join("out/Products/debug"), 3);
    settle();
    let (incremental, used_index) = items(false);
    assert!(used_index);
    assert_eq!(incremental, items(true).0);
    write_mb(&build.join("index-build/arm64-apple-macosx/bin"), 2);
    settle();
    let (incremental, _) = items(false);
    assert_eq!(incremental, items(true).0);
}

#[test]
fn linked_checkout_changes_outside_the_watched_roots_are_not_cached() {
    let env = Env::new("linked-head");
    let repo = env.dir.join("external");
    let wt = env.root().join("topic");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "/target/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["worktree", "add", "-qb", "topic", wt.to_str().unwrap()]);
    let target = wt.join("target");
    write_mb(&target.join("debug/tool"), 2);
    let read = |full: bool| {
        let args = if full { &["scan", "--full", "--json"][..] } else { &["scan", "--json"][..] };
        let (_, log) = env.poo_with(args, &[("POO_NO_GH", "1".into())]);
        let report: poo::model::Report = serde_json::from_slice(&std::fs::read(env.dir.join("poo/state/report.json")).unwrap()).unwrap();
        let at = |path: &Path| report.items.iter().find(|i| Path::new(&i.path) == path).cloned().unwrap();
        (at(&wt), at(&target), log)
    };
    settle();
    let (parent, _, _) = read(true);
    assert_eq!(parent.meta["merged"], true);
    git(&wt, &["checkout", "-qb", "next"]);
    git(&repo, &["worktree", "lock", wt.to_str().unwrap()]);
    settle();
    let (locked, artifact, log) = read(false);
    assert!(log.contains("ms  replay") && !log.contains("full walk:"), "{log}");
    assert_eq!(locked.meta["branch"], "next");
    assert_eq!(artifact.meta["branch"], "next");
    assert!(locked.risks.iter().any(|r| r.tag == "locked"));
    git(&repo, &["worktree", "unlock", wt.to_str().unwrap()]);
    std::fs::write(wt.join("unsent"), "new work").unwrap();
    git(&wt, &["add", "unsent"]);
    git(&wt, &["commit", "-qm", "unmerged"]);
    settle();
    assert_eq!(read(false).0.meta["merged"], false);

    // Nothing changes in the watched checkout. Only main moves.
    git(&repo, &["merge", "--ff-only", "next"]);
    let (merged, _, _) = read(false);
    assert_eq!(merged.meta["merged"], true);
    assert_eq!(merged.meta, read(true).0.meta);

    std::fs::rename(&repo, env.dir.join("offline")).unwrap();
    let (orphan, artifact, _) = read(false);
    assert_eq!(orphan.tier, poo::model::Tier::Review);
    assert_eq!(artifact.tier, poo::model::Tier::Review);
    assert_eq!(artifact.meta["orphan_root"], wt.to_str().unwrap());
    assert_eq!(artifact.meta, read(true).1.meta);
}

#[test]
fn incremental_scan_drops_a_go_build_cache_that_gained_a_fuzz_corpus() {
    let env = Env::new("go-fuzz");
    let cache = env.root().join("project/private");
    for shard in 0..256 {
        std::fs::create_dir_all(cache.join(format!("{shard:02x}"))).unwrap();
    }
    std::fs::write(cache.join("README"), "This directory holds cached build artifacts from the Go build system.\n").unwrap();
    std::fs::write(cache.join("trim.txt"), "1735689600").unwrap();
    write_mb(&cache.join(format!("00/{}-d", "0".repeat(64))), 2);
    settle();
    let (before, _) = env.items(true);
    assert_eq!(before.get("/project/private delete"), Some(&2));
    write_mb(&cache.join("fuzz/seed"), 1);
    settle();
    let (after, _) = env.items(false);
    assert!(!after.contains_key("/project/private delete"));
    assert_eq!(after, env.items(true).0);
}

/// A directory-only edit well below the discovery depth changes neither the
/// cache root's timestamp nor its byte count, file count or newest file.
#[test]
fn container_checks_replay_deep_changes_and_forget_old_scope() {
    let env = Env::new("container");
    let cache = env.dir.join("home/.cache/tool");
    let deep = cache.join("a/b/c/d/cache");
    std::fs::create_dir_all(deep.join("unused")).unwrap();
    write_mb(&cache.join("blob"), 4);
    let output = cache.join("project/target");
    write_mb(&output.join("debug/bin"), 2);
    std::fs::write(cache.join("project/Cargo.toml"), "[package]").unwrap();
    std::fs::create_dir_all(output.join("debug/cache/download")).unwrap();
    let inspect = |full: bool, expect_protected: bool| {
        let mut args = vec!["scan", "--progress", "--json"];
        if full { args.push("--full"); }
        let (report, trace) = env.poo_with(&args, &[("POO_ISOLATED", "1".into())]);
        let item = report["items"].as_array().unwrap().iter().find(|i| i["path"] == cache.to_str().unwrap()).unwrap();
        assert_eq!(item["tier"] == "protected", expect_protected, "{item:?} {trace}");
        assert_eq!(item.get("report_only").and_then(|v| v.as_bool()).unwrap_or(false), expect_protected);
        if !full {
            assert!(trace.contains("ms  replay") && !trace.contains("full walk:"), "{trace}");
        }
        trace
    };
    settle();
    inspect(true, false);
    let trace = inspect(false, false);
    assert!(trace.contains("container checks: reused 1 of 1"), "{trace}");

    std::fs::rename(deep.join("unused"), deep.join("download")).unwrap();
    settle();
    inspect(false, true);
    // Never persist an incomplete or refused inspection as a clear one.
    inspect(false, true);
    std::fs::rename(deep.join("download"), deep.join("unused")).unwrap();
    settle();
    inspect(false, false);

    // A changed ancestor can hide an edit under a temporary name, with
    // no timestamp change on the checked directory itself.
    let parent = cache.parent().unwrap();
    let away = parent.with_file_name(".moved");
    let moved = away.join(deep.strip_prefix(parent).unwrap());
    std::fs::rename(parent, &away).unwrap();
    std::fs::rename(moved.join("unused"), moved.join("download")).unwrap();
    std::fs::rename(&away, parent).unwrap();
    settle();
    inspect(false, true);
    std::fs::rename(deep.join("download"), deep.join("unused")).unwrap();
    settle();
    inspect(false, false);

    // This time only the report threshold changes. The small item goes
    // back into the parent, so its private data must protect the parent.
    let config = env.dir.join("poo/config/config.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, original.replace("1000000", "3000000")).unwrap();
    inspect(false, true);
    inspect(true, true);
}

/// The index lives outside HOME, TMPDIR and the configured roots. Nothing
/// inside the worktree has to change for Git to start tracking an output.
#[test]
fn batched_index_checks_notice_staging_outside_the_watched_roots() {
    let env = Env::new("index");
    let repo = env.root().join("project");
    let git_dir = env.dir.join("external");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "--separate-git-dir", git_dir.to_str().unwrap()]);
    let outputs = ["one", ":literal[1]", "three"].map(|name| {
        let project = repo.join(name);
        write_mb(&project.join("target/debug/bin"), 2);
        std::fs::write(project.join("Cargo.toml"), "[package]").unwrap();
        project.join("target")
    });
    let check = |full: bool, expected: [bool; 3]| {
        let mut args = vec!["scan", "--progress", "--json"];
        if full { args.push("--full"); }
        let (report, trace) = env.poo_with(&args, &[("POO_ISOLATED", "1".into())]);
        if !full {
            assert!(trace.contains("ms  replay") && !trace.contains("full walk:"), "{trace}");
        }
        let items = report["items"].as_array().unwrap();
        for (dir, protected) in outputs.iter().zip(expected) {
            let item = items.iter().find(|i| i["path"] == dir.to_str().unwrap()).unwrap();
            assert_eq!(item["tier"] == "protected", protected, "{item}");
        }
    };
    settle();
    check(true, [false; 3]);
    check(false, [false; 3]);
    git(&repo, &["add", "-f", "--", ":(literal):literal[1]/target/debug/bin"]);
    check(false, [false, true, false]);
    check(true, [false, true, false]);
    std::fs::write(git_dir.join("index"), "broken").unwrap();
    check(false, [true; 3]);
}

#[test]
fn a_replaced_or_unknown_journal_forces_a_full_walk() {
    let env = Env::new("journal");
    let index = env.dir.join("poo/state/index.json");
    let scan = || env.poo_with(&["scan", "--json"], &[("POO_ISOLATED", "1".into())]).1;
    scan();
    for old in [false, true] {
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        if old {
            saved.as_object_mut().unwrap().remove("journal");
            saved.as_object_mut().unwrap().remove("containers");
        } else {
            let first = saved["journal"][0].as_u64().unwrap();
            saved["journal"][0] = (first ^ 1).into();
        }
        std::fs::write(&index, serde_json::to_vec(&saved).unwrap()).unwrap();
        let trace = scan();
        assert!(trace.contains("full walk: file-change journal changed or unavailable"), "{trace}");
        assert!(!trace.contains("ms  replay"), "{trace}");
    }
}

/// A package lock can change without disturbing a large sibling. Check the
/// sibling's entry in its parent, and every changed branch, on every replay.
#[test]
fn busy_cache_reuses_only_unaffected_branches() {
    let env = Env::new("busy-cache");
    let cache = env.dir.join("home/.cache/tool");
    let packages = cache.join("packages");
    let big = packages.join("fuzz");
    let deep = big.join("a/b/c/d/cache");
    let locks = cache.join("locks");
    std::fs::create_dir_all(deep.join("unused")).unwrap();
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::write(big.join("blob"), vec![7; 33_000_000]).unwrap();
    let inspect = |full: bool, protected: bool| {
        settle();
        let mut args = vec!["scan", "--progress", "--json"];
        if full { args.push("--full"); }
        let (report, trace) = env.poo_with(&args, &[("POO_ISOLATED", "1".into())]);
        let item = report["items"].as_array().unwrap().iter().find(|i| i["path"] == cache.to_str().unwrap()).unwrap();
        assert_eq!(item["tier"] == "protected", protected, "{item:?} {trace}");
        assert_eq!(item["report_only"].as_bool().unwrap_or(false), protected, "{item:?}");
        if !full {
            assert!(trace.contains("ms  replay") && !trace.contains("full walk:"), "{trace}");
        }
        trace
    };
    inspect(true, false);
    // Churn in the top-level cache directory should keep this tool's
    // branch records intact when the whole folder is unchanged.
    std::fs::create_dir(cache.with_file_name("other-tool")).unwrap();
    let trace = inspect(false, false);
    assert!(trace.contains("container checks: reused 1 of 1"), "{trace}");
    for i in 0..2 {
        std::fs::write(locks.join(format!("{i}.lock")), "lock").unwrap();
        let trace = inspect(false, false);
        assert!(trace.contains("branch hits 1"), "{trace}");
    }
    // The lock can also be directly in the cache root. Neither the
    // packages directory nor anything inside it changed.
    std::fs::write(cache.join("build.lock"), "busy").unwrap();
    let trace = inspect(false, false);
    assert!(trace.contains("branch hits 1"), "{trace}");
    // A marker in the *parent* changes what the unchanged folder means.
    std::fs::write(packages.join("README"), "private").unwrap();
    inspect(false, true);
    std::fs::remove_file(packages.join("README")).unwrap();
    inspect(false, false);
    // No byte or file count changes, but a directory inside the branch did.
    std::fs::rename(deep.join("unused"), deep.join("download")).unwrap();
    inspect(false, true);
    inspect(true, true);
    std::fs::rename(deep.join("download"), deep.join("unused")).unwrap();
    inspect(false, false);
    // A rename of the intermediate directory can also present as an
    // event at the cache root. This time its identity must veto reuse.
    let away = cache.join(".away");
    let moved = away.join(deep.strip_prefix(&packages).unwrap());
    std::fs::rename(&packages, &away).unwrap();
    std::fs::rename(moved.join("unused"), moved.join("download")).unwrap();
    std::fs::rename(&away, &packages).unwrap();
    inspect(false, true);
    inspect(true, true);
}

/// Refreshing the list of removed apps and remeasuring a changed cache in
/// the same scan must not charge its hard links to a discarded measurement.
#[test]
fn refreshed_leftover_measures_its_hard_links_once() {
    let env = Env::new("leftover-links");
    let cfg = env.dir.join("poo/config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        .replace("\"leftovers.caches\", ", "").replace(", \"leftovers.caches\"", "");
    std::fs::write(&cfg, text).unwrap();
    let cache = env.dir.join("home/Library/Caches/org.poofixture.Uninstalled");
    let blob = cache.join("blob");
    write_mb(&blob, 2);
    std::fs::hard_link(&blob, cache.join("second")).unwrap();
    let index = env.dir.join("poo/state/index.json");
    let read = || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap() };
    let bytes = |idx: &serde_json::Value| {
        let row = idx["raws"].as_array().unwrap().iter().find(|r| r["path"] == cache.to_str().unwrap()).unwrap();
        assert_eq!(row["origin"], "slow");
        row["sized"][0]["bytes"].as_u64().unwrap()
    };
    env.poo(&["scan", "--full", "--json"]);
    let mut before = read();
    let expected = bytes(&before);
    assert!((2_000_000..3_000_000).contains(&expected));
    before["slow_at"] = 0.into();
    std::fs::write(&index, before.to_string()).unwrap();
    std::fs::rename(cache.join("second"), cache.join("renamed")).unwrap();
    settle();
    let (_, trace) = env.poo(&["scan", "--json"]);
    assert!(trace.contains("ms  replay") && trace.contains("app leftovers answered"), "{trace}");
    assert_eq!(bytes(&read()), expected, "{trace}");
}
