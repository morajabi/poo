//! How poo tells that a branch's work landed: fast-forward, squash, rebase, a merged PR
//! with commits after it, and a deleted upstream. Builds throwaway repos in $TMPDIR.

use poo::providers::git::{self, Landed};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str, msg: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

struct Sandbox {
    root: PathBuf,
    repo: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let root = std::env::temp_dir().join(format!("poo-landed-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "--bare", "origin.git"]);
        git(&root, &["clone", "-q", "origin.git", "repo"]);
        let repo = root.join("repo");
        commit(&repo, "a.txt", "a\n", "base");
        git(&repo, &["push", "-q", "-u", "origin", "main"]);
        git(&repo, &["remote", "set-head", "origin", "main"]);
        Sandbox { root, repo }
    }

    fn branch(&self, name: &str) {
        git(&self.repo, &["checkout", "-q", "-b", name, "main"]);
    }

    fn main(&self) {
        git(&self.repo, &["checkout", "-q", "main"]);
    }

    fn push_main(&self) {
        git(&self.repo, &["push", "-q", "origin", "main"]);
        git(&self.repo, &["fetch", "-q", "origin"]);
    }

    fn landed(&self, branch: &str) -> Option<Landed> {
        git::landed(&self.repo, branch, "origin/main", Some(branch))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn fast_forward_and_unmerged() {
    let s = Sandbox::new("ff");
    s.branch("ff");
    commit(&s.repo, "b.txt", "b\n", "ff work");
    s.branch("open");
    commit(&s.repo, "c.txt", "c\n", "open work");
    s.main();
    git(&s.repo, &["merge", "-q", "--ff-only", "ff"]);
    s.push_main();
    assert_eq!(s.landed("ff"), Some(Landed::Ancestor));
    assert_eq!(s.landed("open"), None);
    assert!(git::is_merged(&s.repo, "ff", "origin/main"));
    assert!(!git::is_merged(&s.repo, "open", "origin/main"));
}

#[test]
fn squash_merge_counts_even_after_main_moves_on() {
    let s = Sandbox::new("squash");
    s.branch("feat");
    commit(&s.repo, "b.txt", "one\n", "feat 1");
    commit(&s.repo, "b.txt", "one\ntwo\n", "feat 2");
    s.main();
    git(&s.repo, &["merge", "-q", "--squash", "feat"]);
    git(&s.repo, &["commit", "-q", "-m", "feat (#1)"]);
    commit(&s.repo, "z.txt", "later\n", "unrelated later work");
    s.push_main();
    assert_eq!(s.landed("feat"), Some(Landed::Tree));
    assert!(git::is_merged(&s.repo, "feat", "origin/main"), "the hook's check sees squash merges too");
}

#[test]
fn rebase_merge_counts_when_main_changed_the_same_file_since() {
    let s = Sandbox::new("rebase");
    s.branch("feat");
    commit(&s.repo, "c.txt", "v1\n", "add c");
    let picked = git(&s.repo, &["rev-parse", "HEAD"]);
    s.main();
    commit(&s.repo, "d.txt", "d\n", "main moved");
    git(&s.repo, &["cherry-pick", picked.as_str()]);
    commit(&s.repo, "c.txt", "v2\n", "c changed again");
    s.push_main();
    // Merging feat now conflicts with main's newer c.txt, but its patch is in main.
    assert_eq!(s.landed("feat"), Some(Landed::Patch));
}

#[test]
fn commits_after_a_merged_head_are_counted() {
    let s = Sandbox::new("after");
    s.branch("feat");
    commit(&s.repo, "b.txt", "b\n", "feat");
    let merged_head = git(&s.repo, &["rev-parse", "HEAD"]);
    commit(&s.repo, "b.txt", "b\nmore\n", "after the merge");
    s.main();
    git(&s.repo, &["merge", "-q", "--squash", &merged_head]);
    git(&s.repo, &["commit", "-q", "-m", "feat (#2)"]);
    s.push_main();
    // The extra commit never reached main: no content check calls this landed.
    assert_eq!(s.landed("feat"), None);
    assert_eq!(git::commits_after(&s.repo, &merged_head, "feat"), Some(1));
    assert_eq!(git::commits_after(&s.repo, "0123456789012345678901234567890123456789", "feat"), None);
    let pr = Landed::Pr { number: 2, extra: Some(1) };
    assert!(!pr.complete());
    assert!(Landed::Pr { number: 2, extra: Some(0) }.complete());
    assert!(pr.describe("main").contains("1 local commit made after it"));
}

#[test]
fn deleted_upstream_is_a_hint() {
    let s = Sandbox::new("gone");
    s.branch("feat");
    commit(&s.repo, "b.txt", "b\n", "feat");
    git(&s.repo, &["push", "-q", "-u", "origin", "feat"]);
    git(&s.repo, &["push", "-q", "origin", "--delete", "feat"]);
    git(&s.repo, &["fetch", "-q", "--prune", "origin"]);
    s.main();
    let l = s.landed("feat");
    assert_eq!(l, Some(Landed::Gone));
    assert!(!l.unwrap().complete(), "a deleted remote branch alone never makes a worktree removable");
}

#[test]
fn github_slugs() {
    let s = Sandbox::new("slug");
    for (url, want) in [
        ("git@github.com:usenoor/poo.git", Some("usenoor/poo")),
        ("https://github.com/usenoor/poo", Some("usenoor/poo")),
        ("ssh://git@github.com/usenoor/poo.git", Some("usenoor/poo")),
        ("https://gitlab.com/usenoor/poo.git", None),
    ] {
        git(&s.repo, &["remote", "set-url", "origin", url]);
        assert_eq!(git::github_slug(&s.repo).as_deref(), want, "{}", url);
    }
}

#[test]
fn squash_on_the_parents_default_branch() {
    let s = Sandbox::new("parent");
    s.branch("feat");
    commit(&s.repo, "b", "one", "one");
    commit(&s.repo, "b", "two", "two");
    s.main();
    git(&s.repo, &["merge", "-q", "--squash", "feat"]);
    git(&s.repo, &["commit", "-q", "-m", "squash"]);
    git(&s.repo, &["remote", "add", "project", "git@github.com:Org/app.git"]);
    git(&s.repo, &["remote", "add", "upstream", "https://github.com/other/app"]);
    git(&s.repo, &["update-ref", "refs/remotes/project/stable", "HEAD"]);
    assert_eq!(s.landed("feat"), None);
    let targets = git::parent_targets(&s.repo, "org/app", "stable");
    assert_eq!(targets, ["refs/remotes/project/stable"]);
    assert_eq!(git::landed_on(&s.repo, "feat", &targets, None), Some(Landed::Tree));
}

#[cfg(unix)]
#[test]
fn parent_pr_requires_the_fork_owner_and_contains_the_local_head() {
    use std::os::unix::fs::PermissionsExt;
    let s = Sandbox::new("parent-pr");
    let wt = s.repo.join(".claude/worktrees/feat");
    git(&s.repo, &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()]);
    git(&s.repo, &["remote", "set-url", "origin", "git@github.com:me/app.git"]);
    commit(&wt, "b", "one", "one");
    // A maintainer added a commit before merging the PR into a non-default branch.
    git(&s.repo, &["checkout", "-q", "-b", "updated", "feat"]);
    git(&s.repo, &["commit", "-q", "--allow-empty", "-m", "maintainer update"]);
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    s.main();
    let gh = s.root.join("gh");
    let response = s.root.join("pulls.json");
    std::fs::write(&response, format!(r#"[{{"number":7,"merged_at":null,"head":{{"sha":"{head}"}}}},{{"number":8,"merged_at":"2026-01-01T00:00:00Z","head":{{"sha":"{head}"}},"base":{{"ref":"release"}}}}]"#)).unwrap();
    std::fs::write(&gh, r#"#!/bin/sh
case "$*" in
  --version) echo gh ;;
  "api --hostname github.com repos/me/app") echo '{"fork":true,"parent":{"full_name":"org/app","default_branch":"stable"}}' ;;
  "api --hostname github.com --method GET --paginate repos/org/app/pulls -f state=closed -f head=me:feat -f per_page=100")
    cat "$HOME/pulls.json" ;;
  *) echo '[]' ;;
esac
"#).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let poo = || {
        let mut poo = Command::new(env!("CARGO_BIN_EXE_poo"));
        poo
            .env_clear().env("HOME", s.root.canonicalize().unwrap()).env("POO_HOME", s.root.join(".poo"))
            .env("PATH", format!("{}:/usr/bin:/bin", s.root.display()))
            .env("POO_NO_UPDATE_CHECK", "1").env("POO_NO_TELEMETRY", "1");
        poo
    };
    let scan = || {
        let out = poo().args(["scan", "--root"]).arg(&s.repo).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let out = poo().args(["ls", "--json"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let report = scan();
    assert!(report.contains("pull request #8 merged into org/app"), "{report}");
    assert!(!report.contains("merged into org/app/"), "{report}");
    assert!(report.contains(r#""default_branch": "main""#), "{report}");

    let out = poo().args(["--text", "prompt"]).arg(&wt).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let prompt = String::from_utf8(out.stdout).unwrap();
    assert!(prompt.contains(r#"- landed_in: "org/app""#), "{prompt}");

    // Refresh the parent before pruning.
    let cache = s.root.join(".poo/state/prs.json");
    let read_cache = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&cache).unwrap()).unwrap();
    let mut entries = read_cache();
    let parent = "parent\tme/app";
    let pulls = "prs\torg/app\tme\tfeat";
    let hour_ago = poo::util::now() - 3600;
    entries[parent]["checked_at"] = (poo::util::now() - 61 * 86400).into();
    entries[parent]["parent"][1] = "old-default".into();
    std::fs::write(&cache, entries.to_string()).unwrap();
    scan();
    let entries = read_cache();
    assert_eq!(entries[parent]["parent"][1], "stable");

    // A tag at the merged head must not hide new work on the branch.
    git(&s.repo, &["tag", "feat", &head]);
    commit(&wt, "b", "two", "after merge");
    let report = scan();
    assert!(report.contains("pull request #8 merged; 1 local commit made after it never landed"), "{report}");

    let config = s.root.join(".poo/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[hooks]\nremove_landed_worktrees = true\nnotify = false\n").unwrap();
    let hook = || {
        let out = poo().args(["hook", "agent-done", "--agent", "codex", "--detached", "--cwd"]).arg(&wt).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    hook();
    assert!(wt.exists());
    let log = std::fs::read_to_string(s.root.join(".poo/state/hooks.log")).unwrap();
    assert!(log.contains("work not landed yet; left alone"), "{log}");

    // After the recheck interval, a second merged PR covers the new commit.
    let new_head = git(&wt, &["rev-parse", "HEAD"]);
    std::fs::write(&response, format!(r#"[{{"number":9,"merged_at":"2026-01-02T00:00:00Z","head":{{"sha":"{new_head}"}}}}]"#)).unwrap();
    let mut entries = read_cache();
    entries[pulls]["checked_at"] = hour_ago.into();
    std::fs::write(&cache, entries.to_string()).unwrap();
    let report = scan();
    assert!(report.contains("pull request #9 merged into org/app"), "{report}");

    // Even after the recheck interval, a failed gh call must not hide a fetched parent.
    git(&s.repo, &["remote", "add", "project", "https://github.com/org/app"]);
    git(&s.repo, &["update-ref", "refs/remotes/project/stable", "refs/heads/feat"]);
    let mut entries = read_cache();
    entries[parent]["checked_at"] = hour_ago.into();
    std::fs::write(&cache, entries.to_string()).unwrap();
    std::fs::write(&gh, "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho gh\n").unwrap();
    let report = scan();
    assert!(report.contains("its commits are already in project/stable"), "{report}");
    assert!(report.contains(r#""default_branch": "main""#), "{report}");
    assert_eq!(read_cache()[parent]["failed"], true);

    hook();
    assert!(!wt.exists(), "the hook should remove the clean worktree landed in project/stable");
}
