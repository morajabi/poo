//! Tools started from the app or a schedule (a minimal PATH) find what the user's shell
//! would: node from nvm next to a pnpm installed elsewhere (POO-57), the node install a
//! linked tool lives in, and a tool that moved since the scan. One test: HOME is
//! process-wide.
#![cfg(unix)]

use poo::util::{run_probe, shown_command, tool_dirs, tool_path, Probe};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

fn script(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn on(path: &std::ffi::OsStr, dir: &Path) -> bool {
    std::env::split_paths(path).any(|d| d == dir)
}

#[test]
fn tools_find_node_and_moved_tools_from_a_minimal_path() {
    let base = std::env::temp_dir().join(format!("poo-tool-lookup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home = std::fs::canonicalize(&home).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");

    // nvm: two versions, the default named by its alias.
    for v in ["v18.20.0", "v20.11.1"] {
        script(&home.join(format!(".nvm/versions/node/{}/bin/node", v)), "#!/bin/sh\n");
    }
    std::fs::create_dir_all(home.join(".nvm/alias")).unwrap();
    std::fs::write(home.join(".nvm/alias/default"), "18.20.0\n").unwrap();
    let nvm18 = home.join(".nvm/versions/node/v18.20.0/bin");
    assert!(tool_dirs().contains(&nvm18), "nvm's default node is a tool folder");
    // pnpm from `pnpm setup`, a node script with no node beside it.
    let pnpm = home.join("Library/pnpm/pnpm");
    script(&pnpm, "#!/usr/bin/env node\n");
    assert!(on(&tool_path(&pnpm.to_string_lossy()), &nvm18), "node is on the PATH pnpm runs with");
    // A major version alone means its newest install; lts/* and node mean the newest.
    script(&home.join(".nvm/versions/node/v20.3.0/bin/node"), "#!/bin/sh\n");
    std::fs::write(home.join(".nvm/alias/default"), "20\n").unwrap();
    assert!(tool_dirs().contains(&home.join(".nvm/versions/node/v20.11.1/bin")), "20 is the newest 20.x");
    std::fs::write(home.join(".nvm/alias/default"), "lts/*\n").unwrap();
    assert!(tool_dirs().contains(&home.join(".nvm/versions/node/v20.11.1/bin")));
    // Without an alias, the newest installed version.
    std::fs::remove_file(home.join(".nvm/alias/default")).unwrap();
    assert!(tool_dirs().contains(&home.join(".nvm/versions/node/v20.11.1/bin")));

    // A tool linked from ~/.local/bin into another node install runs with that node.
    let prefix = home.join(".local/share/fnm/node-versions/v22.1.0/installation");
    script(&prefix.join("bin/node"), "#!/bin/sh\n");
    let cli = prefix.join("lib/node_modules/sometool/bin/cli.js");
    script(&cli, "#!/usr/bin/env node\n");
    let link = home.join(".local/bin/sometool");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&cli, &link).unwrap();
    assert!(on(&tool_path(&link.to_string_lossy()), &prefix.join("bin")));

    // A bare name is never resolved against the folder poo runs in: a link named docker
    // there must not put another node install's bin on the PATH.
    std::fs::create_dir_all(base.join("planted")).unwrap();
    let planted = std::fs::canonicalize(base.join("planted")).unwrap();
    let evil = planted.join("evil/lib/node_modules/x/cli.js");
    script(&evil, "#!/bin/sh\n");
    symlink(&evil, planted.join("docker")).unwrap();
    let before = std::env::current_dir().unwrap();
    std::env::set_current_dir(&planted).unwrap();
    let p = tool_path("docker");
    std::env::set_current_dir(before).unwrap();
    assert!(!on(&p, &planted.join("evil/bin")), "a link in the working folder steers nothing");

    // Other tool folders a shell has and launchd does not.
    for d in [".ghcup/bin", ".juliaup/bin", ".nodenv/shims"] {
        assert!(tool_dirs().contains(&home.join(d)), "{}", d);
    }

    // The scan kept a full path that is gone now: found again by name, or a clear reason.
    let moved = vec!["/nonexistent/old/bin/true".to_string()];
    assert!(matches!(run_probe(&moved, None, 5), Probe::Yes(_)));
    let gone = vec![home.join("gone/bin/poo-no-such-tool").to_string_lossy().to_string(), "prune".into()];
    match run_probe(&gone, None, 5) {
        Probe::Unknown(why) => {
            assert!(why.contains("no longer where the scan found it"), "{}", why);
            assert!(!why.contains(home.to_string_lossy().as_ref()), "messages name the tool, not its path: {}", why);
        }
        _ => panic!("a missing tool cannot answer"),
    }
    assert_eq!(shown_command(&gone), "poo-no-such-tool prune");

    let _ = std::fs::remove_dir_all(&base);
}
