//! Agent onboarding: the skill, MCP registration for coding agents, and the
//! setup brief an agent follows to configure poo for its user.

use crate::catalog::Catalog;
use crate::config::Config;
use crate::model::{Report, RuleKind, Tier};
use crate::util::{bytes, home, tilde, tool_command, which};
use anyhow::{Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use crate::windows::MetadataExt;

pub const SKILL: &str = include_str!("skill.md");
pub const MODS_DOCS: &str = include_str!("../docs/mods.md");
/// The coding agent running this process, from the variables agents set in their shells
/// (`POO_AGENT` to set it by hand). Used to make agents ask before persistent changes.
pub fn agent_context() -> Option<String> {
    let set = |k: &str| std::env::var_os(k).map_or(false, |v| !v.is_empty());
    if let Ok(v) = std::env::var("POO_AGENT") {
        return (!v.is_empty() && v != "0").then_some(v);
    }
    if set("CLAUDECODE") {
        Some("claude".into())
    } else if set("CODEX_THREAD_ID") || set("CODEX_SANDBOX") {
        Some("codex".into())
    } else if set("ANTIGRAVITY_AGENT") || set("ANTIGRAVITY_CONVERSATION_ID") {
        // Set by the Antigravity CLI and App for the commands their agent runs.
        Some("antigravity".into())
    } else if let Ok(v) = std::env::var("AI_AGENT") {
        (!v.is_empty()).then_some(v)
    } else {
        None
    }
}

/// Bump when the installed files change shape.
pub const INTEGRATION_VERSION: u32 = 2;

const SKILL_MARKER: &str = "<!-- managed by poo; `poo integration install` overwrites this file. POO_INTEGRATION_VERSION=";

pub fn skill_stub() -> String {
    format!(
        "---\nname: poo\ndescription: Inspect and safely free disk space on a developer Mac with the poo CLI. Use when the user is low on disk space, asks what takes space, wants to clean builds, caches, DerivedData, simulators, Docker or agent worktrees, or asks to configure poo. When poo is installed, prefer it over ad-hoc cleanup commands and other cleanup scripts.\n---\n\n{SKILL_MARKER}{} -->\n\n# poo\n\nBefore using poo, run `poo --skill` and follow it. The installed binary is the\nauthority for commands and flags.\n\nNever delete files yourself; clean through `poo clean` or `poo free`, which\nre-check every item and skip running builds and worktrees with uncommitted changes\n(`--include-in-use` stashes those changes first). Ask before\ncleaning anything the user has not seen, and before adding schedules or hooks.\n",
        INTEGRATION_VERSION
    )
}

fn env_dir(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| home().join(default))
}

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub id: &'static str,
    pub name: &'static str,
    pub detected: bool,
    pub skill_path: Option<String>,
    pub skill_installed: bool,
    pub skill_current: bool,
    pub skill_external: bool,
    pub mcp_config: Option<String>,
    pub mcp_registered: bool,
}

struct Spec {
    id: &'static str,
    name: &'static str,
    bin: &'static str,
    dir: PathBuf,
    /// Other folders whose presence means the agent is installed.
    also: Vec<PathBuf>,
    skill_dir: Option<PathBuf>,
    mcp: McpKind,
}

enum McpKind {
    ClaudeCli,
    CodexToml(PathBuf),
    JsonServers(PathBuf),
    OpenCode(PathBuf),
    None,
}

/// Other names people use for an agent: `agy` is the Antigravity CLI.
pub fn canonical_id(id: &str) -> &str {
    match id {
        "agy" => "antigravity",
        other => other,
    }
}

fn specs() -> Vec<Spec> {
    let claude = env_dir("CLAUDE_CONFIG_DIR", ".claude");
    let codex = env_dir("CODEX_HOME", ".codex");
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    vec![
        Spec { id: "claude", name: "Claude Code", bin: "claude", dir: claude.clone(), also: vec![], skill_dir: Some(claude.join("skills/poo")), mcp: McpKind::ClaudeCli },
        Spec { id: "codex", name: "Codex", bin: "codex", dir: codex.clone(), also: vec![], skill_dir: Some(codex.join("skills/poo")), mcp: McpKind::CodexToml(codex.join("config.toml")) },
        // The Antigravity App and its CLI (agy) read the same ~/.gemini/config folder.
        Spec {
            id: "antigravity",
            name: "Antigravity",
            bin: "agy",
            dir: home().join(".gemini/config"),
            also: vec![home().join(".gemini/antigravity"), home().join(".gemini/antigravity-cli"), PathBuf::from("/Applications/Antigravity.app")],
            skill_dir: Some(home().join(".gemini/config/skills/poo")),
            mcp: McpKind::JsonServers(home().join(".gemini/config/mcp_config.json")),
        },
        Spec { id: "cursor", name: "Cursor", bin: "cursor-agent", dir: home().join(".cursor"), also: vec![], skill_dir: Some(home().join(".cursor/skills/poo")), mcp: McpKind::JsonServers(home().join(".cursor/mcp.json")) },
        Spec { id: "opencode", name: "OpenCode", bin: "opencode", dir: xdg.join("opencode"), also: vec![], skill_dir: Some(xdg.join("opencode/skills/poo")), mcp: McpKind::OpenCode(xdg.join("opencode/opencode.json")) },
        Spec { id: "gemini", name: "Gemini CLI", bin: "gemini", dir: home().join(".gemini"), also: vec![], skill_dir: None, mcp: McpKind::JsonServers(home().join(".gemini/settings.json")) },
        Spec { id: "windsurf", name: "Windsurf", bin: "windsurf", dir: home().join(".codeium/windsurf"), also: vec![], skill_dir: None, mcp: McpKind::JsonServers(home().join(".codeium/windsurf/mcp_config.json")) },
        Spec { id: "claude-desktop", name: "Claude desktop app", bin: "", dir: home().join("Library/Application Support/Claude"), also: vec![], skill_dir: None, mcp: McpKind::JsonServers(home().join("Library/Application Support/Claude/claude_desktop_config.json")) },
        Spec { id: "agents", name: "Shared skills folder (~/.agents)", bin: "", dir: home().join(".agents"), also: vec![], skill_dir: Some(home().join(".agents/skills/poo")), mcp: McpKind::None },
    ]
}

/// A `poo` entry under the servers key itself: "poo" anywhere else in the file (a project
/// folder, a tool name) is not a registration.
fn mcp_registered(spec: &Spec) -> bool {
    let json_has = |path: &Path, key: &str| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v.get(key).and_then(|m| m.as_object()).is_some_and(|m| m.contains_key("poo")))
    };
    match &spec.mcp {
        McpKind::ClaudeCli => json_has(&home().join(".claude.json"), "mcpServers"),
        // A config this toml parser cannot read still counts by the table header poo writes.
        McpKind::CodexToml(p) => std::fs::read_to_string(p).is_ok_and(|t| match t.parse::<toml::Table>() {
            Ok(table) => table.get("mcp_servers").and_then(|v| v.as_table()).is_some_and(|m| m.contains_key("poo")),
            Err(_) => t.contains("[mcp_servers.poo]"),
        }),
        McpKind::JsonServers(p) => json_has(p, "mcpServers"),
        McpKind::OpenCode(p) => json_has(p, "mcp"),
        McpKind::None => false,
    }
}

fn mcp_path(spec: &Spec) -> Option<String> {
    match &spec.mcp {
        McpKind::ClaudeCli => Some("~/.claude.json (via `claude mcp add`)".into()),
        McpKind::CodexToml(p) | McpKind::JsonServers(p) | McpKind::OpenCode(p) => Some(tilde(p)),
        McpKind::None => None,
    }
}

struct Skill {
    file: PathBuf,
    external: bool,
    current: bool,
}

/// Read just the front matter and the ownership marker. A manager can install a much
/// larger document, or give the folder a different name from the skill it contains.
fn read_skill(dir: &Path, default: &Path) -> Option<Skill> {
    use std::io::Read;
    let file = dir.join("SKILL.md");
    let md = std::fs::metadata(&file).ok()?;
    if !md.is_file() {
        return None;
    }
    let mut prefix = Vec::new();
    std::fs::File::open(&file).ok()?.take(16 * 1024).read_to_end(&mut prefix).ok()?;
    let text = String::from_utf8_lossy(&prefix);
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(&text).lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut named = false;
    loop {
        let line = lines.next()?;
        if line.trim() == "---" {
            break;
        }
        if let Some((_, name)) = line.split_once(':').filter(|(key, value)| key.trim_end() == "name" && value.starts_with(char::is_whitespace)) {
            let name = name.split_once(" #").map_or(name, |(value, _)| value);
            named = matches!(name.trim(), "poo" | "'poo'" | "\"poo\"");
        }
    }
    if !named {
        return None;
    }
    // poo only ever writes skills/poo. A copied stub in another folder belongs to
    // whoever placed it there, even when it still carries our marker.
    let marker = lines.find(|line| !line.trim().is_empty()).unwrap_or_default();
    let version = marker.strip_prefix(SKILL_MARKER).and_then(|v| v.strip_suffix(" -->"))
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
    let external = dir != default || dir.is_symlink() || file.is_symlink() || md.nlink() != 1 || version.is_none();
    let current = external || version.is_some_and(|v| v == INTEGRATION_VERSION.to_string());
    Some(Skill { file, external, current })
}

fn find_skill(default: &Path) -> Option<Skill> {
    read_skill(default, default).or_else(|| {
        let mut dirs: Vec<_> = std::fs::read_dir(default.parent()?).ok()?.flatten()
            .map(|entry| entry.path()).collect();
        dirs.sort();
        dirs.iter().filter(|dir| *dir != default).find_map(|dir| read_skill(dir, default))
    })
}

pub fn external_note(file: &str) -> String {
    format!("skill at {} managed elsewhere; update it with your skill manager or dotfiles", file)
}

pub fn status() -> Vec<Target> {
    specs()
        .into_iter()
        .map(|s| {
            let skill = s.skill_dir.as_deref().and_then(find_skill);
            Target {
                id: s.id,
                name: s.name,
                detected: s.dir.is_dir() || s.also.iter().any(|d| d.exists()) || (!s.bin.is_empty() && which(s.bin).is_some()),
                skill_path: skill.as_ref().map(|k| tilde(&k.file))
                    .or_else(|| s.skill_dir.as_ref().map(|d| tilde(&d.join("SKILL.md")))),
                skill_installed: skill.is_some(),
                skill_current: skill.as_ref().is_some_and(|k| k.current),
                skill_external: skill.as_ref().is_some_and(|k| k.external),
                mcp_config: mcp_path(&s),
                mcp_registered: mcp_registered(&s),
            }
        })
        .collect()
}

/// Only a missing config can be created from scratch. A broken link, a read
/// error or invalid UTF-8 must never turn into permission to replace a file.
pub(crate) fn read_config(path: &Path) -> Result<String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => return Ok(String::new()),
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        Ok(md) if !md.is_file() => anyhow::bail!("{} is not a regular file", path.display()),
        Ok(_) => {}
    }
    std::fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))
}

pub(crate) fn write_atomic(path: &Path, content: &str) -> Result<()> {
    write_configs(&[(path, content)])
}

/// Stage both Codex files before replacing either. A locked config can still
/// reject the second rename, so keep the previous hooks file until both succeed.
pub(crate) fn write_configs(files: &[(&Path, &str)]) -> Result<()> {
    use std::io::Write;
    struct Staged<'a> {
        tmp: PathBuf,
        real: PathBuf,
        content: &'a str,
        existed: bool,
        backup: Option<PathBuf>,
    }
    let mut staged = Vec::new();
    let mut committed = 0;
    let mut res = (|| {
        for &(path, content) in files {
            let (real, permissions) = match std::fs::metadata(path) {
                Ok(md) => {
                    if md.nlink() > 1 {
                        anyhow::bail!("{} is hard-linked; not touching it", path.display());
                    }
                    if read_config(path)? == content {
                        continue;
                    }
                    (std::fs::canonicalize(path)?, Some(md.permissions()))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => (path.to_path_buf(), None),
                Err(e) => return Err(e.into()),
            };
            std::fs::create_dir_all(real.parent().unwrap())?;
            let mut tmp = real.file_name().unwrap_or_default().to_os_string();
            tmp.push(format!(".poo-{}.tmp", std::process::id()));
            let tmp = real.with_file_name(tmp);
            // Config files can hold tokens. Start private and never follow a pre-existing link.
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.write(true).create_new(true).open(&tmp)?;
            staged.push(Staged { tmp, real, content, existed: permissions.is_some(), backup: None });
            file.write_all(content.as_bytes())?;
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
        }
        let count = staged.len();
        for item in &mut staged {
            if item.existed && committed + 1 < count {
                // A same-directory link preserves permissions and metadata
                // without needing space for another copy of a large file.
                let backup = item.tmp.with_extension("bak");
                std::fs::hard_link(&item.real, &backup)?;
                item.backup = Some(backup);
            }
            std::fs::rename(&item.tmp, &item.real)?;
            committed += 1;
        }
        Ok(())
    })();
    for (i, item) in staged.into_iter().enumerate().rev() {
        if i >= committed {
            let _ = std::fs::remove_file(&item.tmp);
        }
        if i < committed && res.is_err() {
            // Never undo someone else's edit made during the install.
            let restored = if read_config(&item.real).as_deref().ok() != Some(item.content) {
                false
            } else if let Some(backup) = &item.backup {
                std::fs::rename(backup, &item.real).is_ok()
            } else {
                std::fs::remove_file(&item.real).is_ok()
            };
            if !restored {
                let saved = item.backup.map(|p| format!(". Original saved at {}", p.display())).unwrap_or_default();
                res = res.with_context(|| format!("install failed and could not restore {}{}", item.real.display(), saved));
            }
        } else if let Some(backup) = item.backup {
            let _ = std::fs::remove_file(backup);
        }
    }
    res
}

pub(crate) fn read_json(path: &Path) -> Result<serde_json::Value> {
    let text = read_config(path)?;
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let v: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("{} is not valid JSON", path.display()))?;
    if !v.is_object() {
        anyhow::bail!("{} is not a JSON object", path.display());
    }
    Ok(v)
}

fn set_json_server(path: &Path, key: &str, server: Option<serde_json::Value>) -> Result<()> {
    let mut v = read_json(path)?;
    if v.get(key).is_some_and(|s| !s.is_object()) {
        anyhow::bail!("{} in {} is not a JSON object", key, path.display());
    }
    if let Some(server) = server {
        v[key]["poo"] = server;
    } else if v.get_mut(key).and_then(|s| s.as_object_mut()).and_then(|m| m.remove("poo")).is_none() {
        return Ok(());
    }
    write_atomic(path, &(serde_json::to_string_pretty(&v)? + "\n"))
}

/// An explicit reinstall can migrate a versioned Homebrew path we wrote. Preserve
/// the rest of the file verbatim, including manual or differently named registrations.
fn install_codex(path: &Path, bin: &str) -> Result<()> {
    let text = read_config(path)?;
    let config = text.parse::<toml::Table>().with_context(|| format!("{} is not valid TOML", path.display()))?;
    let block = |exe: &str| format!(
        "# managed by poo (POO_INTEGRATION_VERSION={INTEGRATION_VERSION})\n[mcp_servers.poo]\ncommand = {exe:?}\nargs = [\"mcp\"]\n"
    );
    fn server(t: &toml::Table) -> Option<&toml::Value> {
        t.get("mcp_servers")?.get("poo")
    }
    let new = if let Some(existing) = server(&config) {
        let Some(old) = existing.get("command").and_then(|v| v.as_str()) else { return Ok(()) };
        if crate::util::brew_link(Path::new(old)).as_deref() != Some(Path::new(bin)) || !Path::new(bin).is_symlink() {
            return Ok(());
        }
        let previous = block(old);
        if text.matches(&previous).count() != 1 {
            return Ok(());
        }
        text.replacen(&previous, &block(bin), 1)
    } else {
        let separator = if text.is_empty() || text.ends_with('\n') { "\n" } else { "\n\n" };
        format!("{}{}{}", text, separator, block(bin))
    };
    let parsed = new.parse::<toml::Table>()?;
    if server(&parsed).and_then(|s| s.get("command")?.as_str()) != Some(bin) {
        anyhow::bail!("could not verify the poo MCP entry in {}", path.display());
    }
    write_atomic(path, &new)
}

pub fn install(id: &str, skill: bool, mcp: bool) -> Result<Vec<String>> {
    if crate::clean::read_only() {
        return Ok(vec![format!("POO_READ_ONLY set: would install the {} integration; nothing was written", id)]);
    }
    let id = canonical_id(id);
    let spec = specs().into_iter().find(|s| s.id == id).with_context(|| format!("unknown agent `{}`", id))?;
    let mut done = vec![];
    let bin = crate::util::poo_command();
    if skill {
        if let Some(dir) = &spec.skill_dir {
            match find_skill(dir) {
                Some(k) if k.external => done.push(external_note(&tilde(&k.file))),
                found => {
                    let file = dir.join("SKILL.md");
                    // A broken link, unreadable file or unrelated skill isn't a free slot.
                    if found.is_none() && (dir.is_symlink() || file.is_symlink() || file.try_exists()?) {
                        anyhow::bail!("{} is already in use, left it alone", tilde(&file));
                    }
                    write_atomic(&file, &skill_stub())?;
                    done.push(format!("skill → {}", tilde(&file)));
                }
            }
        }
    }
    if mcp {
        match &spec.mcp {
            McpKind::ClaudeCli => {
                if let Some(mut claude) = tool_command("claude") {
                    let _ = tool_command("claude").map(|mut c| c.args(["mcp", "remove", "--scope", "user", "poo"]).output());
                    let out = claude
                        .args(["mcp", "add", "--scope", "user", "poo", "--", &bin, "mcp"])
                        .output()
                        .context("running `claude mcp add`")?;
                    if !out.status.success() {
                        anyhow::bail!("claude mcp add failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                    }
                    done.push("mcp → claude mcp add --scope user poo".into());
                } else {
                    done.push(format!("mcp: `claude` not on PATH; run: claude mcp add --scope user poo -- {} mcp", bin));
                }
            }
            McpKind::CodexToml(p) => {
                install_codex(p, &bin)?;
                done.push(format!("mcp → {}", tilde(p)));
            }
            McpKind::JsonServers(p) => {
                set_json_server(p, "mcpServers", Some(serde_json::json!({"command": bin, "args": ["mcp"]})))?;
                done.push(format!("mcp → {}", tilde(p)));
            }
            McpKind::OpenCode(p) => {
                set_json_server(p, "mcp", Some(serde_json::json!({"type": "local", "command": [bin, "mcp"], "enabled": true})))?;
                done.push(format!("mcp → {}", tilde(p)));
            }
            McpKind::None => {}
        }
    }
    Ok(done)
}

pub fn uninstall(id: &str) -> Result<Vec<String>> {
    if crate::clean::read_only() {
        return Ok(vec![format!("POO_READ_ONLY set: would remove the {} integration; nothing was written", id)]);
    }
    let id = canonical_id(id);
    let spec = specs().into_iter().find(|s| s.id == id).with_context(|| format!("unknown agent `{}`", id))?;
    let mut done = vec![];
    if let Some(k) = spec.skill_dir.as_deref().and_then(find_skill) {
        if k.external {
            done.push(external_note(&tilde(&k.file)));
        } else {
            std::fs::remove_file(&k.file)?;
            if let Some(dir) = k.file.parent() {
                let _ = std::fs::remove_dir(dir);
            }
            done.push(format!("removed {}", tilde(&k.file)));
        }
    }
    match &spec.mcp {
        McpKind::ClaudeCli if which("claude").is_some() => {
            let _ = tool_command("claude").map(|mut c| c.args(["mcp", "remove", "--scope", "user", "poo"]).output());
            done.push("claude mcp remove poo".into());
        }
        McpKind::JsonServers(p) | McpKind::OpenCode(p) if p.try_exists()? || p.is_symlink() => {
            let key = if matches!(spec.mcp, McpKind::OpenCode(_)) { "mcp" } else { "mcpServers" };
            set_json_server(p, key, None)?;
            done.push(format!("removed poo from {}", tilde(p)));
        }
        McpKind::CodexToml(p) => {
            done.push(format!("edit {} and remove [mcp_servers.poo]", tilde(p)));
        }
        _ => {}
    }
    Ok(done)
}

/// The catalog as markdown. With `hits` (bytes per rule id found on this machine) only the
/// rules that matched, or are off, are listed in full and the rest counted per bucket.
pub fn catalog_section(cat: &Catalog, hits: Option<&std::collections::HashMap<&str, u64>>) -> String {
    let mut s = String::new();
    let push = |s: &mut String, line: String| {
        s.push_str(&line);
        s.push('\n');
    };
    push(&mut s, "## Everything poo knows (catalog)".into());
    match hits {
        Some(_) => push(&mut s, format!("{} rules in all. Listed: the rules that matched on this machine (with sizes) and rules that are off. For the rest of a bucket run `poo rules ls --bucket <id> --text` (or `--stack <s>`, `--tag <t>`).", cat.rules.len())),
        None => push(&mut s, "Use this to widen your view beyond what you already know about the user's setup. Rules marked (off) are disabled.".into()),
    }
    for b in &cat.buckets {
        let rules: Vec<_> = cat.rules.iter().filter(|r| r.bucket == b.id).collect();
        if rules.is_empty() {
            continue;
        }
        let shown: Vec<_> = rules.iter().filter(|r| hits.map_or(true, |h| h.contains_key(r.id.as_str()) || !r.enabled)).collect();
        match hits {
            Some(_) => push(&mut s, format!("### {} `{}`: {} of {} rules listed", b.name, b.id, shown.len(), rules.len())),
            None => push(&mut s, format!("### {} `{}`", b.name, b.id)),
        }
        for rule in shown {
            let kind = match rule.kind {
                RuleKind::Artifact => format!("dirs named {}", rule.names.raw.join("/")),
                RuleKind::Path => rule.paths.first().cloned().unwrap_or_default(),
                RuleKind::Provider => format!("provider {}", rule.provider.clone().unwrap_or_default()),
            };
            let size = hits.and_then(|h| h.get(rule.id.as_str())).map(|b| format!(" {} here,", bytes(*b))).unwrap_or_default();
            push(&mut s, format!("- `{}`{}{} {} [{}{}] {}{}", rule.id, if rule.enabled { "" } else { " (off)" }, size, rule.name, rule.cost.as_str(), rule.tier.map(|t| format!(", {}", t.as_str())).unwrap_or_default(), kind, rule.recommend.as_ref().map(|r| format!(". Tip: {}", r)).unwrap_or_default()));
        }
    }
    s
}

/// The brief an agent follows to configure poo for its user.
pub fn setup_brief(cfg: &Config, cat: &Catalog, r: &Report) -> String {
    let mut s = String::new();
    let push = |s: &mut String, line: String| {
        s.push_str(&line);
        s.push('\n');
    };
    push(&mut s, "# poo setup brief".into());
    push(&mut s, String::new());
    push(&mut s, "You are configuring poo, a disk-space tool for developers, for your user. Your goal: poo's buckets, tiers and plans should match how this user actually works, so they (and you) can free space without regret. Read all of this, combine it with what you already know about the user from memory and context, then propose a configuration and ask only what you cannot infer, in one message. Apply it with the commands at the end after the user answers: config changes decide what you and other agents may delete later.".into());
    push(&mut s, String::new());

    push(&mut s, "## Machine".into());
    push(&mut s, format!("- Disk: {} free of {} ({:.0}% used).", bytes(r.disk.free), bytes(r.disk.total), r.disk.used as f64 * 100.0 / r.disk.total.max(1) as f64));
    push(&mut s, format!("- poo found {} in {}. Last scan {}.", bytes(r.total_bytes), crate::util::plural(r.items.len() as u64, "item"), crate::util::age(r.scanned_at)));
    let (roots, detected) = cfg.effective_roots();
    push(&mut s, format!("- Dev roots{}: {}", if detected { " (auto-detected, not confirmed)" } else { "" }, roots.iter().map(|p| tilde(p)).collect::<Vec<_>>().join(", ")));
    let homes: Vec<String> = cat.worktree_homes.iter().filter(|h| crate::util::expand(&h.path).is_dir()).map(|h| format!("{} ({})", h.path, h.agent)).collect();
    push(&mut s, format!("- Agent worktree homes present: {}", if homes.is_empty() { "none".into() } else { homes.join(", ") }));
    let agents: Vec<String> = status().into_iter().filter(|t| t.detected).map(|t| format!("{}{}", t.name, if t.mcp_registered { " (poo MCP registered)" } else { "" })).collect();
    push(&mut s, format!("- Coding agents installed: {}", agents.join(", ")));
    push(&mut s, format!("- Setup completed before: {}", cfg.setup.completed_at.map(crate::util::iso8601).unwrap_or_else(|| "no".into())));
    push(&mut s, String::new());

    push(&mut s, "## Where the space is".into());
    for b in r.buckets.iter().filter(|b| b.count > 0) {
        let tiers: Vec<String> = Tier::all().iter().filter_map(|t| b.tiers.get(t.as_str()).map(|v| format!("{} {}", t.as_str(), bytes(*v)))).collect();
        push(&mut s, format!("- **{}** `{}`: {} ({}). Top groups: {}", b.name, b.id, bytes(b.bytes), tiers.join(", "), b.groups.iter().take(4).map(|g| format!("{} {}", g.name, bytes(g.bytes))).collect::<Vec<_>>().join(", ")));
    }
    push(&mut s, String::new());
    push(&mut s, "Plans right now:".into());
    for p in &r.plans {
        push(&mut s, format!("- `{}` {}: {} in {}. {}", p.id, p.name, bytes(p.bytes), crate::util::plural(p.count as u64, "item"), p.description));
    }
    push(&mut s, String::new());

    push(&mut s, "## Projects and duplication".into());
    let mut repos: std::collections::BTreeMap<String, (u64, usize, usize)> = Default::default();
    for p in &r.projects {
        let key = p.repo.clone().unwrap_or_else(|| p.path.clone());
        let e = repos.entry(key).or_default();
        e.0 += p.artifact_bytes;
        e.1 += 1;
        if p.kind == "worktree" {
            e.2 += 1;
        }
    }
    let mut repos: Vec<_> = repos.into_iter().collect();
    repos.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    push(&mut s, "Repos by build output and dependencies across all their checkouts:".into());
    for (repo, (b, n, wt)) in repos.iter().take(12) {
        push(&mut s, format!("- {}: {} across {} checkout(s), {} linked worktree(s)", tilde(Path::new(repo)), bytes(*b), n, wt));
    }
    push(&mut s, String::new());
    push(&mut s, "Projects (status from git activity; policy from config):".into());
    for p in r.projects.iter().take(25) {
        push(&mut s, format!("- {} [{}] {} {}, status {}, policy {:?}, stacks {}", tilde(Path::new(&p.path)), p.kind, bytes(p.artifact_bytes), p.agent.as_deref().map(|a| format!("(agent {})", a)).unwrap_or_default(), p.status, p.policy, p.stacks.join(",")).to_lowercase());
    }
    push(&mut s, String::new());

    // Where poo has been too eager: cleaned, then rebuilt within days.
    let back = crate::ops::rebuilt_after_clean(r, 14);
    if !back.is_empty() {
        push(&mut s, "## Cleaned, then rebuilt (poo cleaned these too soon for this user)".into());
        let mut by_rule: std::collections::BTreeMap<&str, (usize, u64, i64, Vec<&str>)> = Default::default();
        for b in &back {
            let e = by_rule.entry(b.rule.as_str()).or_insert((0, 0, i64::MAX, vec![]));
            e.0 += 1;
            e.1 += b.bytes_now;
            e.2 = e.2.min(b.back_after_secs);
            if !e.3.contains(&b.actor.as_str()) {
                e.3.push(b.actor.as_str());
            }
        }
        for (rule, (n, bytes_now, soonest, actors)) in &by_rule {
            push(&mut s, format!("- `{}`: {} back ({} now), the soonest {} after the clean, cleaned by {}", rule, crate::util::plural(*n as u64, "item"), bytes(*bytes_now), crate::util::span(*soonest), actors.join(", ")));
        }
        push(&mut s, "Each one cost the user a rebuild or redownload. Lengthen that rule's window (`poo rules set <rule> warm_days=N`), mark the project active, add the folder to `safety.check_first`, or narrow the schedule that cleaned it. `poo history --rebuilt` lists the paths.".into());
        push(&mut s, String::new());
    }

    push(&mut s, "## Current safety settings".into());
    let sc = &cfg.scan;
    let pace = serde_json::to_value(sc.pace).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    push(&mut s, format!("- Active now: used in the last {} min. Unused after {}d; idle after {}d with nobody there. Other checkouts idle after {}h; the {} newest checkouts per repo stay in use. Landed worktrees unused after {}h quiet; agent worktrees nobody has open idle after {}h. Pace {}.", sc.hot_minutes, sc.warm_days, sc.idle_days, sc.idle_hours, sc.keep_recent_checkouts, sc.landed_idle_hours, sc.worktree_idle_hours, pace));
    push(&mut s, format!("- Schedules and the low-disk guard clean up to `{}`; agents without asking up to `{}`.", cfg.safety.auto_tier().as_str(), cfg.agents.auto_clean_max_tier.as_str()));
    let list = |l: &[String]| if l.is_empty() { "none".to_string() } else { l.join(", ") };
    push(&mut s, format!("- safety.keep: {}. safety.check_first: {}. safety.disposable: {}.", list(&cfg.safety.keep), list(&cfg.safety.check_first), list(&cfg.safety.disposable)));
    let total = crate::fsutil::disk_info(&crate::util::home()).total;
    let sched: Vec<String> = cfg.schedule.iter().filter(|x| x.enabled).map(|x| format!("{} ({})", x.id, crate::schedule::describe(x, cfg.safety.auto_tier(), total).trim_end_matches('.'))).collect();
    push(&mut s, format!("- Schedules: {}. Mods of the user's own: {}.", if sched.is_empty() { "none".into() } else { sched.join(", ") }, {
        let own: Vec<&str> = cat.mods.iter().filter(|m| !m.builtin).map(|m| m.id.as_str()).collect();
        if own.is_empty() { "none".to_string() } else { own.join(", ") }
    }));
    push(&mut s, String::new());

    let unknown: Vec<_> = r.items.iter().filter(|i| i.bucket == "other").take(15).collect();
    if !unknown.is_empty() {
        push(&mut s, "## Folders poo cannot explain yet (candidates for new rules)".into());
        for i in unknown {
            push(&mut s, format!("- {} {} ({})", bytes(i.bytes), tilde(Path::new(&i.path)), i.id));
        }
        push(&mut s, String::new());
    }

    let mut hits: std::collections::HashMap<&str, u64> = Default::default();
    for i in &r.items {
        *hits.entry(i.rule.as_str()).or_default() += i.bytes;
    }
    s.push_str(&catalog_section(cat, Some(&hits)));
    push(&mut s, String::new());
    push(&mut s, format!("Mods loaded: {}", cat.mods.iter().map(|m| format!("{} ({} rules{})", m.id, m.rules, if m.enabled { "" } else { ", disabled" })).collect::<Vec<_>>().join(", ")));
    push(&mut s, String::new());

    push(&mut s, "## The balance to strike".into());
    push(&mut s, "Free as much as possible without getting in the user's way. Every clean of something they still use costs a rebuild, a redownload or a broken run, and that is worse than a few GB kept a little longer. So: keep whatever the user is working on (the projects, worktrees and stacks in flight this week, judged from git activity, open agents and what they tell you) out of reach of schedules and agents; let what is clearly finished, orphaned, landed or reproducible in seconds go early and on its own. Expensive rebuilds (Xcode DerivedData, Rust target, Docker images, models, simulator runtimes) deserve longer windows or check_first; cheap ones (package caches, logs, node_modules of parked projects) can be disposable. Change what the evidence shows: the rebuilt list above, `poo history`, the projects' activity, rather than everything at once.".into());
    push(&mut s, String::new());

    push(&mut s, "## What to decide with the user".into());
    for q in [
        "Dev roots: which folders hold their projects? Confirm or fix the detected roots (`poo roots add/rm`).",
        "Active work: which projects and worktrees are in flight right now? Mark them `active` so their builds stay warm (`poo projects set PATH active`).",
        "Dormant work: which projects are finished or parked? Mark them `stale` so their build output and dependencies count as cold.",
        "Precious folders: anything poo must never touch (generated data they cannot recreate, fixtures, large datasets, a model they fine-tuned)? `poo config add safety.keep <folder|glob|bucket:id|rule:id>`, or mark the whole project `protected`.",
        "Ask first: things that are reproducible but slow or annoying to get back (a big Docker image, a toolchain, a dataset download)? `poo config add safety.check_first ...`: only cleaned when the user picks them.",
        "Disposable: things they never mind losing (scratch folders, experiments, a monorepo's node_modules that installs in seconds)? `poo config add safety.disposable ...`: unused as soon as nothing is using them.",
        "How far routine cleanups go: `safety.auto_max_tier` (junk, cold, idle or warm; default idle, what nothing is using). The low-disk guard goes past it only on an almost full disk, as its own settings say (next question). Lower it if schedules cleaned things the user still wanted; raise it to warm only if they want routine cleanups to take in-use caches too.",
        "Low-disk guard, if they want one: how much room do their biggest builds need, and would they rather lose a build they still use or run out of space? `when_free_below` and `target_free` say when and how far it cleans what nothing uses; `clean_in_use_when_free_below` (default 5G, `never` to not) and `clean_in_use_until_free` (default 10G) when and how far it goes on to things in use; `notify_min_freed` how small a clean it tells them about. Show `poo schedule preview guard --if-free 4G` with your values.",
        "Worktree habits: do agents create worktrees per task? How soon after merging are those disposable? Tune `scan.worktree_idle_hours` (default 4, builds of agent worktrees nobody has open go idle) and `scan.landed_idle_hours` (default 1, after a merge). Squash and rebase merges count; `scan.pr_lookup` also asks GitHub through `gh`.",
        "Pace: one knob for all windows: `scan.pace = relaxed` (keep builds twice as long) or `eager` (half as long).",
        "Rebuild tolerance: how painful is a cold rebuild for their main stacks (Xcode, Rust, Node)? Raise warm_days for expensive stacks, lower it for cheap ones.",
        "Simulators and runtimes: which OS versions do they still test on?",
        "AI history: keep agent transcripts and editor chat history, or allow cleaning old ones?",
        "Autonomy: may you clean junk and cold items without asking each time (`agents.auto_clean_max_tier = cold`), also idle, only junk, or nothing?",
        "Concurrency: how many checkouts of the same repo do they actively build at once? Set `scan.keep_recent_checkouts` (default 2) and `scan.idle_hours` (default 6).",
        "Routine cleanups: offer `poo schedule add nightly` (clean what nothing uses at 03:30) and `poo schedule add guard` (free space automatically when below 10%). Only add one after the user says yes to that schedule.",
        "Agent hooks: offer `poo hooks install claude|codex|antigravity` (clean a worktree's build output when an agent finishes there). They edit the agent's own settings, so install only after the user says yes.",
        "Packs: are there stacks or apps they never want touched, or extra ones to turn on? `poo rules ls --hits` shows what matched; `poo rules disable --tag <t>` turns a pack off.",
        "Buckets: does the default grouping match how they think? Rename, merge, reorder or hide buckets.",
        "Unexplained and unmatched space: the folders above, `poo ls other` and `poo suggest` are space poo cannot act on yet. Also look at their own setup for what no rule names: custom build folders from their build scripts (Makefile, package.json scripts, CI config, .gitignore entries), per-project caches, tool homes in ~/, in-repo datasets and generated code. Write a mod for these in ~/.config/poo/mods/<user>/ so poo matches them, with the right cost, stacks and `running_apps`; with their OK, share the generic ones with `poo mods submit`.",
    ] {
        push(&mut s, format!("- {}", q));
    }
    push(&mut s, String::new());
    push(&mut s, "Infer what you can from memory, their repos, CLAUDE.md/AGENTS.md conventions (where builds go, how worktrees are named) and the data above. Ask the rest in one short message, together with your proposal, and wait for the answer before applying. Never change `agents.auto_clean_max_tier`, `safety.*`, the scan windows, roots, schedules or hooks without a yes; poo stops with exit 5 (or `needs_approval`) on changes that let it clean more until you pass `--yes` after the user agreed. Suggest structural fixes too, for example keeping each worktree's build outputs under one build/ folder, or Rust `[profile.dev] debug = \"line-tables-only\"`.".into());
    push(&mut s, String::new());

    push(&mut s, "## Commands to apply it".into());
    for c in [
        "poo roots add ~/work            poo roots rm ~/old",
        "poo projects set ~/dev/app active|stale|protected|auto",
        "poo rules set rust.target warm_days=7     poo rules set git.worktrees warm_days=3",
        "poo rules disable system.app-caches       poo rules enable system.sandbox-caches",
        "poo buckets set build --name \"Builds\" --order 5     poo buckets add work --name \"Work repos\" --color \"#FF9500\"",
        "poo rules set rust.target bucket=work    (move a rule to another bucket)",
        "poo config set agents.auto_clean_max_tier cold     poo config set safety.auto_max_tier idle",
        "poo config add safety.keep ~/dev/data-app/fixtures     poo config add safety.check_first bucket:models rule:docker.images",
        "poo config add safety.disposable '~/scratch/**' tag:logs     poo config rm safety.disposable '~/scratch/**'",
        "poo config set scan.hot_minutes 120     poo config unset scan.warm_days     poo config keys",
        "poo history --rebuilt   (what came back after a clean: windows too short there)",
        "poo suggest --write <user>     (draft rules for unmatched folders; fill every TODO, then poo mods validate)",
        "poo config set scan.keep_recent_checkouts 3     poo config set scan.idle_hours 4",
        "poo config set scan.pace eager     poo config set scan.worktree_idle_hours 8",
        "poo rules disable --tag games     poo rules enable --tag <pack>",
        "poo schedule add nightly          poo schedule add guard --when-free-below 15% --target-free 25%",
        "poo schedule show guard           poo schedule set guard clean_in_use_when_free_below=never notify_min_freed=1G     (keeps the rest)",
        "poo rules set junk.installers tier=by-use warm_days=14     (undo a built-in rule's fixed tier: go by use)",
        "poo mods new myteam     (then edit ~/.config/poo/mods/myteam/rules.toml; poo mods validate)",
        "poo scan                (rescan to see the effect)",
        "poo setup --done --by <agent name> --notes \"what you configured and why\"",
    ] {
        push(&mut s, format!("    {}", c));
    }
    push(&mut s, String::new());
    push(&mut s, "Finish by summarizing for the user what you configured, how much each plan frees now, and what you recommend cleaning first.".into());
    s
}
