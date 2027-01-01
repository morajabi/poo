//! The scanner: expands path rules, runs providers, walks dev roots and agent
//! worktree homes for artifacts and projects, then classifies everything.

mod containers;

use crate::catalog::{Catalog, Rule};
use crate::config::{state_dir, Config};
use crate::fsutil::{expand_glob, has_glob, names, read_entries, read_entries_lite, Entry, SizeCtx, Sized};
use crate::model::*;
use crate::procs::{self, Proc};
use crate::providers::{self, git, Raw};
use crate::util::{expand, home, now, tilde};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

mod offer;

pub(crate) const ORPHAN_TIP: &str =
    "Copy any work you need elsewhere before deleting this folder. With the repository missing, this may be the only copy.";

#[derive(Debug, Clone, serde::Serialize)]
pub struct Progress {
    pub phase: String,
    pub detail: String,
    pub files: u64,
    pub bytes: u64,
    pub items: usize,
    pub elapsed_ms: u64,
}

#[derive(Default)]
pub struct ScanOptions {
    /// Walk only these roots instead of the configured ones.
    pub roots: Option<Vec<PathBuf>>,
    /// Skip providers (simulators, docker, brew...) for a faster scan.
    pub no_providers: bool,
    /// Skip global path rules.
    pub roots_only: bool,
    /// Walk everything even when the index could update incrementally.
    pub full: bool,
    /// Nobody is waiting on this scan (`poo watch`): with `scan.low_priority` it runs at
    /// background priority and yields to the rest of the machine, several times slower while
    /// a build runs. A scan someone asked for (the CLI, the app, an agent's MCP call) keeps
    /// normal priority, and so does one that holds the clean lock (an agent hook).
    pub background: bool,
    pub on_progress: Option<Box<dyn Fn(&Progress) + Send + Sync>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FoundProject {
    pub path: PathBuf,
    pub kind: String,
    pub repo: Option<PathBuf>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub stacks: Vec<String>,
    pub last_activity: Option<i64>,
    pub agent: Option<String>,
    pub worktrees: Vec<git::WorktreeInfo>,
    #[serde(default)]
    pub git_dir: Option<PathBuf>,
    #[serde(default)]
    pub locked: bool,
}

impl FoundProject {
    /// Linked checkouts keep their branch, lock and activity in a different
    /// folder, often outside all watched roots. Ask Git for the actual HEAD
    /// (the file itself can be a placeholder in a reftable repository).
    fn read_gitfile(&mut self) {
        self.repo = None;
        self.branch = None;
        self.head = None;
        self.locked = false;
        self.git_dir = git::git_dir(&self.path);
        let Some(gd) = self.git_dir.as_deref().filter(|d| d.is_dir()) else {
            self.kind = "orphan".into();
            return;
        };
        if gd.components().any(|c| c.as_os_str() == "modules") && !gd.join("commondir").is_file() {
            self.kind = "submodule".into();
        } else {
            self.kind = "worktree".into();
            self.repo = std::fs::read_to_string(gd.join("commondir")).ok()
                .and_then(|c| git::resolve_common_dir(gd, &c))
                .and_then(|common| git::repo_for_common(&common));
            self.locked = gd.join("locked").try_exists().unwrap_or(true);
        }
        if let Some((head, branch)) = git::checkout_head(&self.path) {
            self.head = Some(head);
            self.branch = branch;
        }
    }
}

struct ProjCtx {
    path: PathBuf,
    ignored: HashSet<PathBuf>,
}

struct Walker<'a> {
    cat: &'a Catalog,
    rules: Vec<&'a Rule>,
    ignored_rule: Option<&'a Rule>,
    ctx: &'a SizeCtx,
    exclude: HashSet<PathBuf>,
    exclude_globs: globset::GlobSet,
    max_depth: usize,
    items: Mutex<Vec<Raw>>,
    projects: Mutex<Vec<FoundProject>>,
    known_worktrees: Mutex<HashSet<PathBuf>>,
    homes: Vec<(PathBuf, String)>,
    dirs: AtomicUsize,
    current: &'a Mutex<String>,
    /// Projects already in the index (incremental scans).
    known_projects: HashSet<PathBuf>,
}

const DATA_NAMES: &[&str] = &[
    "data", "db", "database", "databases", "storage", "uploads", "backups", "backup", "postgres",
    "pgdata", "mysql", "redis", "minio", "volumes", ".data", "secrets", "certs", "keys", "models",
];

impl<'a> Walker<'a> {
    fn excluded(&self, p: &Path) -> bool {
        self.exclude.contains(p) || self.exclude_globs.is_match(p)
    }

    fn discover_project(&self, dir: &Path, entries: &[Entry], names: &[String]) -> Option<Arc<ProjCtx>> {
        let dotgit = entries.iter().find(|e| e.name == ".git")?;
        let mut proj = FoundProject {
            path: dir.to_path_buf(),
            kind: "repo".into(),
            repo: None,
            branch: None,
            head: None,
            stacks: self.cat.stacks_for(names),
            last_activity: git::last_activity(dir),
            agent: git::agent_for_path(dir, &self.homes),
            worktrees: vec![],
            git_dir: None,
            locked: false,
        };
        if dotgit.is_dir {
            proj.worktrees = git::worktrees(dir);
            if let Some(main) = proj.worktrees.first() {
                proj.branch = main.branch.clone();
                proj.head = main.head.clone();
            }
            let mut known = self.known_worktrees.lock().unwrap();
            for w in proj.worktrees.iter().skip(1) {
                known.insert(w.path.clone());
            }
        } else {
            proj.read_gitfile();
        }
        let ignored = if self.ignored_rule.is_some() && proj.kind != "orphan" {
            git::ignored_dirs(dir).into_iter().collect()
        } else {
            HashSet::new()
        };
        self.projects.lock().unwrap().push(proj);
        Some(Arc::new(ProjCtx { path: dir.to_path_buf(), ignored }))
    }

    fn label(&self, path: &Path, proj: &Option<Arc<ProjCtx>>) -> String {
        if let Some(p) = proj {
            if let Ok(rel) = path.strip_prefix(&p.path) {
                let pname = p.path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                return format!("{}/{}", pname, rel.display());
            }
        }
        tilde(path)
    }

    /// Walks a directory. Returns bytes and newest mtime not explained by any item,
    /// so ignored folders can report only what no rule recognised.
    fn visit(&self, dir: &Path, entries: &[Entry], depth: usize, proj: Option<Arc<ProjCtx>>, dev: u64) -> (u64, i64) {
        if self.ctx.cancel.load(Ordering::Relaxed) {
            return (0, 0);
        }
        let n = self.dirs.fetch_add(1, Ordering::Relaxed);
        if n % 512 == 0 {
            *self.current.lock().unwrap_or_else(|e| e.into_inner()) = tilde(dir);
        }
        let entry_names = names(entries);
        let mut proj = proj;
        let mut is_worktree_root = false;
        if entry_names.iter().any(|n| n == ".git") {
            if let Some(p) = self.discover_project(dir, entries, &entry_names) {
                is_worktree_root = entries.iter().any(|e| e.name == ".git" && !e.is_dir);
                proj = Some(p);
            }
        } else if proj.is_none() {
            let stacks = self.cat.stacks_for(&entry_names);
            if !stacks.is_empty() {
                self.projects.lock().unwrap().push(FoundProject {
                    path: dir.to_path_buf(),
                    kind: "folder".into(),
                    repo: None,
                    branch: None,
                    head: None,
                    stacks,
                    last_activity: entries.iter().map(|e| e.mtime).max(),
                    agent: None,
                    worktrees: vec![],
                    git_dir: None,
                    locked: false,
                });
                proj = Some(Arc::new(ProjCtx { path: dir.to_path_buf(), ignored: HashSet::new() }));
            }
        }
        let mut own = 0u64;
        let mut newest = 0i64;
        let mut files = 0u64;
        for e in entries.iter().filter(|e| !e.is_dir || e.is_symlink) {
            own += e.alloc;
            newest = newest.max(e.mtime);
            files += 1;
        }
        self.ctx.bytes.fetch_add(own, Ordering::Relaxed);
        self.ctx.files.fetch_add(files, Ordering::Relaxed);

        let min_ignored = self.ignored_rule.and_then(|r| r.param_u64("min_bytes")).unwrap_or(50_000_000);
        let mut recurse = vec![];
        for e in entries {
            if !e.is_dir || e.is_symlink || e.dev != dev || e.name == ".git" || self.excluded(&e.path) {
                continue;
            }
            let child = read_entries_lite(&e.path);
            let child_names = names(&child);
            let nested_repo = child_names.iter().any(|n| n == ".git");
            let is_ignored = proj.as_ref().map_or(false, |p| p.ignored.contains(&e.path));
            let matched = if nested_repo {
                None
            } else {
                self.rules.iter().find(|r| {
                    (!r.ignored || is_ignored) && r.matches_artifact(&e.name, &e.path, &entry_names, &child_names)
                })
            };
            if let Some(rule) = matched {
                self.add_artifact(e, rule, &proj, dev);
                continue;
            }
            if depth < self.max_depth {
                let track = is_ignored && !nested_repo && self.ignored_rule.is_some();
                recurse.push((e, child, track));
            }
        }
        let results: Vec<(u64, i64)> = recurse
            .into_par_iter()
            .map(|(e, ents, track)| {
                let (b, n) = self.visit(&e.path, &ents, depth + 1, proj.clone(), dev);
                let b = b + e.alloc;
                let n = n.max(e.mtime);
                if track {
                    if b >= min_ignored {
                        let rule = self.ignored_rule.unwrap();
                        let mut raw = Raw {
                            path: e.path.clone(),
                            name: self.label(&e.path, &proj),
                            rule: rule.id.clone(),
                            sized: Some((Sized::of(b, 0, n), vec![])),
                            project: proj.as_ref().map(|p| p.path.clone()),
                            disjoint: true,
                            origin: "ignored".into(),
                            ..Default::default()
                        };
                        let lname = e.name.to_lowercase();
                        if DATA_NAMES.iter().any(|d| *d == lname) || lname.starts_with(".env") {
                            raw.tier = Some(Tier::Protected);
                            raw.reasons.push("name suggests it holds data".into());
                        } else {
                            raw.reasons.push("git-ignored, no rule explains it".into());
                        }
                        self.items.lock().unwrap().push(raw);
                    }
                    return (0, n);
                }
                (b, n)
            })
            .collect();
        for (b, n) in results {
            own += b;
            newest = newest.max(n);
        }
        if entry_names.iter().any(|n| n == ".git") {
            // Newest edit outside build output = when someone last worked here.
            if let Some(fp) = self.projects.lock().unwrap().iter_mut().rev().find(|p| p.path == dir) {
                fp.last_activity = Some(fp.last_activity.unwrap_or(0).max(newest));
            }
        }
        if is_worktree_root {
            // The worktree item accounts for its own bytes, and its edits are its own activity.
            return (0, 0);
        }
        (own, newest)
    }

    /// Incremental: look at one changed folder for new build folders or new checkouts,
    /// without descending into unchanged subtrees.
    fn visit_shallow(&self, dir: &Path, known: &HashSet<PathBuf>, proj: Option<Arc<ProjCtx>>) {
        let Some(dev) = crate::fsutil::dev_of(dir) else { return };
        let entries = read_entries_lite(dir);
        let entry_names = names(&entries);
        if entry_names.iter().any(|n| n == ".git") && !self.known_projects.contains(dir) {
            self.visit(dir, &entries, 0, None, dev);
            return;
        }
        for e in &entries {
            if !e.is_dir || e.is_symlink || e.dev != dev || e.name == ".git" || self.excluded(&e.path) || known.contains(&e.path) {
                continue;
            }
            let child = read_entries_lite(&e.path);
            let child_names = names(&child);
            if child_names.iter().any(|n| n == ".git") {
                if !self.known_projects.contains(&e.path) {
                    self.visit(&e.path, &child, 0, None, dev);
                }
                continue;
            }
            let is_ignored = proj.as_ref().map_or(false, |p| p.ignored.contains(&e.path));
            if let Some(rule) = self.rules.iter().find(|r| (!r.ignored || is_ignored) && r.matches_artifact(&e.name, &e.path, &entry_names, &child_names)) {
                self.add_artifact(e, rule, &proj, dev);
            }
        }
    }

    fn add_artifact(&self, entry: &Entry, rule: &Rule, proj: &Option<Arc<ProjCtx>>, dev: u64) {
        let depth = depth_of(rule);
        let entries = read_entries(&entry.path);
        let below = if depth > 0 {
            let rules = nested_rules(rule, &self.rules);
            artifacts_below(&entries, &rules, depth, dev)
        } else {
            vec![]
        };
        let below: Vec<_> = below
            .into_iter()
            .filter(|(p, _, _)| !self.excluded(p))
            .collect();
        let mut excluded = HashSet::new();
        for (path, child_rule, _) in below {
            if let Some(sized) = self.ctx.size_path(&path, &HashSet::new()) {
                excluded.insert(path.clone());
                self.items.lock().unwrap().push(Raw {
                    name: self.label(&path, proj),
                    path,
                    rule: child_rule.id.clone(),
                    sized: Some(sized),
                    project: proj.as_ref().map(|p| p.path.clone()),
                    origin: "walk".into(),
                    ..Default::default()
                });
            }
        }
        let (mut sized, children) = self.ctx.size_entries(&entries, dev, &excluded);
        sized.bytes += entry.alloc;
        sized.frees += entry.alloc;
        self.items.lock().unwrap().push(Raw {
            path: entry.path.clone(),
            name: self.label(&entry.path, proj),
            rule: rule.id.clone(),
            sized: Some((sized, children)),
            project: proj.as_ref().map(|p| p.path.clone()),
            disjoint: depth > 0,
            origin: "walk".into(),
            ..Default::default()
        });
    }

    fn walk_root(&self, root: &Path) {
        let Some(dev) = crate::fsutil::dev_of(root) else { return };
        let entries = read_entries_lite(root);
        self.visit(root, &entries, 0, None, dev);
    }
}

/// Paths sorted component-wise, so everything inside a folder sits right after it: "what is
/// nested in X" is a binary search instead of a pass over every known path.
pub(crate) struct PathIndex<'a> {
    sorted: Vec<(&'a Path, usize)>,
}

impl<'a> PathIndex<'a> {
    pub(crate) fn new(paths: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut sorted: Vec<(&'a Path, usize)> = paths.into_iter().enumerate().map(|(i, p)| (p, i)).collect();
        sorted.sort_unstable();
        PathIndex { sorted }
    }

    /// Input positions, in input order, of `p` itself and every path inside it.
    pub(crate) fn within(&self, p: &Path) -> Vec<usize> {
        let start = self.sorted.partition_point(|(q, _)| *q < p);
        let mut v: Vec<usize> = self.sorted[start..].iter().take_while(|(q, _)| q.starts_with(p)).map(|(_, i)| *i).collect();
        v.sort_unstable();
        v
    }

    /// Paths strictly inside `p`.
    pub(crate) fn below<'s>(&'s self, p: &'s Path) -> impl Iterator<Item = &'a Path> + 's {
        self.entries_below(p).map(|(q, _)| q)
    }

    fn entries_below<'s>(&'s self, p: &'s Path) -> impl Iterator<Item = (&'a Path, usize)> + 's {
        let start = self.sorted.partition_point(|(q, _)| *q <= p);
        self.sorted[start..].iter().copied().take_while(move |(q, _)| q.starts_with(p))
    }
}

fn dedupe_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort();
    roots.dedup();
    let mut out: Vec<PathBuf> = vec![];
    for r in roots {
        if !out.iter().any(|o| r.starts_with(o)) {
            out.push(r);
        }
    }
    out
}

fn sorted(set: HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = set.into_iter().collect();
    v.sort();
    v
}

/// Both the report and the index use only the largest children. Drop the
/// unused names before copying the scan into the index, including on refresh.
fn trim_breakdowns(rows: &mut [Raw]) {
    for row in rows {
        if let Some((_, children)) = &mut row.sized {
            children.truncate(providers::SHOWN_CHILDREN);
        }
    }
}

type Candidate<'a> = (PathBuf, &'a Rule, bool);

/// Expands every enabled path rule into candidate paths. Exact paths beat `each` children.
fn path_candidates(cat: &Catalog) -> Vec<Candidate<'_>> {
    let rules: Vec<_> = cat.enabled_rules().filter(|r| r.kind == RuleKind::Path).collect();
    let artifacts: Vec<_> = cat.enabled_rules().filter(|r| r.kind == RuleKind::Artifact && !r.ignored).collect();
    // Preserve catalog order, then hints, then nested matches for deduplication.
    let per_rule: Vec<_> = rules.par_iter().map(|rule| rule_candidates(rule, &artifacts)).collect();
    let mut found = vec![];
    let mut nested = vec![];
    for (paths, below) in per_rule {
        found.extend(paths);
        nested.extend(below);
    }
    // Output agents registered in the hint registry, wherever it is: the artifact rule that
    // recognises it, else the hint rule. Checkouts are never taken.
    if let Some(declared) = rule_with_provider(cat, "hints").into_iter().next() {
        for (p, _) in crate::hints::registry() {
            let children = names(&read_entries_lite(&p));
            if children.iter().any(|n| n == ".git") {
                continue;
            }
            let parent = p.parent().map(|d| names(&read_entries_lite(d))).unwrap_or_default();
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let rule = artifacts.iter().find(|a| a.matches_artifact(&name, &p, &parent, &children)).copied().unwrap_or(declared);
            found.push((p, rule, false));
        }
    }
    found.extend(nested);
    dedupe_candidates(found)
}

/// How deep `params.artifacts_below` may look: each level is a directory read per folder.
const MAX_ARTIFACTS_BELOW: u64 = 4;

fn nested_rules<'a>(parent: &Rule, artifacts: &[&'a Rule]) -> Vec<&'a Rule> {
    let allowed = parent.param_list("artifacts_below_rules");
    artifacts.iter().copied().filter(|r| !r.ignored && (allowed.is_empty() || allowed.contains(&r.id))).collect()
}

fn depth_of(r: &Rule) -> u64 { r.param_u64("artifacts_below").unwrap_or(0).min(MAX_ARTIFACTS_BELOW) }

/// Folders below an `each` child (whose entries are `entries`) that an artifact rule matches,
/// looking `depth` levels down. A match ends the descent; checkouts and other volumes are left
/// alone, as the walk of dev roots does.
fn artifacts_below<'a>(entries: &[Entry], rules: &[&'a Rule], depth: u64, dev: u64) -> Vec<(PathBuf, &'a Rule, bool)> {
    let mut out = vec![];
    if depth == 0 || rules.is_empty() || entries.iter().any(|e| e.name == ".git") {
        return out;
    }
    let here = names(entries);
    for e in entries {
        if !e.is_dir || e.is_symlink || e.dev != dev || e.name == ".git" {
            continue;
        }
        let child = read_entries_lite(&e.path);
        let child_names = names(&child);
        if child_names.iter().any(|n| n == ".git") {
            continue;
        }
        match rules.iter().find(|r| r.matches_artifact(&e.name, &e.path, &here, &child_names)) {
            Some(r) => out.push((e.path.clone(), *r, false)),
            None if depth > 1 => out.extend(artifacts_below(&child, rules, depth - 1, dev)),
            None => {}
        }
    }
    out
}

/// A child of an `each` rule can itself be build output or contain
/// separately matched artifacts. Recheck type and device before descending.
fn child_artifacts<'a>(
    child: &Entry, siblings: &[String], artifacts: &[&'a Rule], nested: &[&'a Rule], depth: u64,
) -> (Option<&'a Rule>, Vec<Candidate<'a>>) {
    let Some(md) = std::fs::symlink_metadata(&child.path).ok().filter(|m| m.is_dir()) else {
        return (None, vec![]);
    };
    let entries = read_entries_lite(&child.path);
    let here = names(&entries);
    if here.iter().any(|n| n == ".git") {
        return (None, vec![]);
    }
    if let Some(own) = artifacts.iter().find(|r| r.matches_artifact(&child.name, &child.path, siblings, &here)) {
        return (Some(*own), vec![]);
    }
    (None, artifacts_below(&entries, nested, depth, crate::fsutil::dev(&md)))
}

fn rule_candidates<'a>(rule: &'a Rule, artifacts: &[&'a Rule]) -> (Vec<Candidate<'a>>, Vec<Candidate<'a>>) {
    let mut found = vec![];
    let mut below = vec![];
    let depth = depth_of(rule);
    let inspect = rule.each && depth > 0 && !artifacts.is_empty();
    let nested = if inspect { nested_rules(rule, artifacts) } else { vec![] };
    {
        for p in &rule.paths {
            let pattern = expand(p);
            if isolated() && !pattern.starts_with(home()) {
                continue;
            }
            // The deepest fixed folder of the pattern must answer before poo reads below it.
            let fixed: PathBuf = pattern.components().take_while(|c| !has_glob(&c.as_os_str().to_string_lossy())).collect();
            let base = if has_glob(&pattern.to_string_lossy()) { fixed } else { fixed.parent().map(|p| p.to_path_buf()).unwrap_or(fixed) };
            let probe_at = base.ancestors().find(|a| a.is_dir()).map(|a| a.to_path_buf());
            if let Some(b) = probe_at {
                if b != home() && !crate::fsutil::answers(&b) {
                    continue;
                }
                if !has_glob(&pattern.to_string_lossy()) && pattern.is_dir() && !crate::fsutil::answers(&pattern) {
                    continue;
                }
            }
            let matches = if has_glob(&pattern.to_string_lossy()) {
                expand_glob(&pattern)
            } else if std::fs::symlink_metadata(&pattern).is_ok() {
                vec![pattern]
            } else {
                vec![]
            };
            for m in matches {
                if rule.each {
                    let entries = read_entries_lite(&m);
                    // Match against the complete sibling listing we just read, including
                    // names excluded from this rule. A temp folder can have 25k siblings.
                    let siblings = if inspect { names(&entries) } else { vec![] };
                    let matches: Vec<_> = entries.into_par_iter().filter_map(|e| {
                        if e.is_symlink || rule.exclude.matches(&e.name) || rule.path_excluded(&e.path) || e.name == ".DS_Store" {
                            return None;
                        }
                        if !e.is_dir {
                            if !rule.files {
                                return None;
                            }
                            if !rule.extensions.is_empty() {
                                let ext = Path::new(&e.name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
                                if !rule.extensions.iter().any(|x| x.eq_ignore_ascii_case(&ext)) {
                                    return None;
                                }
                            }
                        } else if inspect {
                            let (own, inner) = child_artifacts(&e, &siblings, artifacts, &nested, depth);
                            return Some(((e.path, own.unwrap_or(rule), true), inner));
                        }
                        Some(((e.path, rule, true), vec![]))
                    }).collect();
                    for (child, inner) in matches {
                        found.push(child);
                        below.extend(inner);
                    }
                } else {
                    let name = m.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    if rule.exclude.matches(&name) || rule.path_excluded(&m) {
                        continue;
                    }
                    found.push((m, rule, false));
                }
            }
        }
    }
    (found, below)
}

fn dedupe_candidates(found: Vec<Candidate<'_>>) -> Vec<Candidate<'_>> {
    // Same path claimed twice: an exact rule wins over a generic `each` expansion.
    let mut best: HashMap<&Path, usize> = HashMap::with_capacity(found.len());
    for (i, (p, _, each)) in found.iter().enumerate() {
        let j = best.entry(p).or_insert(i);
        if found[*j].2 && !each {
            *j = i;
        }
    }
    if best.len() == found.len() {
        return found;
    }
    let mut keep = vec![false; found.len()];
    for i in best.into_values() {
        keep[i] = true;
    }
    found.into_iter().zip(keep).filter_map(|(row, keep)| keep.then_some(row)).collect()
}

fn rule_with_provider<'a>(cat: &'a Catalog, provider: &str) -> Vec<&'a Rule> {
    // Isolated scans keep only the git providers, which look at the folders being walked.
    if isolated() && !matches!(provider, "git-ignored" | "git-worktrees" | "git-pack-garbage") {
        return vec![];
    }
    cat.enabled_rules()
        .filter(|r| r.kind == RuleKind::Provider && r.provider.as_deref() == Some(provider))
        .collect()
}

/// `POO_ISOLATED=1`, for tests: a scan runs no tools. Providers other than git find nothing,
/// and neither do path rules outside `$HOME`, so tests do not depend on (or wait for) what
/// the machine has installed. Configured roots and worktree homes are still walked. It only
/// narrows what a scan finds; nothing about cleaning changes, and its index is kept apart.
pub fn isolated() -> bool {
    std::env::var_os("POO_ISOLATED").is_some()
}

/// Threads a scan uses, first that is set: POO_SCAN_THREADS, `scan.threads`, RAYON_NUM_THREADS,
/// then half the logical cores. A walk over thousands of worktrees on every core starves the rest
/// of the machine. RAYON_NUM_THREADS comes after the config: it is shared by every rayon program,
/// so one set for another tool should not beat what the config file asks for.
pub fn scan_threads(cfg: &Config) -> usize {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    threads_for(env_count("POO_SCAN_THREADS"), cfg.scan.threads, env_count("RAYON_NUM_THREADS"), cores)
}

/// A positive whole number from the environment variable `name`.
fn env_count(name: &str) -> Option<usize> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0)
}

fn threads_for(poo_env: Option<usize>, configured: usize, rayon_env: Option<usize>, cores: usize) -> usize {
    poo_env.or((configured > 0).then_some(configured)).or(rayon_env).unwrap_or((cores / 2).max(1))
}

/// Runs `f` in a pool of `scan_threads` threads instead of the global one. A scan nobody waits
/// on (`ScanOptions::background`) runs its threads, and the commands it starts, at background
/// priority when `scan.low_priority` is on; the thread that asked keeps its own. A scan that
/// runs inside another one (a full walk after an incremental try) keeps the pool it is in.
fn in_scan_pool<T: Send>(cfg: &Config, opts: &ScanOptions, f: impl FnOnce() -> T + Send) -> T {
    if rayon::current_thread_index().is_some() {
        return f();
    }
    let low = opts.background && cfg.scan.low_priority;
    let _children = low.then(crate::util::BackgroundChildren::start);
    let built = rayon::ThreadPoolBuilder::new()
        .num_threads(scan_threads(cfg))
        .thread_name(|i| format!("poo-scan-{i}"))
        .start_handler(move |_| {
            if low {
                crate::util::lower_thread_priority();
            }
        })
        .build();
    match built {
        Ok(pool) => pool.install(f),
        Err(_) => f(),
    }
}

pub fn scan(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> Report {
    in_scan_pool(cfg, opts, || scan_walk(cfg, cat, opts))
}

fn scan_walk(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> Report {
    let started = Instant::now();
    let ctx = SizeCtx::recording(HashMap::new());
    let phase = Mutex::new(String::from("starting"));
    let current = Mutex::new(String::new());
    let item_count = AtomicUsize::new(0);
    let mut warnings: Vec<String> = cat.errors.iter().map(|e| format!("mod error: {}", e)).collect();
    warnings.extend(access_warnings(cat));

    let (cfg_roots, detected) = cfg.effective_roots();
    let mut roots: Vec<PathBuf> = opts.roots.clone().unwrap_or(cfg_roots);
    if opts.roots.is_none() {
        if detected {
            warnings.push(cfg.detected_roots_note());
        }
        roots.extend(cat.roots.iter().map(|r| expand(r)).filter(|p| p.is_dir()));
    }
    let homes: Vec<(PathBuf, String)> = cat
        .worktree_homes
        .iter()
        .map(|h| (expand(&h.path), h.agent.clone()))
        .filter(|(p, _)| p.is_dir())
        .collect();
    if opts.roots.is_none() {
        roots.extend(homes.iter().map(|(p, _)| p.clone()));
    }
    let roots: Vec<PathBuf> = dedupe_roots(
        roots.into_iter().filter_map(|r| crate::util::canonicalize(&r).ok()).collect(),
    );

    let procs_list: Vec<Proc> = procs::list();
    // Journal position before walking: changes during the walk replay next time.
    let journal = crate::fsevents::data_journal();
    let event_id = crate::fsevents::current_id();

    let report_progress = || {
        if let Some(cb) = &opts.on_progress {
            // Read under the locks, call outside them: a callback that panics (stderr closed
            // by a reader that went away) must not poison the locks the walk still needs.
            let p = Progress {
                phase: phase.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                detail: current.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                files: ctx.files.load(Ordering::Relaxed),
                bytes: ctx.bytes.load(Ordering::Relaxed),
                items: item_count.load(Ordering::Relaxed),
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
            cb(&p);
        }
    };

    let mut raws: Vec<Raw> = vec![];
    let mut found_projects: Vec<FoundProject> = vec![];
    let mut index = None;

    std::thread::scope(|scope| {
        // Dropping the sender wakes the ticker immediately, including on
        // unwind. Small walks should not have to wait for the next tick.
        let _ticker = opts.on_progress.as_ref().map(|_| {
            let (stop, rx) = std::sync::mpsc::channel::<()>();
            let tick = &report_progress;
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(std::time::Duration::from_millis(250)) {
                    tick();
                }
            });
            stop
        });

        // Phase A: cheap discovery so roots never double count global items.
        *phase.lock().unwrap_or_else(|e| e.into_inner()) = "discovering".into();
        // simctl takes a while to answer: ask it while path rules expand.
        let simctl = scope.spawn(|| {
            if opts.no_providers || rule_with_provider(cat, "simulator-devices").is_empty() {
                None
            } else {
                providers::simctl_devices()
            }
        });
        let (candidates, leftovers) = rayon::join(
            || if opts.roots_only { vec![] } else { path_candidates(cat) },
            || if opts.no_providers { vec![] } else { app_leftover_items(cat) },
        );
        trace(&started, "path candidates");
        let devices_json = simctl.join().unwrap_or(None);
        trace(&started, "simctl devices");
        let mut provider_items: Vec<Raw> = vec![];
        if !opts.no_providers {
            provider_items.extend(cheap_providers(cat, devices_json.as_ref()));
        }
        provider_items.extend(leftovers);
        trace(&started, "cheap providers");
        // A provider item is more specific than a generic path rule for the same folder.
        let provider_paths: HashSet<PathBuf> = provider_items.iter().filter(|r| !r.is_virtual).map(|r| r.path.clone()).collect();
        let candidates: Vec<_> = candidates.into_iter().filter(|(p, _, _)| !provider_paths.contains(p)).collect();
        let mut claimed: HashSet<PathBuf> = candidates.iter().map(|(p, _, _)| p.clone()).collect();
        claimed.extend(provider_paths.iter().cloned());

        // Exclusions for root walks.
        let mut exclude: HashSet<PathBuf> = claimed.clone();
        exclude.insert(home().join("Library"));
        exclude.insert(home().join(".Trash"));
        // OrbStack mounts container and VM filesystems here: slow to walk, and their space is
        // already counted in its disk image.
        exclude.insert(home().join("OrbStack"));
        let mut gb = globset::GlobSetBuilder::new();
        for x in &cfg.scan.exclude {
            if let Ok(g) = globset::Glob::new(&expand(x).to_string_lossy()) {
                gb.add(g);
            }
        }
        let walker = Walker {
            cat,
            rules: cat.enabled_rules().filter(|r| r.kind == RuleKind::Artifact).collect(),
            ignored_rule: rule_with_provider(cat, "git-ignored").into_iter().next(),
            ctx: &ctx,
            exclude,
            exclude_globs: gb.build().unwrap_or_else(|_| globset::GlobSet::empty()),
            max_depth: cfg.scan.max_depth,
            items: Mutex::new(vec![]),
            projects: Mutex::new(vec![]),
            known_worktrees: Mutex::new(HashSet::new()),
            homes: homes.clone(),
            dirs: AtomicUsize::new(0),
            current: &current,
            known_projects: HashSet::new(),
        };

        *phase.lock().unwrap_or_else(|e| e.into_inner()) = "scanning".into();
        let brew_sig = if opts.no_providers { String::new() } else { brew_signature() };
        let slow_run = start_slow(cat, Devices::Known(devices_json.clone()), !opts.no_providers, false, false);

        // Size global candidates and provider dirs while roots are walked.
        let (_, sized_globals) = rayon::join(
            || {
                roots.par_iter().for_each(|r| walker.walk_root(r));
                trace(&started, "roots walked");
            },
            || {
                let all_paths = PathIndex::new(claimed.iter().map(|p| p.as_path()));
                let mut globals: Vec<Raw> = candidates
                    .par_iter()
                    .filter_map(|(path, rule, _)| {
                        let excl: HashSet<PathBuf> = all_paths.below(path).map(|p| p.to_path_buf()).collect();
                        let (s, children) = ctx.size_path(path, &excl)?;
                        item_count.fetch_add(1, Ordering::Relaxed);
                        Some(Raw {
                            path: path.clone(),
                            name: path_label(path, rule),
                            rule: rule.id.clone(),
                            sized: Some((s, children)),
                            sized_without: sorted(excl),
                            disjoint: true,
                            origin: "global".into(),
                            ..Default::default()
                        })
                    })
                    .collect();
                let sized_providers: Vec<Raw> = provider_items
                    .into_par_iter()
                    .map(|mut r| {
                        if r.sized.is_none() && !r.is_virtual {
                            r.sized = ctx.size_path(&r.path, &HashSet::new());
                        }
                        r
                    })
                    .collect();
                globals.extend(sized_providers);
                trace(&started, "globals sized");
                globals
            },
        );

        trace(&started, "walk + globals");
        // Worktrees outside every root (agents put them anywhere): walk them too.
        let walked: Vec<PathBuf> = roots.clone();
        let extra: Vec<PathBuf> = walker
            .known_worktrees
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.is_dir() && !walked.iter().any(|r| w.starts_with(r)))
            .cloned()
            .collect();
        if !extra.is_empty() {
            *phase.lock().unwrap_or_else(|e| e.into_inner()) = "scanning worktrees".into();
            dedupe_roots(extra).par_iter().for_each(|r| walker.walk_root(r));
        }

        trace(&started, "extra worktrees");
        let slow = slow_run.collect(&started, || load_index().map(|i| i.raws).unwrap_or_default());
        trace(&started, "slow providers joined");
        warnings.extend(slow.warnings);
        let brew_sig = if slow.brew_answered { brew_sig } else { String::new() };
        raws = walker.items.into_inner().unwrap();
        raws.extend(sized_globals);
        // Exec items may come without a size: measure them, as incremental refreshes do.
        raws.extend(slow.raws.into_par_iter().map(|mut r| {
            if r.sized.is_none() && !r.is_virtual {
                r.sized = ctx.size_path(&r.path, &HashSet::new());
            }
            r
        }).collect::<Vec<_>>());
        found_projects = walker.projects.into_inner().unwrap();

        add_declared_outputs(cat, &found_projects, &mut raws, &ctx, &HashMap::new());
        // Whole worktrees.
        *phase.lock().unwrap_or_else(|e| e.into_inner()) = "checking worktrees".into();
        let worktree_rule = rule_with_provider(cat, "git-worktrees").into_iter().next();
        let refs = if worktree_rule.is_some() && opts.roots.is_none() {
            worktree_refs(&found_projects)
        } else {
            HashMap::new()
        };
        let next_pr_check = worktree_rule.and_then(|rule| {
            let (wts, next) = worktree_items(rule, cat, &found_projects, &raws, &ctx, cfg);
            raws.extend(wts);
            next
        });
        trace(&started, "worktree items");
        trim_breakdowns(&mut raws);
        // Save what this scan saw, so the next one only re-measures what changed.
        if opts.roots.is_none() && !opts.no_providers && !opts.roots_only {
            let parts = fingerprint_parts(cfg, cat, &roots);
            index = Some(Index {
                version: INDEX_VERSION,
                containers: containers::Checks::default(),
                fingerprint: fingerprint_of(&parts),
                parts,
                gated_on: gated_on(cat),
                full_reason: FULL_REASON.lock().unwrap().take().unwrap_or_else(|| "full scan asked for".into()),
                brew_sig,
                journal,
                event_id,
                full_at: now(),
                updated_at: now(),
                roots: roots.clone(),
                worktree_refs: refs,
                next_pr_check,
                raws: raws.clone(),
                projects: found_projects.clone(),
                slow_at: now(),
                dirs: std::mem::take(&mut *ctx.big.lock().unwrap()),
            });
        }
    });

    *phase.lock().unwrap_or_else(|e| e.into_inner()) = "classifying".into();
    warnings.extend(blocked_warnings());
    let mut checks = containers::Checks::default();
    let dirs = index.as_ref().map_or(&[][..], |idx| idx.dirs.as_slice());
    let mut report = build_report(cfg, cat, raws, found_projects, &procs_list, roots, warnings, started, opts, &mut checks, dirs);
    trace(&started, "report built");
    // The final list of excluded child items is only known at report time.
    // Save checks atomically with the journal position from before the walk.
    if let Some(mut index) = index {
        index.containers = checks;
        save_index(&index);
        trace(&started, "index saved");
    }
    report.duration_ms = started.elapsed().as_millis() as u64;
    report_progress();
    report
}

fn path_label(path: &Path, rule: &Rule) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if rule.each {
        name
    } else {
        tilde(path)
    }
}

/// Untracked build output that checkout hints declare (`outputs` in the git dir's poo.json),
/// checked before poo believes it. An item poo already has at that path keeps its rule, except
/// an unexplained git-ignored folder, which the declaration explains. Sizes of declared items
/// from the last scan are reused (`old`); changed ones were re-measured before this.
fn add_declared_outputs(cat: &Catalog, projects: &[FoundProject], raws: &mut Vec<Raw>, ctx: &SizeCtx, old: &HashMap<PathBuf, Raw>) {
    let Some(declared) = rule_with_provider(cat, "hints").into_iter().next() else { return };
    let found: Vec<(crate::hints::Output, &FoundProject)> = projects
        .par_iter()
        .filter(|p| p.kind == "repo" || p.kind == "worktree")
        .flat_map_iter(|p| {
            let outs = crate::hints::checkout_hint(&p.path).map(|h| h.outputs).unwrap_or_default();
            outs.into_iter().filter(|o| crate::hints::verify_output(&p.path, o).is_ok()).map(move |o| (o, p)).collect::<Vec<_>>()
        })
        .collect();
    if found.is_empty() {
        return;
    }
    let at: HashMap<PathBuf, (String, bool)> = raws
        .iter()
        .filter(|r| !r.is_virtual)
        .map(|r| (r.path.clone(), (r.origin.clone(), r.action == Some(ActionKind::WorktreeRemove))))
        .collect();
    let mut replace: HashSet<PathBuf> = HashSet::new();
    let mut take: Vec<(crate::hints::Output, &FoundProject)> = vec![];
    for (o, p) in found {
        match at.get(&o.path) {
            Some((origin, _)) if origin == "ignored" => {
                replace.insert(o.path.clone());
            }
            Some(_) => continue,
            None => {}
        }
        // Already counted in a folder around it (other than its checkout).
        if o.path.ancestors().skip(1).any(|a| at.get(a).map_or(false, |(_, wt)| !wt)) || take.iter().any(|(t, _)| t.path == o.path) {
            continue;
        }
        take.push((o, p));
    }
    raws.retain(|r| !(r.origin == "ignored" && replace.contains(&r.path)));
    let artifacts: Vec<&Rule> = cat.enabled_rules().filter(|r| r.kind == RuleKind::Artifact && !r.ignored).collect();
    let mut all: Vec<&Path> = raws.iter().filter(|r| !r.is_virtual).map(|r| r.path.as_path()).collect();
    all.extend(take.iter().map(|(o, _)| o.path.as_path()));
    let index = PathIndex::new(all);
    let items: Vec<Raw> = take
        .par_iter()
        .filter_map(|(o, p)| {
            let sized = match old.get(&o.path).and_then(|r| r.sized.clone()) {
                Some(s) => s,
                None => {
                    let below: HashSet<PathBuf> = index.below(&o.path).map(Path::to_path_buf).collect();
                    ctx.size_path(&o.path, &below)?
                }
            };
            let name = o.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let parent = o.path.parent().map(|d| names(&read_entries_lite(d))).unwrap_or_default();
            let children = names(&read_entries_lite(&o.path));
            let rule = artifacts.iter().find(|a| a.matches_artifact(&name, &o.path, &parent, &children)).copied().unwrap_or(declared);
            let pname = p.path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let rel = o.path.strip_prefix(&p.path).unwrap_or(&o.path).display().to_string();
            Some(Raw {
                path: o.path.clone(),
                name: format!("{}/{}", pname, rel),
                rule: rule.id.clone(),
                sized: Some(sized),
                project: Some(p.path.clone()),
                disjoint: true,
                origin: "hint".into(),
                ..Default::default()
            })
        })
        .collect();
    raws.extend(items);
}

/// The main checkout can be outside the scan roots. Its refs and remotes
/// determine where linked branches landed. Never record the URLs themselves.
fn worktree_refs(projects: &[FoundProject]) -> HashMap<PathBuf, String> {
    projects.iter().filter(|p| p.kind == "worktree")
        .filter_map(|p| p.repo.as_deref()).collect::<HashSet<_>>()
        .into_par_iter()
        .filter_map(|repo| {
            let refs = git::git(repo, &["for-each-ref", "--format=%(refname) %(objectname) %(symref) %(upstream)", "refs/heads", "refs/remotes"], 10)?;
            let bare_head = crate::hints::is_git_dir(repo).then(|| git::current_branch(repo)).flatten().unwrap_or_default();
            let remotes = git::git(repo, &["remote", "-v"], 5)?;
            Some((repo.to_owned(), crate::util::short_hash(&format!("{refs}\n{remotes}\n{bare_head}"))))
        }).collect()
}

fn worktree_items(rule: &Rule, cat: &Catalog, projects: &[FoundProject], raws: &[Raw], ctx: &SizeCtx, cfg: &Config) -> (Vec<Raw>, Option<i64>) {
    let prs = providers::prs::PrCache::load(cfg.scan.pr_lookup);
    let items = worktree_items_with(rule, cat, projects, raws, ctx, cfg, &prs);
    prs.save();
    (items, prs.next_check())
}

fn worktree_items_with(rule: &Rule, cat: &Catalog, projects: &[FoundProject], raws: &[Raw], ctx: &SizeCtx, cfg: &Config, prs: &providers::prs::PrCache) -> Vec<Raw> {
    let defaults: RepoDefaults = Mutex::new(HashMap::new());
    let real: Vec<&Raw> = raws.iter().filter(|r| !r.is_virtual && r.origin != "worktree").collect();
    let real_index = PathIndex::new(real.iter().map(|r| r.path.as_path()));
    let explainer = crate::ignored::Explainer::new(cat);
    projects
        .par_iter()
        .filter(|p| p.kind == "worktree" || p.kind == "orphan")
        .filter_map(|p| {
            let nested: Vec<&Raw> = real_index.within(&p.path).into_iter().map(|i| real[i]).collect();
            let exclude: HashSet<PathBuf> = nested.iter().map(|r| r.path.clone()).collect();
            let nested_bytes: u64 = nested.iter().map(|r| r.sized.as_ref().map_or(0, |s| s.0.bytes)).sum();
            // Never skip an unexplained ignored folder. Even with ignored-data backups
            // off, an independent checkout inside it needs its own protection.
            let mut artifacts: Vec<PathBuf> = nested.iter()
                .filter(|r| cat.rule(&r.rule).is_some_and(|rule| {
                    (crate::ignored::Explainer::can_skip(rule)
                        && (!rule.id.starts_with("hint.") || crate::hints::deletable(&r.path).is_ok()))
                        || (r.origin == "hint" && rule.provider.as_deref() == Some("hints"))
                }))
                .map(|r| r.path.clone()).collect();
            // The order in which parallel walks finish must not change the
            // worktree's recorded list of build outputs.
            artifacts.sort_unstable();
            // git status and ls-files walk the checkout too: ask git while measuring it.
            let (sized, git) = rayon::join(|| ctx.size_path(&p.path, &exclude), || worktree_git(p, &explainer, &defaults, &artifacts, cfg, prs));
            let (s, children) = sized?;
            let pname = p.path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let repo_name = p.repo.as_ref().and_then(|r| r.file_name()).map(|s| s.to_string_lossy().to_string());
            // ~/.codex/worktrees/<task>/<repo>: the task folder is the useful name.
            let label = if repo_name.as_deref() == Some(pname.as_str()) {
                let parent = p.path.parent().and_then(|x| x.file_name()).map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                format!("{}/{}", parent, pname)
            } else {
                pname.clone()
            };
            let mut raw = Raw {
                path: p.path.clone(),
                name: label,
                rule: rule.id.clone(),
                origin: "worktree".into(),
                sized: Some((s, children)),
                last_used: p.last_activity,
                project: Some(p.path.clone()),
                repo: p.repo.clone(),
                agent: p.agent.clone(),
                nested_bytes,
                action: Some(ActionKind::WorktreeRemove),
                ..Default::default()
            };
            if nested.iter().any(|r| cat.rule(&r.rule).and_then(|r| r.provider.as_deref()) == Some("go-module-cache")) {
                raw.tier = Some(Tier::Review);
                raw.reasons.push("removing this worktree also removes its private module cache, which can hold edited source".into());
            }
            if let Some(b) = &p.branch {
                raw.meta.insert("branch".into(), Value::String(b.clone()));
            }
            if p.kind == "orphan" {
                raw.tier = Some(Tier::Review);
                raw.action = Some(ActionKind::Delete);
                raw.reasons.push("its repository is gone (broken .git link); check for work before deleting".into());
                return Some(raw);
            }
            if p.repo.is_none() {
                raw.tier = Some(Tier::Review);
                raw.reasons.push("could not find its repository".into());
                return Some(raw);
            }
            let WorktreeGit { default, destination, landed, config_files, data, dirty, reachable, nested } = git.unwrap_or_default();
            let merged = landed.as_ref().map_or(false, |l| l.complete());
            raw.meta.insert("merged".into(), Value::Bool(merged));
            if let Some(head) = &p.head {
                raw.meta.insert("checkout_head".into(), Value::String(head.clone()));
            }
            if let Some(l) = &landed {
                raw.meta.insert("landed_by".into(), Value::String(l.tag().into()));
                if let git::Landed::Pr { number, .. } = l {
                    raw.meta.insert("pr".into(), Value::from(*number));
                }
            }
            if let Some(d) = &default {
                raw.meta.insert("default_branch".into(), Value::String(d.trim_start_matches("origin/").to_string()));
            }
            if p.locked {
                raw.tier = Some(Tier::Protected);
                raw.reasons.push("worktree is locked".into());
                raw.risks.push(Risk::new("locked", RiskLevel::Danger, "git worktree is locked. Removing it also removes the lock"));
            }
            if let Some(n) = config_files {
                raw.meta.insert("config_files".into(), Value::from(n));
            }
            // Ignored data no rule explains: backed up first when it fits (backup.ignored_data),
            // otherwise it keeps the worktree out of every automatic clean. Off, only named.
            if let Some(d) = data.as_ref().filter(|d| !d.is_empty()) {
                raw.meta.insert(
                    "ignored_data".into(),
                    serde_json::json!({"bytes": d.bytes, "over": d.over, "roots": d.roots, "unreadable": d.unreadable, "measured": d.measured}),
                );
                if let Some(e) = d.refusal(&cfg.backup) {
                    raw.tier.get_or_insert(Tier::Review);
                    raw.reasons.push(e.clone());
                    raw.risks.push(Risk::new("ignored-data", RiskLevel::Danger, format!("{}; removing the worktree erases them", e)));
                }
            }
            raw.meta.insert(
                "artifacts".into(),
                Value::Array(artifacts.iter().map(|a| Value::String(a.to_string_lossy().to_string())).collect()),
            );
            match dirty {
                Some(d) if d.is_dirty() => {
                    raw.tier.get_or_insert(Tier::Review);
                    raw.reasons.push(format!("uncommitted work: {}", d.summary()));
                    raw.meta.insert("dirty".into(), Value::Bool(true));
                    let (level, effect) = if cfg.backup.stash_dirty {
                        (RiskLevel::Force, "poo stashes it (git stash -u) before removing, so it stays recoverable from `git stash list`")
                    } else {
                        (RiskLevel::Danger, "removal discards it because backup.stash_dirty is off")
                    };
                    raw.risks.push(Risk::new("dirty", level, format!("{}; {effect}", d.summary())));
                }
                None => {
                    raw.tier = Some(Tier::Review);
                    raw.reasons.push("could not read git status".into());
                    raw.risks.push(Risk::new("unknown-status", RiskLevel::Danger, "git status failed for this worktree"));
                }
                _ => {
                    raw.meta.insert("dirty".into(), Value::Bool(false));
                }
            }
            // Checkouts inside it go with it, and poo cannot stash or rescue their work.
            match nested {
                Some(Ok(contents)) => {
                    for (tag, reason) in contents.ignored_risks() {
                        raw.tier.get_or_insert(Tier::Review);
                        raw.reasons.push(reason.into());
                        raw.risks.push(Risk::new(tag, RiskLevel::Force, reason));
                    }
                    for n in contents.checkouts.iter().filter(|n| n.loses.is_some()) {
                        raw.tier.get_or_insert(Tier::Review);
                        raw.reasons.push(format!("holds {}", n.describe()));
                        raw.risks.push(Risk::new("nested-checkout", RiskLevel::Danger, format!("contains {}; removing the worktree erases it", n.describe())));
                    }
                }
                Some(Err(e)) => {
                    raw.tier.get_or_insert(Tier::Review);
                    raw.reasons.push(format!("could not check for checkouts inside it: {}", e));
                    raw.risks.push(Risk::new("nested-checkout", RiskLevel::Danger, format!("could not check for checkouts inside it ({})", e)));
                }
                None => {}
            }
            let default_name = default.as_deref().unwrap_or_default().trim_start_matches("origin/");
            let target = destination.as_deref().unwrap_or(default_name);
            if let Some(target) = &destination {
                raw.meta.insert("landed_in".into(), Value::String(target.clone()));
            }
            if merged {
                raw.reasons.push(landed.as_ref().map(|l| l.describe(target)).unwrap_or_default());
            } else if p.branch.is_some() {
                if let Some(l) = &landed {
                    raw.reasons.push(l.describe(target));
                }
                raw.reasons.push("its branch stays after removal, so no commits are lost".into());
                raw.risks.push(Risk::new("unmerged", RiskLevel::Standard, "branch not merged yet; it is kept"));
            } else if reachable {
                raw.reasons.push("detached at a commit a branch already has".into());
            } else {
                raw.tier = Some(Tier::Review);
                raw.reasons.push("detached commits are not on any branch".into());
                raw.risks.push(Risk::new("unreachable-commits", RiskLevel::Danger, "detached commits on no branch would be lost (dangling until git gc); poo saves them on a poo/<name> branch first when backup.rescue_branches is on"));
            }
            Some(raw)
        })
        .collect()
}

/// What git says about a linked worktree.
#[derive(Default)]
struct WorktreeGit {
    default: Option<String>,
    destination: Option<String>,
    landed: Option<git::Landed>,
    config_files: Option<usize>,
    /// Ignored data no rule explains (None: git could not list what it ignores).
    data: Option<crate::ignored::IgnoredData>,
    dirty: Option<git::DirtyState>,
    reachable: bool,
    /// Checkouts inside it (None: not looked, Err: too much to look through).
    nested: Option<Result<git::WorktreeContents, String>>,
}

/// None for orphans and worktrees whose repository is unknown (git has nothing to say).
/// Per repository: its default branch and the refs of it that exist, asked once per scan.
/// The map's lock is only held to find a repository's cell; git runs outside it.
type RepoDefaults = Mutex<HashMap<PathBuf, Arc<OnceLock<Option<(String, Vec<String>)>>>>>;

fn worktree_git(p: &FoundProject, explainer: &crate::ignored::Explainer, defaults: &RepoDefaults, artifacts: &[PathBuf], cfg: &Config, prs: &providers::prs::PrCache) -> Option<WorktreeGit> {
    if p.kind == "orphan" {
        return None;
    }
    let repo = p.repo.clone()?;
    let cell = defaults.lock().unwrap().entry(repo.clone()).or_default().clone();
    let resolved = cell.get_or_init(|| git::default_branch(&repo).map(|d| (d.clone(), git::default_targets(&repo, &d))));
    let default = resolved.as_ref().map(|(d, _)| d.clone());
    // Never use the main checkout's HEAD if we could not read this one's.
    let head_ref = p.head.as_deref().filter(|h| git::valid_oid(h));
    let targets = resolved.as_ref().map(|(_, targets)| targets.as_slice()).unwrap_or_default();
    let (landed, destination) = head_ref
        .map(|head| prs.landed(&repo, head, default.as_deref(), targets, p.branch.as_deref()))
        .unwrap_or_default();
    let merged = landed.as_ref().map_or(false, |l| l.complete());
    let b = &cfg.backup;
    // Same count the clean makes. Only walked when backup.ignored_data needs the size;
    // otherwise the data is only named, for the note on what removal erases.
    let ((listing, nested), dirty) = rayon::join(
        || {
            let listing = git::ignored_listing(&p.path);
            let nested = listing.as_deref().ok_or_else(|| "could not list ignored files".to_string())
                .and_then(|l| git::worktree_contents(&p.path, artifacts, l));
            (listing, nested)
        },
        || git::dirty_state(&p.path, artifacts),
    );
    let counted = listing.as_deref().and_then(|l| {
        crate::ignored::worktree(&p.path, l, b, b.ignored_data, &|d| explainer.after_inspection(d, nested.as_ref().ok())).ok()
    });
    let config_files = counted.as_ref().filter(|_| b.config_files).map(|(small, _)| small.len());
    let data = counted.map(|(_, d)| d);
    // Only asked when it decides something: not merged and not on a branch.
    let reachable = !merged && p.branch.is_none() && head_ref.is_some_and(|head| git::reachable(&repo, head));
    Some(WorktreeGit { default, destination, landed, config_files, data, dirty, reachable, nested: Some(nested) })
}

/// What poo knows about the checkout an item belongs to.
#[derive(Default)]
struct CheckoutInfo<'a> {
    last_activity: Option<i64>,
    policy: ProjectPolicy,
    /// 0 = most recently used checkout of its repo.
    rank: Option<usize>,
    siblings: usize,
    repo_name: String,
    /// How the checkout's work landed, and whether leftover edits or commits remain.
    landed: Option<(String, bool)>,
    /// A linked worktree an agent made (one task per worktree).
    agent_worktree: Option<String>,
    presence: Vec<String>,
    /// Build tools running in this checkout (its innermost one).
    builds: Vec<&'a Proc>,
    path: PathBuf,
    /// Who says the task here is done (its checkout hint, not contradicted by later work).
    done: Option<String>,
}

impl Default for ProjectPolicy {
    fn default() -> Self {
        ProjectPolicy::Auto
    }
}

/// Where a hint came from, as a reason says it.
fn hint_source(h: &crate::hints::ArtifactHint) -> &'static str {
    match h.source.as_str() {
        "registry" => "its entry in poo's hint registry",
        "checkout" => "its checkout's poo.json",
        _ => "its .poo.json",
    }
}

/// What a folder's hint changes before classifying: cost only upwards, review when it asks to
/// be kept, and the owner (orphaned once gone, otherwise its checkout).
fn apply_hint(raw: &mut Raw, h: crate::hints::ArtifactHint, rule_cost: Cost) {
    raw.meta.insert("hint".into(), serde_json::to_value(&h).unwrap_or_default());
    let rank = |c: Cost| match c {
        Cost::None => 0,
        Cost::Rebuild => 1,
        Cost::Redownload => 2,
        Cost::Data => 3,
    };
    if let Some(c) = h.cost.filter(|c| rank(*c) > rank(raw.cost.unwrap_or(rule_cost))) {
        raw.cost = Some(c);
    }
    // Data is kept, and asking to keep it too never makes it less kept.
    if raw.cost == Some(Cost::Data) && raw.tier.map_or(true, |t| t.rank() < Tier::Protected.rank()) {
        raw.tier = Some(Tier::Protected);
        raw.reasons.push(format!("{} says it holds data, not a cache", hint_source(&h)));
        raw.risks.push(Risk::new("data", RiskLevel::Danger, "real data that poo cannot recreate"));
    } else if h.keep && raw.tier.map_or(true, |t| t.rank() < Tier::Review.rank()) {
        raw.tier = Some(Tier::Review);
        raw.reasons.push(format!("{} asks to keep it", hint_source(&h)));
    }
    if let Some(owner) = &h.owner {
        if providers::gone(owner) {
            if h.delete_with_owner {
                raw.orphan = true;
                raw.reasons.push(format!("its owner {} no longer exists ({})", tilde(owner), hint_source(&h).trim_start_matches("its ")));
            }
        } else if raw.project.is_none() {
            raw.project = Some(owner.clone());
        }
    }
    raw.hint = Some(h);
}

/// A checkout hint on the worktree item itself: keep requests and paths that hold work.
fn apply_checkout_hint(raw: &mut Raw, h: &crate::hints::CheckoutHint) {
    raw.meta.insert("hint".into(), serde_json::to_value(h).unwrap_or_default());
    let review = |raw: &mut Raw, why: String, risk: Option<String>| {
        if raw.tier.map_or(true, |t| t.rank() < Tier::Review.rank()) {
            raw.tier = Some(Tier::Review);
        }
        raw.reasons.push(why);
        if let Some(r) = risk {
            raw.risks.push(Risk::new("kept-by-hint", RiskLevel::Force, r));
        }
    };
    if h.status == Some(crate::hints::Status::Keep) {
        review(raw, format!("{} asks to keep this checkout (its poo.json)", h.by.as_deref().unwrap_or("its agent")), None);
    }
    let held: Vec<String> = h.keep_paths.iter().filter(|p| std::fs::symlink_metadata(p).is_ok()).map(|p| p.strip_prefix(&raw.path).unwrap_or(p).display().to_string()).collect();
    if !held.is_empty() {
        let list = held.join(", ");
        review(raw, format!("its poo.json says {} holds work", list), Some(format!("removing the checkout loses {}, which its poo.json says holds work", list)));
    }
}

/// What a checkout hint adds to what poo sees: agents present (a live pid, or "active"
/// written recently), who says the task is done, and a note when the hint is stale.
fn read_checkout_hint(h: &crate::hints::CheckoutHint, last_activity: Option<i64>, procs: &[Proc]) -> (Vec<String>, Option<String>, Option<String>) {
    use crate::hints::Status;
    let who = h.by.clone().unwrap_or_else(|| "an agent".into());
    let mut present = vec![];
    let live = h.pid.and_then(|pid| crate::hints::alive(procs, pid, h.process.as_deref()));
    if let Some(p) = live {
        present.push(format!("{} (pid {})", p.name, p.pid));
    }
    let age = now() - h.written;
    let mut note = None;
    let mut done = None;
    match h.status {
        Some(Status::Active) if live.is_none() => {
            if h.pid.is_none() && age < crate::hints::ACTIVE_STALE_SECS {
                present.push(format!("{} (its poo.json says active)", who));
            } else {
                note = Some(format!("its poo.json says {} is active, but {}", who, if h.pid.is_some() { "that process is gone".to_string() } else { format!("it was written {}", crate::util::age(h.written)) }));
            }
        }
        Some(Status::Done) | Some(Status::Abandoned) => {
            // Work after the hint means the task went on: the hint is stale.
            if last_activity.map_or(true, |a| a <= h.written + 120) {
                done = Some(who);
            } else {
                note = Some(format!("its poo.json says the task is done, but work continued after ({})", crate::util::age(last_activity.unwrap_or(0))));
            }
        }
        _ => {}
    }
    (present, done, note)
}

struct Verdict {
    tier: Tier,
    reasons: Vec<String>,
    risks: Vec<Risk>,
}

/// The owner's command ran on this folder and left it as it was: what remains is what the
/// tool keeps, so it is in use, not offered again until it grows or a week passes.
fn tool_keeps(k: &crate::clean::Kept, bytes: u64, now: i64, tier: &mut Tier, reasons: &mut Vec<String>, risks: &mut Vec<Risk>) {
    if !k.holds(bytes, now) || tier.rank() > Tier::Warm.rank() {
        return;
    }
    *tier = Tier::Warm;
    reasons.insert(0, format!("`{}` kept these {}; offered again once it grows", k.command, crate::util::age(k.at)));
    risks.push(Risk::new("tool-keeps", RiskLevel::Force, format!("`{}` keeps these for now; cleaning again frees nothing", k.command)));
}

fn tier_risks(tier: Tier, risks: &mut Vec<Risk>) {
    let has = |risks: &Vec<Risk>, lvl: RiskLevel| risks.iter().any(|r| r.level >= lvl);
    match tier {
        Tier::Hot if !has(risks, RiskLevel::Force) => risks.push(Risk::new("in-use", RiskLevel::Force, "in use right now")),
        Tier::Review if !has(risks, RiskLevel::Force) => risks.push(Risk::new("review", RiskLevel::Force, "needs a human look first")),
        Tier::Protected if !has(risks, RiskLevel::Danger) => risks.push(Risk::new("protected", RiskLevel::Danger, "kept; only --dangerously-include-protected cleans it")),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn classify(raw: &Raw, rule: &Rule, cat: &Catalog, cfg: &Config, safety: &crate::safety::Safety, info: Option<&CheckoutInfo>, procs_list: &[Proc], build_tools: &[&Proc]) -> Verdict {
    let mut v = Verdict { tier: Tier::Warm, reasons: raw.reasons.clone(), risks: raw.risks.clone() };
    let cost = raw.cost.unwrap_or(rule.cost);
    let orphan = raw.meta.get("orphan_root").and_then(Value::as_str).map(Path::new);
    let go_build = rule.provider.as_deref() == Some("go-build-cache");
    let finish = |mut v: Verdict, t: Tier| {
        v.tier = t;
        tier_risks(t, &mut v.risks);
        // A missing Git index cannot tell us whether a generic target/ is a
        // fixture. Only the Go detector verifies every file in the cache.
        if orphan.is_some() && !go_build && t.rank() < Tier::Review.rank() {
            v.tier = Tier::Review;
            v.reasons.insert(0, "the repository is missing, so Git cannot confirm what was tracked".into());
            tier_risks(v.tier, &mut v.risks);
        }
        // Git can start or finish an operation in the main repo's metadata without
        // changing the linked checkout. Recheck even when reusing an indexed Raw.
        if raw.action == Some(ActionKind::WorktreeRemove) && raw.repo.is_some() {
            if let Err(reason) = git::check_no_operation(&raw.path) {
                v.tier = Tier::Protected;
                v.reasons.insert(0, reason.clone());
                v.risks.insert(0, Risk::new("git-operation", RiskLevel::Danger, reason));
            }
        }
        v
    };
    // Running apps and builds make anything hot, even provider-tiered items.
    if let Some(app) = rule.running_apps.iter().find(|a| procs_list.iter().any(|p| &p.name == *a)) {
        v.reasons.push(format!("{} is running", app));
        v.risks.push(Risk::new("app-running", RiskLevel::Danger, format!("{} is open and may rewrite or crash on a missing cache", app)));
        return finish(v, Tier::Hot);
    }
    // Builds in this checkout that may use this item, plus any build anywhere that runs
    // inside it or names a path inside it.
    let build = info.and_then(|i| {
        i.builds.iter().copied().find(|p| raw.is_virtual || cat.build_touches(p, &raw.path, Some(rule), Some(&i.path)))
    }).or_else(|| {
        if raw.is_virtual { return None }
        build_tools.iter().copied().find(|p| p.works_in(&raw.path) || p.names(&raw.path))
    });
    if let Some(p) = build {
        let b = &p.tool;
        v.reasons.push(format!("{} is building here right now", b));
        v.risks.push(Risk::new("build-running", RiskLevel::Danger, format!("{} is running in this checkout; cleaning now can break that build", b)));
        return finish(v, Tier::Hot);
    }
    // A program running from inside it (a CLI version a long session still runs).
    if let Some(p) = (!raw.is_virtual).then(|| procs::running_from(procs_list, &raw.path)).flatten() {
        v.reasons.push(format!("{} (pid {}) runs a program from here", p.name, p.pid));
        v.risks.push(Risk::new("app-running", RiskLevel::Danger, format!("{} (pid {}) runs a program from here; deleting it breaks that process", p.name, p.pid)));
        return finish(v, Tier::Hot);
    }
    // A process its hint names, still running under that name.
    if let Some((h, p)) = raw.hint.as_ref().and_then(|h| Some((h, crate::hints::alive(procs_list, h.pid?, h.process.as_deref())?))) {
        v.reasons.push(format!("{} (pid {}) is using it, says {}", p.name, p.pid, hint_source(h)));
        v.risks.push(Risk::new("app-running", RiskLevel::Danger, format!("{} (pid {}) is using it", p.name, p.pid)));
        return finish(v, Tier::Hot);
    }
    // The user's own lists ([safety] in config.toml).
    let path = raw.path.to_string_lossy();
    let subject = crate::safety::Subject { path: &path, rule: &rule.id, bucket: &rule.bucket, tags: &rule.tags };
    if let Some(why) = safety.kept(&subject) {
        v.reasons.insert(0, why.clone());
        v.risks.push(Risk::new("kept-by-you", RiskLevel::Danger, format!("{} (safety.keep)", why)));
        return finish(v, Tier::Protected);
    }
    let check_first = safety.check_first(&subject);
    let ask = |mut v: Verdict, why: String| {
        v.reasons.insert(0, why.clone());
        v.risks.push(Risk::new("check-first-by-you", RiskLevel::Force, format!("{} (safety.check_first)", why)));
        finish(v, Tier::Review)
    };
    if let Some(t) = raw.tier.or(rule.tier) {
        if let (Some(why), true) = (&check_first, t.rank() < Tier::Review.rank()) {
            return ask(v, why.clone());
        }
        return finish(v, t);
    }
    if cost == Cost::Data {
        v.reasons.push("holds data, not a cache".into());
        v.risks.push(Risk::new("data", RiskLevel::Danger, "real data that poo cannot recreate"));
        return finish(v, Tier::Protected);
    }
    let policy = info.map(|i| i.policy).unwrap_or(ProjectPolicy::Auto);
    if policy == ProjectPolicy::Protected {
        v.reasons.push("project is protected".into());
        v.risks.push(Risk::new("protected-project", RiskLevel::Danger, "you marked this project protected"));
        return finish(v, Tier::Protected);
    }
    if let Some(why) = check_first {
        return ask(v, why);
    }
    if cost == Cost::None {
        v.reasons.insert(0, "nothing to rebuild".into());
        return finish(v, Tier::Junk);
    }
    if raw.orphan {
        return finish(v, Tier::Cold);
    }
    if policy == ProjectPolicy::Stale {
        v.reasons.push("project marked stale".into());
        return finish(v, Tier::Cold);
    }
    let t = now();
    let item_t = raw.last_used.or(raw.sized.as_ref().map(|s| s.0.newest).filter(|t| *t > 0));
    let item_age = item_t.map(|i| (t - i).max(0));
    let presence: Vec<String> = info.map(|i| i.presence.clone()).unwrap_or_default();
    let hot_secs = cfg.scan.hot_minutes as i64 * 60;
    if item_age.is_some_and(|a| a < hot_secs) {
        let when = if hot_secs == 3600 { "in the last hour".to_string() } else { format!("in the last {} minutes", cfg.scan.hot_minutes) };
        v.reasons.push(format!("used {}", when));
        v.risks.push(Risk::new("recent", RiskLevel::Force, format!("used {}", when)));
        return finish(v, Tier::Hot);
    }
    if !presence.is_empty() {
        v.reasons.push(format!("{} working in this checkout", presence.join(", ")));
        v.risks.push(Risk::new("agent-active", RiskLevel::Force, format!("{} is open here; cleaning costs it a rebuild", presence.join(", "))));
    } else if let Some(why) = safety.disposable(&subject) {
        v.reasons.insert(0, why);
        return finish(v, Tier::Cold);
    }
    if policy == ProjectPolicy::Active {
        v.reasons.push("project marked active".into());
        return finish(v, Tier::Warm);
    }
    // What its maker said about when it may go: only ever after the checks above.
    if let Some(h) = &raw.hint {
        let date = |s: i64| crate::util::iso8601(s).get(..10).unwrap_or_default().to_string();
        if let Some(until) = h.keep_until.filter(|u| *u > t) {
            v.reasons.push(format!("{} keeps it until {}", hint_source(h), date(until)));
            return finish(v, Tier::Warm);
        }
        if presence.is_empty() {
            if let Some(exp) = h.expires.filter(|e| *e <= t) {
                v.reasons.push(format!("{} said it could go after {}", hint_source(h), date(exp)));
                return finish(v, Tier::Cold);
            }
            if let (Some(hours), Some(age)) = (h.idle_hours, item_age) {
                if age >= hours as i64 * 3600 {
                    v.reasons.push(format!("unused for {}; {} says it can go after {}h idle", crate::util::span(age), hint_source(h), hours));
                    return finish(v, Tier::Cold);
                }
            }
        }
    }
    let sc = &cfg.scan;
    let idle_hours = sc.window(sc.idle_hours as i64 * 3600);
    let proj_t = info.and_then(|i| i.last_activity);
    if let (Some(i), Some(age)) = (info, item_age) {
        // Quiet since the newer of this item's last use and the checkout's last edit: a
        // fresh branch an agent just started in a landed worktree is not done.
        let since = age.min((t - proj_t.unwrap_or(0)).max(0));
        // The worktree item already says how its work landed.
        let own = raw.path == i.path;
        if let Some((what, leftover)) = &i.landed {
            if presence.is_empty() && (since >= sc.window(sc.landed_idle_hours as i64 * 3600) || i.done.is_some()) {
                let quiet = match &i.done {
                    Some(who) => format!("{} marked the task done", who),
                    None => format!("quiet since {}", crate::util::age(t - since)),
                };
                let say = if own { quiet } else { format!("{}; {}", what, quiet) };
                if *leftover {
                    v.reasons.push(format!("{}; leftover edits or commits remain", say));
                    return finish(v, Tier::Idle);
                }
                v.reasons.push(say);
                return finish(v, Tier::Cold);
            }
        }
        // Agents make a worktree per task: once nobody has it open for a few hours, the
        // task is usually done, and its build is only worth a rebuild if they come back.
        if let Some(agent) = i.agent_worktree.as_ref().or(i.done.as_ref()) {
            if presence.is_empty() && (since >= sc.window(sc.worktree_idle_hours as i64 * 3600) || i.done.is_some()) {
                match &i.done {
                    Some(who) => v.reasons.push(format!("{} marked the task done; nobody has it open", who)),
                    None => v.reasons.push(format!("{} worktree nobody has open; last touched {}", agent, crate::util::age(t - since))),
                }
                return finish(v, Tier::Idle);
            }
        }
    }
    let warm_days = if rule.warm_days > 0 { rule.warm_days } else { sc.warm_days } as i64;
    let idle_days = if rule.idle_days > 0 { rule.idle_days } else { sc.idle_days } as i64;
    let (warm_secs, idle_secs) = (sc.window(warm_days * 86400), sc.window(idle_days * 86400));
    let activity = match (item_t, proj_t) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let Some(activity) = activity else {
        v.reasons.push("no activity recorded".into());
        return finish(v, Tier::Cold);
    };
    let age = (t - activity).max(0);
    let which = if proj_t == Some(activity) && item_t.map_or(true, |i| i < activity) { "checkout used" } else { "last used" };
    if age >= warm_secs && presence.is_empty() {
        v.reasons.push(format!("{} {} (cold after {})", which, crate::util::age(activity), if warm_secs % 86400 == 0 { format!("{}d", warm_secs / 86400) } else { format!("{}h", warm_secs / 3600) }));
        return finish(v, Tier::Cold);
    }
    if !presence.is_empty() {
        return finish(v, Tier::Warm);
    }
    // Other checkouts of a busy repo: keep the most recent ones warm, the rest go idle.
    if let (Some(i), Some(age)) = (info, item_age) {
        if let Some(rank) = i.rank {
            if i.siblings > 1 && rank >= cfg.scan.keep_recent_checkouts && age >= idle_hours {
                v.reasons.push(format!(
                    "{} other checkouts of {} were used more recently; this one {}",
                    rank,
                    i.repo_name,
                    crate::util::age(item_t.unwrap())
                ));
                return finish(v, Tier::Idle);
            }
        }
    }
    if age >= idle_secs {
        v.reasons.push(format!("{} {}, nobody working there", which, crate::util::age(activity)));
        return finish(v, Tier::Idle);
    }
    v.reasons.push(format!("{} {}", which, crate::util::age(activity)));
    finish(v, Tier::Warm)
}

/// Garbage Git reports in each object store, once per store however many checkouts share it.
/// Report-only: poo never cleans it, it says what does.
fn pack_garbage_items(rule: &Rule, found: &[FoundProject], roots: Option<&[PathBuf]>) -> Vec<Raw> {
    // A scan of chosen roots asks only stores inside them (a worktree's store can be elsewhere).
    let roots: Option<Vec<PathBuf>> = roots.map(|r| r.iter().filter_map(|p| crate::util::canonicalize(p).ok()).collect());
    let mut stores: HashMap<PathBuf, &FoundProject> = HashMap::new();
    for project in found.iter().filter(|f| matches!(f.kind.as_str(), "repo" | "worktree" | "submodule")) {
        let Some(common) = git::common_dir(&project.path) else { continue };
        if roots.as_ref().is_some_and(|r| !r.iter().any(|root| common.starts_with(root))) {
            continue;
        }
        stores.entry(common).and_modify(|old| {
            if (project.kind != "repo", &project.path) < (old.kind != "repo", &old.path) { *old = project; }
        }).or_insert(project);
    }
    let cache_path = crate::config::state_dir().join("pack-garbage.json");
    let seen: HashMap<PathBuf, git::PackGarbageSeen> = std::fs::read(&cache_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let answers: Vec<(PathBuf, &FoundProject, Option<Vec<git::PackFile>>, Option<git::PackGarbageSeen>)> = stores
        .into_par_iter()
        .map(|(common, project)| {
            let (files, keep) = git::pack_garbage_cached(&common, seen.get(&common));
            (common, project, files, keep)
        })
        .collect();
    // Only the stores this scan found: the file never grows past the repositories you have.
    let remember: HashMap<&PathBuf, &git::PackGarbageSeen> = answers.iter().filter_map(|(c, _, _, k)| Some((c, k.as_ref()?))).collect();
    if let Ok(bytes) = serde_json::to_vec(&remember) {
        let _ = std::fs::create_dir_all(crate::config::state_dir());
        let _ = crate::util::replace_file(&cache_path, bytes);
    }
    answers.into_iter().filter_map(|(common, project, files, _)| {
        let files = files?;
        if files.is_empty() { return None; }
        let total = files.iter().try_fold(0u64, |sum, f| sum.checked_add(f.bytes))?;
        let newest = files.iter().map(|f| f.modified).max()?;
        let oldest = files.iter().map(|f| f.modified).min()?;
        let children = files.iter().map(|f| Child { name: f.path.file_name().unwrap().to_string_lossy().into_owned(), bytes: f.bytes }).collect();
        let days = crate::util::days_since(oldest).max(0) as u64;
        let reasons = vec![format!("Git reports {} here as garbage ({}); the oldest was last written {} ago; a fetch or repack may still be running",
            crate::util::plural(files.len() as u64, "file"), crate::util::bytes(total), crate::util::plural(days, "day"))];
        let metadata: Vec<_> = files.iter().map(|f| {
            let name = f.path.file_name().unwrap().to_string_lossy().into_owned();
            let age_days = crate::util::days_since(f.modified).max(0);
            serde_json::json!({"name": name, "bytes": f.bytes, "modified": f.modified, "age_days": age_days})
        }).collect();
        let mut meta = BTreeMap::new();
        meta.insert("pack_garbage".into(), serde_json::json!(metadata));
        // Named after the repository, so a list of them says which one.
        let repo = if common.file_name().is_some_and(|n| n == ".git") { common.parent() } else { Some(common.as_path()) };
        let repo = repo.and_then(|r| r.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| rule.name.clone());
        Some(Raw { path: common.join("objects/pack"), name: format!("{}: {}", repo, rule.name.to_lowercase()), rule: rule.id.clone(),
            sized: Some((Sized::of(total, files.len() as u64, newest), children)), last_used: Some(newest),
            project: Some(project.path.clone()), reasons, meta, origin: "pack-garbage".into(), report_only: true, ..Default::default() })
    }).collect()
}

#[allow(clippy::too_many_arguments)]
fn build_report(
    cfg: &Config,
    cat: &Catalog,
    raws: Vec<Raw>,
    found: Vec<FoundProject>,
    procs_list: &[Proc],
    roots: Vec<PathBuf>,
    warnings: Vec<String>,
    started: Instant,
    opts: &ScanOptions,
    checks: &mut containers::Checks,
    dirs: &[(PathBuf, Sized)],
) -> Report {
    // Projects by path, for activity lookups (longest prefix wins).
    // The deepest project folder above a path is its longest prefix; on duplicates the first wins.
    let mut proj_paths: HashMap<&Path, &FoundProject> = HashMap::with_capacity(found.len());
    for fp in &found {
        proj_paths.entry(fp.path.as_path()).or_insert(fp);
    }
    let find_project = |p: &Path| p.ancestors().find_map(|a| proj_paths.get(a).copied());
    let extra_tools: Vec<String> = cat.build_tool_names();
    // Folders whose owner's command last removed nothing (Homebrew keeps current downloads).
    let tool_kept = crate::clean::kept_by_tool();

    // Drop raws nested inside another non-worktree item (already counted there).
    let mut raws = raws;
    if !opts.no_providers {
        if let Some(rule) = rule_with_provider(cat, "git-pack-garbage").into_iter().next() {
            raws.extend(pack_garbage_items(rule, &found, opts.roots.as_deref()));
        }
    }
    offer::drop_symlinked_copies(&mut raws);
    raws.sort_by(|a, b| a.path.cmp(&b.path));
    let mut kept: Vec<Raw> = Vec::with_capacity(raws.len());
    let mut orphan: Option<PathBuf> = None;
    for mut r in raws {
        if !r.is_virtual {
            // Both kinds of worktree are measured without their build output.
            if let Some(last) = kept.iter().rev().find(|k| !k.is_virtual && k.origin != "worktree") {
                if r.path == last.path || (!last.disjoint && r.path.starts_with(&last.path)) {
                    continue;
                }
            }
            // Sorted paths keep all descendants together. A nested checkout or pack
            // inside an orphan is already counted in the surrounding folder.
            if orphan.as_ref().is_some_and(|p| !r.path.starts_with(p)) {
                orphan = None;
            }
            if orphan.is_some() && matches!(r.origin.as_str(), "worktree" | "pack-garbage") {
                continue;
            }
            if r.origin == "worktree" && r.action == Some(ActionKind::Delete) {
                orphan = Some(r.path.clone());
                // This folder might be the only copy of the user's work. Git
                // cannot promise recovery when its registration is gone.
                r.cost = Some(Cost::Data);
            }
            // Disabling whole-worktree removal must not make its contents
            // disposable. Project discovery knows about broken links either way.
            let root = orphan.as_deref().or_else(|| {
                r.path.ancestors().find(|p| proj_paths.get(p).is_some_and(|f| f.kind == "orphan"))
            });
            if let Some(root) = root {
                r.meta.insert("orphan_root".into(), Value::from(root.to_string_lossy().to_string()));
                if let Some(target) = git::git_dir(root) {
                    r.meta.insert("orphan_git_dir".into(), Value::from(target.to_string_lossy().to_string()));
                }
            }
        }
        kept.push(r);
    }
    // What the makers of build output and the agents in each checkout said (`hints`). Read
    // fresh for every report: hints change without anything in the folder changing.
    let registry = crate::hints::registry();
    let checkout_hints: HashMap<PathBuf, crate::hints::CheckoutHint> = found
        .par_iter()
        .filter(|f| f.kind == "repo" || f.kind == "worktree")
        .filter_map(|f| crate::hints::checkout_hint(&f.path).map(|h| (f.path.clone(), h)))
        .collect();
    let outputs: HashMap<&Path, (&Path, &crate::hints::CheckoutHint, &crate::hints::Output)> = checkout_hints
        .iter()
        .flat_map(|(k, h)| h.outputs.iter().map(move |o| (o.path.as_path(), (k.as_path(), h, o))))
        .collect();
    // Build output that records the project it was built from (`params.workspace`): link it to
    // that checkout, or call it orphaned when the project is gone. Checked on every report, as
    // removing a worktree changes nothing inside the folder. A hint says the same, and wins.
    kept.par_iter_mut().for_each(|raw| {
        if raw.is_virtual {
            return;
        }
        if raw.action == Some(ActionKind::WorktreeRemove) {
            if let Some(h) = checkout_hints.get(&raw.path) {
                apply_checkout_hint(raw, h);
            }
            return;
        }
        let Some(rule) = cat.rule(&raw.rule) else { return };
        if rule.kind == RuleKind::Provider && rule.provider.as_deref() != Some("hints") {
            return;
        }
        // Here because the registry or a checkout hint names it, whatever rule took it.
        if registry.iter().any(|(p, _)| p == &raw.path) || outputs.contains_key(raw.path.as_path()) {
            raw.meta.insert("declared".into(), Value::Bool(true));
        }
        let hint = crate::hints::artifact_hint(&raw.path, &registry).or_else(|| {
            outputs.get(raw.path.as_path()).map(|(k, h, o)| crate::hints::ArtifactHint {
                owner: Some(k.to_path_buf()),
                kind: o.kind.clone(),
                by: h.by.clone(),
                session: h.session.clone(),
                rebuild: o.rebuild.clone(),
                cost: o.cost,
                delete_with_owner: true,
                source: "checkout".into(),
                written: h.written,
                ..Default::default()
            })
        });
        if let Some(h) = hint {
            let owned = h.owner.is_some();
            apply_hint(raw, h, rule.cost);
            // Only here because a hint says so: never tracked files or a checkout, whatever
            // it says. Shown, and kept; the clean refuses it too.
            if crate::hints::declared(&rule.id, &raw.meta) {
                if let Err(e) = crate::hints::deletable(&raw.path) {
                    raw.tier = Some(Tier::Protected);
                    raw.reasons.insert(0, format!("a hint calls it build output, but it {}", e));
                    raw.risks.push(Risk::new("hint-refused", RiskLevel::Danger, format!("{}; poo never deletes it because of a hint", e)));
                }
            }
            if owned {
                return;
            }
        }
        if rule.param_str("workspace").as_deref() != Some("xcode") {
            return;
        }
        let Some(ws) = providers::xcode_workspace(&raw.path) else { return };
        providers::note_workspace(raw, &ws);
        if raw.project.is_none() && !raw.orphan {
            raw.project = ws.parent().map(Path::to_path_buf);
        }
    });
    // Build output found inside a tool's cache or temp folder (`artifacts_below`), and output a
    // hint names, is its own item: the folder around it is sized without it, and cleaning that
    // folder leaves it (`inner`). Anything else inside another item (a version's gem cache) is
    // part of it and goes with it. `kept` is sorted by path, so what is inside follows.
    for i in 0..kept.len() {
        // A worktree, linked or orphaned, takes everything inside with it: nothing is `inner`.
        if kept[i].is_virtual || kept[i].origin == "worktree" {
            continue;
        }
        let opted = cat.rule(&kept[i].rule).is_some_and(|r| r.param_u64("artifacts_below").unwrap_or(0) > 0);
        // Too small to be listed (min_item_bytes): not its own item, so part of this one again.
        let listed = |k: &Raw| {
            let min = cfg.scan.min_item_bytes.max(cat.rule(&k.rule).map_or(0, |r| r.min_bytes));
            // Report-only items and verified private caches must keep their own
            // protections even below the display threshold.
            k.report_only || cat.rule(&k.rule).is_some_and(|r| r.report_only || r.provider.as_deref() == Some("go-build-cache"))
                || k.action == Some(ActionKind::WorktreeRemove)
                || k.meta.get("size_unknown").and_then(|v| v.as_bool()) == Some(true)
                || k.sized.as_ref().is_some_and(|s| s.0.bytes >= min)
        };
        let mut inner: Vec<Value> = vec![];
        let mut unlisted = Sized::default();
        // Whatever is inside counts as use of an item its rule lists only once untouched for a
        // while, or that has nothing to rebuild: the clean walks all of it (`recent::admit`).
        let mut newest_inside = 0;
        for k in kept[i + 1..].iter().take_while(|k| k.path.starts_with(&kept[i].path)) {
            if let Some((s, _)) = k.sized.as_ref().filter(|_| !k.is_virtual) {
                newest_inside = newest_inside.max(s.newest);
            }
            if k.is_virtual || k.path == kept[i].path || !(opted || k.hint.is_some() || crate::hints::declared(&k.rule, &k.meta)) {
                continue;
            }
            if listed(k) {
                inner.push(Value::from(k.path.to_string_lossy().to_string()));
            } else if let Some((s, _)) = &k.sized {
                unlisted.bytes += s.bytes;
                unlisted.files += s.files;
                unlisted.frees += s.frees;
                unlisted.newest = unlisted.newest.max(s.newest);
            }
        }
        // By files, not bytes: a folder holding only a symlink has no size, but has a date.
        if kept[i].disjoint && unlisted.files > 0 {
            if let Some((s, _)) = kept[i].sized.as_mut() {
                s.bytes += unlisted.bytes;
                s.files += unlisted.files;
                s.frees += unlisted.frees;
                s.newest = s.newest.max(unlisted.newest);
            }
        }
        if newest_inside > 0 {
            let whole = cat.rule(&kept[i].rule).is_some_and(|r| r.min_age_days > 0 || kept[i].cost.unwrap_or(r.cost) == Cost::None);
            if whole {
                kept[i].last_used = kept[i].last_used.max(Some(newest_inside));
            }
        }
        if !inner.is_empty() {
            kept[i].meta.insert("inner".into(), Value::Array(inner));
        }
    }
    // Normalize each item's checkout to the project root that holds it.
    for raw in kept.iter_mut() {
        let base = raw.project.clone().or_else(|| (!raw.is_virtual).then(|| raw.path.clone()));
        if let Some(fp) = base.as_deref().and_then(find_project) {
            raw.project = Some(fp.path.clone());
        }
    }
    // Checkout activity = git activity or the newest build inside it.
    let mut activity: HashMap<PathBuf, i64> = HashMap::new();
    for fp in &found {
        if let Some(t) = fp.last_activity {
            activity.insert(fp.path.clone(), t);
        }
    }
    for raw in &kept {
        if let Some(p) = &raw.project {
            let t = raw.last_used.unwrap_or(0).max(raw.sized.as_ref().map_or(0, |s| s.0.newest));
            let e = activity.entry(p.clone()).or_insert(0);
            *e = (*e).max(t);
        }
    }
    // Rank checkouts of the same repo by recency.
    let mut by_repo: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for fp in found.iter().filter(|f| f.kind == "repo" || f.kind == "worktree") {
        let key = fp.repo.clone().unwrap_or_else(|| fp.path.clone());
        by_repo.entry(key).or_default().push(fp.path.clone());
    }
    let mut rank: HashMap<PathBuf, (usize, usize, String)> = HashMap::new();
    for (repo, mut list) in by_repo {
        list.sort_by_key(|p| std::cmp::Reverse(activity.get(p).copied().unwrap_or(0)));
        let n = list.len();
        let name = repo.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        for (i, p) in list.into_iter().enumerate() {
            rank.insert(p, (i, n, name.clone()));
        }
    }
    // Worktrees whose work landed: what to say, and whether leftover edits or commits remain.
    let landed: HashMap<PathBuf, (String, bool)> = kept
        .iter()
        .filter(|r| r.action == Some(ActionKind::WorktreeRemove) && r.meta.contains_key("landed_by"))
        .map(|r| {
            let branch = r.meta.get("landed_in").or_else(|| r.meta.get("default_branch")).and_then(|v| v.as_str()).unwrap_or("main");
            let dirty = r.meta.get("dirty").and_then(|v| v.as_bool()).unwrap_or(true);
            let merged = r.meta.get("merged").and_then(|v| v.as_bool()) == Some(true);
            let pr = r.meta.get("pr").and_then(|v| v.as_u64());
            let what = match (r.meta.get("landed_by").and_then(|v| v.as_str()), pr) {
                (Some("gone"), _) => "this worktree's remote branch was deleted, usually after a merge".to_string(),
                (_, Some(n)) if merged => format!("this worktree's pull request #{} merged into {}", n, branch),
                (_, Some(n)) => format!("this worktree's pull request #{} merged; local commits may differ from what merged", n),
                _ => format!("this worktree's work already landed in {}", branch),
            };
            (r.path.clone(), (what, dirty || !merged))
        })
        .collect();
    // Attribute each build to the innermost checkout of every folder it works on (cwd, and
    // `-C`, `--manifest-path`, `-project`...), and everything else to the one it runs in.
    let mut presence: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut builds: HashMap<PathBuf, Vec<&Proc>> = HashMap::new();
    let mut build_tools = Vec::new();
    for p in procs_list {
        if procs::is_build_tool(&p.tool, &extra_tools) {
            build_tools.push(p);
            for d in &p.dirs {
                if let Some(fp) = find_project(d) {
                    let e = builds.entry(fp.path.clone()).or_default();
                    if !e.iter().any(|x| x.pid == p.pid) {
                        e.push(p);
                    }
                }
            }
            continue;
        }
        if let Some(fp) = find_project(&p.cwd) {
            if procs::is_presence(&p.name) {
                let e = presence.entry(fp.path.clone()).or_default();
                if !e.contains(&p.name) {
                    e.push(p.name.clone());
                }
            }
        }
    }

    // Small and recent entries still contribute to parent sizes and checkout
    // activity above. Don't walk them again or query Git for rows we won't show.
    kept.retain_mut(|raw| {
        let Some(rule) = cat.rule(&raw.rule) else { return false };
        let size = raw.sized.as_ref().map(|(s, _)| s);
        // An orphaned worktree and its build output count together toward the minimum.
        let bytes = size.map_or(0, |s| s.bytes).saturating_add(raw.nested_bytes);
        let unknown = raw.meta.get("size_unknown").and_then(Value::as_bool) == Some(true);
        if bytes < cfg.scan.min_item_bytes.max(rule.min_bytes) && raw.action != Some(ActionKind::WorktreeRemove) && !unknown {
            return false;
        }
        if let Some(s) = size.filter(|s| s.newest > 0) {
            raw.last_used = raw.last_used.max(Some(s.newest));
        }
        // File dates say when the content was written, wherever that was: an npm package
        // unpacked a minute ago is all from 1985. Untouched here since then takes both.
        if rule.min_age_days > 0 && !raw.is_virtual {
            raw.last_used = raw.last_used.max(crate::fsutil::changed_at(&raw.path));
        }
        rule.min_age_days == 0 || raw.last_used.is_none_or(|t| crate::util::days_since(t) >= rule.min_age_days as i64)
    });

    // These checks can walk folders or query Git. Run them in the scan
    // pool and repeat them for cached items, whose indexes may have changed.
    let (mut protected_contents, (folders, credential_checks)) = rayon::join(
        || containers::git_checks(&kept, cat),
        || rayon::join(|| checks.inspect(&kept, cat, dirs), || crate::credentials::checks(&kept, cat)),
    );
    protected_contents.extend(folders);
    trace(&started, "inspected contents");
    let safety = crate::safety::Safety::new(&cfg.safety);
    let mut items: Vec<Item> = vec![];
    for mut raw in kept {
        let Some(rule) = cat.rule(&raw.rule) else { continue };
        let (sized, children) = raw.sized.take().unwrap_or((Sized::default(), vec![]));
        let fp = raw.project.as_deref().and_then(find_project);
        if raw.project.is_none() {
            if let Some(fp) = (!raw.is_virtual).then(|| find_project(&raw.path)).flatten() {
                raw.project = Some(fp.path.clone());
            }
        }
        if let Some(fp) = fp {
            if raw.repo.is_none() {
                raw.repo = fp.repo.clone().or_else(|| (fp.kind == "repo").then(|| fp.path.clone()));
            }
            if raw.agent.is_none() {
                raw.agent = fp.agent.clone();
            }
            if rule.kind == RuleKind::Artifact && fp.kind == "worktree" {
                if let Some(head) = &fp.head {
                    raw.meta.insert("checkout_head".into(), Value::String(head.clone()));
                    if let Some(branch) = &fp.branch {
                        raw.meta.insert("branch".into(), Value::String(branch.clone()));
                    }
                }
            }
        }
        let proj_key = raw.project.as_ref().map(|p| p.to_string_lossy().to_string());
        let info = raw.project.as_ref().map(|p| {
            let key = p.to_string_lossy().to_string();
            let r = rank.get(p);
            CheckoutInfo {
                last_activity: fp.and_then(|f| f.last_activity),
                policy: cfg.policy_for(&key),
                rank: r.map(|x| x.0),
                siblings: r.map_or(1, |x| x.1),
                repo_name: r.map(|x| x.2.clone()).unwrap_or_default(),
                landed: landed.get(p).cloned(),
                agent_worktree: fp.filter(|f| f.kind == "worktree").and_then(|f| f.agent.clone()),
                presence: presence.get(p).cloned().unwrap_or_default(),
                builds: builds.get(p).cloned().unwrap_or_default(),
                path: p.clone(),
                done: None,
            }
        });
        let info = info.map(|mut i| {
            if let Some(h) = checkout_hints.get(&i.path) {
                let (present, done, note) = read_checkout_hint(h, fp.and_then(|f| f.last_activity), procs_list);
                i.presence.extend(present);
                i.done = done;
                if let (Some(n), true) = (note, raw.action == Some(ActionKind::WorktreeRemove)) {
                    raw.reasons.push(n);
                }
            }
            i
        });
        let verdict = classify(&raw, rule, cat, cfg, &safety, info.as_ref(), procs_list, &build_tools);
        let (mut tier, mut reasons, mut risks) = (verdict.tier, verdict.reasons, verdict.risks);
        if let Some(k) = tool_kept.get(raw.path.to_string_lossy().as_ref()) {
            tool_keeps(k, sized.bytes, now(), &mut tier, &mut reasons, &mut risks);
        }
        if let Some(reason) = protected_contents.get(&raw.path) {
            tier = Tier::Protected;
            reasons.insert(0, reason.clone());
            risks.insert(0, Risk::new("protected-contents", RiskLevel::Danger, reason.clone()));
        }
        if let Some(result) = credential_checks.get(&raw.path) {
            crate::credentials::review(result, &mut tier, &mut reasons, &mut risks);
        }
        // Removing a whole checkout is more disruptive than deleting its build output:
        // only cold (landed or long unused) worktrees go without --force.
        if raw.action == Some(ActionKind::WorktreeRemove) && !matches!(tier, Tier::Junk | Tier::Cold) {
            risks.push(Risk::new(
                "whole-checkout",
                RiskLevel::Force,
                "removes the whole checkout (its branch stays); agents or editors using this folder lose it",
            ));
        }
        let cost = raw.cost.unwrap_or(rule.cost);
        let mut action_kind = raw.action.unwrap_or(rule.action);
        let mut command = raw.command.clone().or_else(|| rule.command.clone());
        // Owner-command cleaning: the tool's own command instead of deleting the folder.
        if !raw.is_virtual && matches!(action_kind, ActionKind::Delete | ActionKind::Trash) {
            if let Some(cmd) = rule.owner_command() {
                action_kind = ActionKind::Command;
                command = Some(cmd);
                raw.meta.insert("owner_cleanup".into(), Value::Bool(true));
            }
        }
        // A command action with nothing to run can only fail: show the item, offer no clean.
        if action_kind == ActionKind::Command && command.as_ref().map_or(true, |c| c.is_empty()) {
            action_kind = ActionKind::None;
            reasons.push("its rule names no command to clean it with".into());
        }
        // The tool is looked up now, wherever this scan runs, and kept by its full path, so a
        // clean started from the app or a schedule (with a minimal PATH) runs the same one.
        // A tool that is not there leaves the item shown but not cleanable.
        if action_kind == ActionKind::Command {
            // A program named by placeholder ({path}/bin/clean) is known only at clean time.
            if let Some(argv) = command.as_mut().filter(|a| !a.first().is_some_and(|p| p.contains('{'))) {
                match crate::util::which(&argv[0]) {
                    Some(bin) => argv[0] = bin.to_string_lossy().to_string(),
                    None => {
                        reasons.push(format!("`{}` was not found, so poo cannot run it to clean this", argv[0]));
                        action_kind = ActionKind::None;
                    }
                }
            }
        }
        // A command that cleans a folder is judged by re-measuring that folder afterwards.
        if !raw.is_virtual && action_kind == ActionKind::Command {
            raw.meta.insert("measure".into(), Value::from("path"));
        }
        // No risk mode can override a tracked edit or a nested checkout
        // inside a build folder. Don't offer it as a dangerous cleanup.
        let protected = risks.iter().find(|r| r.tag == "protected-contents");
        let report_only = rule.report_only || raw.report_only || protected.is_some();
        let (rebuild, recommend) = if let Some(reason) = protected {
            action_kind = ActionKind::None;
            command = None;
            (None, Some(reason.message.clone()))
        } else if raw.origin == "worktree" && action_kind == ActionKind::Delete {
            (None, Some(ORPHAN_TIP.to_string()))
        } else {
            let rebuild = raw.hint.as_ref().and_then(|h| h.rebuild.clone()).or_else(|| rule.rebuild.clone());
            let recommend = raw.meta.remove("recommend").and_then(|v| v.as_str().map(String::from)).or_else(|| rule.recommend.clone());
            (rebuild, recommend)
        };
        let path_s = raw.path.to_string_lossy().to_string();
        let safeguards = if report_only {
            vec![match &recommend {
                Some(r) => format!("poo shows it but never cleans it: {}", r),
                None => "poo shows it but never cleans it".to_string(),
            }]
        } else {
            safeguards_for(cfg, rule, action_kind, command.as_deref(), &raw, &risks)
        };
        if rule.contents {
            raw.meta.insert("contents".into(), Value::Bool(true));
        }
        // A command cleans the whole folder its own way: nothing inside it is kept.
        if !matches!(action_kind, ActionKind::Delete | ActionKind::Trash) {
            raw.meta.remove("inner");
        }
        items.push(Item {
            id: crate::util::short_hash(&format!("{}|{}", rule.id, path_s)),
            path: path_s,
            name: raw.name.clone(),
            rule: rule.id.clone(),
            bucket: rule.bucket.clone(),
            group: rule.group.clone(),
            tags: rule.tags.clone(),
            bytes: sized.bytes,
            total_bytes: sized.bytes + raw.nested_bytes,
            // Sizes a tool reported (no files counted) free what they use.
            frees: if sized.files == 0 { sized.bytes } else { sized.frees.min(sized.bytes) },
            files: sized.files,
            last_used: raw.last_used,
            tier,
            cost,
            reasons,
            rebuild,
            project: proj_key,
            repo: raw.repo.as_ref().map(|r| r.to_string_lossy().to_string()),
            agent: raw.agent.clone(),
            action: Action { kind: action_kind, command },
            risks,
            safeguards,
            children: children.into_iter().take(providers::SHOWN_CHILDREN).collect(),
            meta: raw.meta,
            report_only,
            recommend,
        });
    }
    let allowed_roots = crate::clean::safe_configured_roots(&cfg.roots);
    offer::settle(&mut items, cat, &allowed_roots);
    items.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    // Buckets.
    let mut buckets: Vec<BucketSummary> = cat
        .buckets
        .iter()
        .map(|b| BucketSummary {
            id: b.id.clone(),
            name: b.name.clone(),
            order: b.order,
            color: b.color.clone(),
            symbol: b.symbol.clone(),
            description: b.description.clone(),
            hidden: b.hidden,
            report_only: b.report_only,
            bytes: 0,
            count: 0,
            tiers: BTreeMap::new(),
            groups: vec![],
        })
        .collect();
    for it in &items {
        if let Some(b) = buckets.iter_mut().find(|b| b.id == it.bucket) {
            b.bytes += it.bytes;
            b.count += 1;
            *b.tiers.entry(it.tier.as_str().to_string()).or_default() += it.bytes;
            match b.groups.iter_mut().find(|g| g.name == it.group) {
                Some(g) => {
                    g.bytes += it.bytes;
                    g.count += 1;
                }
                None => b.groups.push(GroupSummary { name: it.group.clone(), bytes: it.bytes, count: 1 }),
            }
        }
    }
    for b in &mut buckets {
        b.groups.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    }

    // Projects.
    let mut projects: Vec<Project> = found
        .iter()
        .map(|fp| {
            let key = fp.path.to_string_lossy().to_string();
            let mine: Vec<&Item> = items.iter().filter(|i| i.project.as_deref() == Some(key.as_str())).collect();
            let last = fp.last_activity;
            let status = match last.map(crate::util::days_since) {
                Some(d) if d < 14 => "active",
                Some(d) if d < 60 => "idle",
                _ => "stale",
            };
            let wt_item = mine.iter().find(|i| i.action.kind == ActionKind::WorktreeRemove);
            Project {
                path: key.clone(),
                name: fp.path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                kind: fp.kind.clone(),
                repo: fp.repo.as_ref().map(|r| r.to_string_lossy().to_string()),
                agent: fp.agent.clone(),
                branch: fp.branch.clone(),
                stacks: fp.stacks.clone(),
                last_activity: last,
                artifact_bytes: mine.iter().map(|i| i.bytes).sum(),
                item_count: mine.len(),
                policy: cfg.policy_for(&key),
                status: status.into(),
                dirty: wt_item.and_then(|i| i.meta.get("dirty")).and_then(|v| v.as_bool()),
                merged: wt_item.and_then(|i| i.meta.get("merged")).and_then(|v| v.as_bool()),
                recency_rank: rank.get(&fp.path).map(|r| r.0),
                active: presence.get(&fp.path).cloned().unwrap_or_default(),
            }
        })
        .collect();
    projects.sort_by(|a, b| b.artifact_bytes.cmp(&a.artifact_bytes));

    let mut detected: Vec<String> = found.iter().flat_map(|p| p.stacks.clone()).collect();
    for (tool, stack) in [
        ("xcrun", "xcode"), ("docker", "docker"), ("brew", "homebrew"), ("cargo", "rust"), ("node", "node"),
        ("bun", "bun"), ("python3", "python"), ("ruby", "ruby"), ("go", "go"), ("java", "jvm"),
        ("flutter", "flutter"), ("dotnet", "dotnet"), ("claude", "claude"), ("codex", "codex"), ("agy", "antigravity"), ("ollama", "ollama"),
    ] {
        // macOS ships stubs in /usr/bin (ruby, java, python3) that say nothing about the user.
        if crate::util::which(tool).map_or(false, |p| !p.starts_with("/usr/bin") && !p.starts_with("/bin")) {
            detected.push(stack.to_string());
        }
    }
    if std::path::Path::new("/Applications/Xcode.app").exists() || home().join("Library/Developer/Xcode").exists() {
        detected.push("xcode".into());
    }
    if home().join("Library/Android/sdk").exists() || home().join(".android").exists() {
        detected.push("android".into());
    }
    detected.sort();
    detected.dedup();
    let mut rule_hits: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for it in &items {
        let e = rule_hits.entry(it.rule.clone()).or_default();
        e.0 += 1;
        e.1 += it.bytes;
    }
    let disk = crate::fsutil::disk_info(&home());
    let items_report_only_bytes: u64 = items.iter().filter(|i| i.report_only).map(|i| i.bytes).sum();
    let mut report = Report {
        schema: SCHEMA,
        version: env!("CARGO_PKG_VERSION").into(),
        scanned_at: now(),
        duration_ms: started.elapsed().as_millis() as u64,
        disk,
        roots: roots.iter().map(|r| r.to_string_lossy().to_string()).collect(),
        total_bytes: items.iter().filter(|i| !i.report_only).map(|i| i.bytes).sum(),
        buckets,
        plans: vec![],
        projects,
        items,
        warnings,
        detected,
        rule_hits,
        report_only_bytes: items_report_only_bytes,
        growth: None,
    };
    report.plans = crate::plan::summaries(cat, &report, &allowed_roots);
    report
}

/// Plain sentences about what poo does before and while cleaning an item.
fn safeguards_for(cfg: &Config, rule: &Rule, action: ActionKind, command: Option<&[String]>, raw: &Raw, risks: &[Risk]) -> Vec<String> {
    let b = &cfg.backup;
    let has = |t: &str| risks.iter().any(|r| r.tag == t);
    let mut v = vec![];
    match action {
        ActionKind::WorktreeRemove => {
            let n = raw.meta.get("config_files").and_then(|x| x.as_u64()).unwrap_or(0);
            if b.config_files && n > 0 {
                v.push(format!("Backs up {} ignored config file{} (.env, Local.xcconfig...) to Backups first", n, if n == 1 { "" } else { "s" }));
            }
            if let Some(d) = raw.meta.get("ignored_data") {
                let bytes = d.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                let roots: Vec<String> = d.get("roots").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect()).unwrap_or_default();
                let shown = crate::ignored::describe_roots(&roots);
                if has("ignored-data") {
                    v.push(format!("Stays: poo cannot back up all the ignored files no rule explains ({}); --dangerously-include-protected erases them", shown));
                } else if b.ignored_data {
                    v.push(format!("Backs up {} of ignored files no rule explains ({}) to Backups first", crate::util::bytes(bytes), shown));
                } else {
                    v.push(format!(
                        "Erases ignored files no rule explains ({}); with backup.ignored_data on, poo backs them up first when they fit in backup.max_total_bytes ({}) and keeps the worktree when they do not",
                        shown,
                        crate::util::bytes(b.max_total_bytes)
                    ));
                }
            }
            if has("dirty") {
                v.push(if b.stash_dirty {
                    "Stashes uncommitted work first; restore it with git stash apply".to_string()
                } else {
                    "Discards uncommitted work (backup.stash_dirty is off)".to_string()
                });
            }
            if has("unreachable-commits") {
                v.push(if b.rescue_branches {
                    "Saves detached commits to a poo/ branch first".to_string()
                } else {
                    "Loses detached commits (backup.rescue_branches is off; they dangle until git gc)".to_string()
                });
            }
            if raw.meta.get("merged").and_then(|x| x.as_bool()) == Some(true) {
                v.push("Its commits are already in the main branch".into());
            } else if raw.meta.contains_key("branch") {
                v.push("Its branch and commits stay; only the checkout folder goes, build output included".into());
            }
            v.push("Removed with git worktree remove; recreate with git worktree add".into());
        }
        ActionKind::Delete | ActionKind::Trash if b.use_trash || action == ActionKind::Trash => {
            v.push("Moves to the Trash".into());
        }
        ActionKind::Delete => {
            let contents = rule.contents;
            let what = if contents { "Empties the folder (the folder itself stays)" } else { "Deleted permanently" };
            match (&rule.rebuild, raw.cost.unwrap_or(rule.cost)) {
                (_, Cost::None) => v.push(format!("{}; nothing to rebuild", what)),
                // Data never regenerates: say so, whatever the rule's rebuild line says.
                (_, Cost::Data) => v.push(format!("{}. Your data: poo cannot bring it back", what)),
                (Some(r), _) => v.push(format!("{}; comes back with: {}", what, r)),
                (None, Cost::Redownload) => v.push(format!("{}; downloaded again when needed", what)),
                (None, _) => v.push(format!("{}; regenerated when needed", what)),
            }
        }
        ActionKind::Command => {
            if let Some(c) = command {
                let mut shown = c.to_vec();
                if let Some(first) = shown.first_mut() {
                    *first = Path::new(first.as_str()).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                }
                if raw.meta.get("owner_cleanup").and_then(|m| m.as_bool()) == Some(true) {
                    v.push(format!("Runs `{}`, {}'s own cleanup, instead of deleting the folder; frees what it no longer needs", shown.join(" "), shown[0]));
                } else {
                    v.push(format!("Runs `{}`", shown.join(" ")));
                }
                if let Some(p) = &rule.probe {
                    v.push(format!("Only when `{}` answers; otherwise it is skipped", p.join(" ")));
                }
            }
        }
        ActionKind::None => v.push("Poo shows it but leaves cleaning to you".into()),
        _ => {}
    }
    v
}

pub fn report_path() -> PathBuf {
    state_dir().join("report.json")
}

pub fn save_report(r: &Report) -> anyhow::Result<()> {
    let p = report_path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    // Growth history: one sample per save (thinned), and the summary rides along in the file.
    crate::growth::record(r);
    let mut with_growth;
    let r = match crate::growth::summary(r) {
        Some(g) => {
            with_growth = r.clone();
            with_growth.growth = Some(g);
            &with_growth
        }
        None => r,
    };
    crate::util::replace_file(&p, serde_json::to_vec(r)?)?;
    Ok(())
}

/// Saves the report; when that fails (a full disk, most often) the report says so in its
/// warnings instead. The scan still answers and a guard still cleans: failing here would
/// stop poo when the disk is full, the moment it is needed most.
pub fn save_or_warn(r: &mut Report) {
    if let Err(e) = save_report(r) {
        r.warnings.push(format!("Could not save this scan ({}); poo works from it, and the next scan saves again", e));
    }
}

pub fn load_report() -> Option<Report> {
    let data = std::fs::read(report_path()).ok()?;
    let r: Report = serde_json::from_slice(&data).ok()?;
    (r.schema == SCHEMA).then_some(r)
}

// ---------------------------------------------------------------------------
// Providers, split by cost so incremental scans can reuse the slow ones.
// ---------------------------------------------------------------------------

fn cheap_providers(cat: &Catalog, devices_json: Option<&Value>) -> Vec<Raw> {
    let mut out = cheap_providers_except_simulators(cat);
    out.extend(simulator_device_items(cat, devices_json));
    out
}

fn simulator_device_items(cat: &Catalog, devices_json: Option<&Value>) -> Vec<Raw> {
    let mut out = vec![];
    for r in rule_with_provider(cat, "simulator-devices") {
        out.extend(providers::simulator_devices(r, devices_json));
    }
    for r in out.iter_mut() {
        r.origin = "provider".into();
    }
    out
}

fn cheap_providers_except_simulators(cat: &Catalog) -> Vec<Raw> {
    let mut out = vec![];
    for r in rule_with_provider(cat, "xcode-derived-data") {
        out.extend(providers::xcode_derived_data(r));
    }
    for r in rule_with_provider(cat, "versions") {
        out.extend(providers::versions(r));
    }
    for r in out.iter_mut() {
        r.origin = "provider".into();
    }
    out
}

/// Leftovers of removed apps. Slow to list, but they claim their paths before path rules do.
fn app_leftover_items(cat: &Catalog) -> Vec<Raw> {
    let mut out = vec![];
    let leftovers = rule_with_provider(cat, "app-leftovers");
    if !leftovers.is_empty() {
        let installed = providers::installed_bundle_ids();
        for r in leftovers {
            out.extend(providers::app_leftovers(r, &installed));
        }
    }
    for r in out.iter_mut() {
        r.origin = "slow".into();
    }
    out
}

/// How long a scan waits for the slow providers, which run at once while it does other
/// work. One that misses keeps its last results; its command still ends on its own timeout.
pub(crate) const SLOW_CAP: std::time::Duration = std::time::Duration::from_secs(20);

/// Where the slow runner gets simulator devices from.
enum Devices {
    /// Already asked.
    Known(Option<Value>),
    /// Ask simctl (and hand the answer back for the device items).
    Ask,
    /// Not needed.
    Skip,
}

enum SlowMsg {
    Devices(Option<Value>),
    Done(usize, Result<Vec<Raw>, String>),
}

/// Docker, Homebrew, simulator runtimes, snapshots, app leftovers and exec rules: they
/// shell out, so each runs on its own thread and results are reused for a while.
struct SlowRun {
    rx: std::sync::mpsc::Receiver<SlowMsg>,
    /// Per job: a label and the rules whose items it lists.
    jobs: Vec<(String, Vec<String>)>,
    deadline: Instant,
    wants_devices: bool,
    brew: Option<usize>,
    /// Jobs not started (Homebrew unchanged): they keep their last results.
    skipped: Vec<usize>,
}

struct SlowOut {
    /// Fresh items, plus the last ones of jobs that missed the cap (origin "slow").
    raws: Vec<Raw>,
    warnings: Vec<String>,
    /// `None` when simctl did not answer in time (or was not asked).
    devices: Option<Option<Value>>,
    /// Homebrew was asked and answered.
    brew_answered: bool,
}

/// Starts the slow providers. `providers` runs the slow provider rules, `leftovers` the app
/// leftover rules; `skip_brew` keeps Homebrew's last answer.
fn start_slow(cat: &Catalog, devices: Devices, providers: bool, leftovers: bool, skip_brew: bool) -> SlowRun {
    use std::sync::mpsc::channel;
    let (tx, rx) = channel();
    let mut jobs: Vec<(String, Vec<String>)> = vec![];
    let mut brew = None;
    let mut skipped: Vec<usize> = vec![];
    let wants_devices = matches!(devices, Devices::Ask);
    // Runtimes need the device list, so they follow simctl on its thread.
    let runtimes: Vec<Rule> = if providers { rule_with_provider(cat, "simulator-runtimes").into_iter().cloned().collect() } else { vec![] };
    let runtime_jobs: Vec<usize> = runtimes
        .iter()
        .map(|r| {
            jobs.push((r.id.clone(), vec![r.id.clone()]));
            jobs.len() - 1
        })
        .collect();
    if wants_devices || !runtimes.is_empty() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let v = match devices {
                Devices::Known(v) => v,
                Devices::Ask => {
                    let v = providers::simctl_devices();
                    let _ = tx.send(SlowMsg::Devices(v.clone()));
                    v
                }
                Devices::Skip => None,
            };
            for (r, i) in runtimes.iter().zip(runtime_jobs) {
                let _ = tx.send(SlowMsg::Done(i, Ok(providers::simulator_runtimes(r, v.as_ref()))));
            }
        });
    }
    type Job = Box<dyn FnOnce() -> Result<Vec<Raw>, String> + Send>;
    let spawn = |jobs: &mut Vec<(String, Vec<String>)>, label: String, rules: Vec<String>, f: Job| {
        jobs.push((label, rules));
        let (i, tx) = (jobs.len() - 1, tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(SlowMsg::Done(i, f()));
        });
        i
    };
    if providers {
        for r in rule_with_provider(cat, "docker").into_iter().cloned() {
            spawn(&mut jobs, r.id.clone(), vec![r.id.clone()], Box::new(move || Ok(providers::docker(&r))));
        }
        for r in rule_with_provider(cat, "homebrew").into_iter().cloned() {
            if !skip_brew {
                brew = Some(spawn(&mut jobs, r.id.clone(), vec![r.id.clone()], Box::new(move || Ok(providers::homebrew(&r)))));
            } else {
                // Nothing to ask: the last answer stands, as for a job that missed the cap.
                jobs.push((r.id.clone(), vec![r.id.clone()]));
                skipped.push(jobs.len() - 1);
            }
        }
        for r in rule_with_provider(cat, "snapshots").into_iter().cloned() {
            spawn(&mut jobs, r.id.clone(), vec![r.id.clone()], Box::new(move || Ok(providers::snapshots::snapshots(&r))));
        }
        for r in rule_with_provider(cat, "exec").into_iter().cloned() {
            let id = r.id.clone();
            spawn(&mut jobs, r.id.clone(), vec![r.id.clone()], Box::new(move || providers::exec(&r).map_err(|e| format!("rule `{}`: {}", id, e))));
        }
    }
    if leftovers {
        let rules: Vec<Rule> = rule_with_provider(cat, "app-leftovers").into_iter().cloned().collect();
        if !rules.is_empty() {
            let ids = rules.iter().map(|r| r.id.clone()).collect();
            spawn(
                &mut jobs,
                "app leftovers".into(),
                ids,
                Box::new(move || {
                    let installed = providers::installed_bundle_ids();
                    Ok(rules.iter().flat_map(|r| providers::app_leftovers(r, &installed)).collect())
                }),
            );
        }
    }
    SlowRun { rx, jobs, deadline: Instant::now() + SLOW_CAP, wants_devices, brew, skipped }
}

impl SlowRun {
    /// Waits for the jobs until the cap. `previous` gives the last items, asked only when
    /// some job has to keep them.
    fn collect(self, started: &Instant, previous: impl FnOnce() -> Vec<Raw>) -> SlowOut {
        let mut done: Vec<Option<Result<Vec<Raw>, String>>> = self.jobs.iter().map(|_| None).collect();
        let mut pending = self.jobs.len() - self.skipped.len();
        let mut devices = None;
        while pending > 0 || (self.wants_devices && devices.is_none()) {
            let left = self.deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(SlowMsg::Devices(v)) => devices = Some(v),
                Ok(SlowMsg::Done(i, r)) => {
                    trace(started, &format!("slow: {} answered", self.jobs[i].0));
                    done[i] = Some(r);
                    pending -= 1;
                }
                // Past the cap, or every job ended (one that panicked sends nothing).
                Err(_) => break,
            }
        }
        let mut out = SlowOut { raws: vec![], warnings: vec![], devices, brew_answered: false };
        let mut keep: HashSet<&str> = HashSet::new();
        for (i, d) in done.into_iter().enumerate() {
            match d {
                Some(Ok(raws)) => {
                    out.raws.extend(raws);
                    out.brew_answered |= Some(i) == self.brew;
                }
                Some(Err(e)) => out.warnings.push(e),
                None => {
                    if !self.skipped.contains(&i) {
                        trace(started, &format!("slow: {} missed the cap, kept its last results", self.jobs[i].0));
                    }
                    keep.extend(self.jobs[i].1.iter().map(|s| s.as_str()));
                }
            }
        }
        if !keep.is_empty() {
            out.raws.extend(previous().into_iter().filter(|r| r.origin == "slow" && keep.contains(r.rule.as_str())));
        }
        for r in out.raws.iter_mut() {
            r.origin = "slow".into();
        }
        out
    }
}

/// What `brew cleanup -n` reports depends on: the versions of formulae and casks installed.
/// Empty when Homebrew is not found.
fn brew_signature() -> String {
    if isolated() {
        return String::new();
    }
    let Some(brew) = crate::util::which("brew") else { return String::new() };
    let Some(prefix) = brew.parent().and_then(|b| b.parent()) else { return String::new() };
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(windows)]
    use crate::windows::MetadataExt;
    // Nanoseconds: an install in the same second as the last scan still changes it.
    let stamp = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| (m.mtime(), m.mtime_nsec()));
    let mut sig: Vec<(String, (i64, i64))> = vec![];
    for d in ["Cellar", "Caskroom"] {
        let dir = prefix.join(d);
        let Some(t) = stamp(&dir) else { continue };
        sig.push((d.to_string(), t));
        let mut es: Vec<(String, (i64, i64))> =
            read_entries_lite(&dir).into_iter().filter_map(|e| Some((format!("{}/{}", d, e.name), stamp(&e.path)?))).collect();
        es.sort();
        sig.extend(es);
    }
    if sig.is_empty() {
        return String::new();
    }
    crate::util::short_hash(&serde_json::json!(sig).to_string())
}

// ---------------------------------------------------------------------------
// Scan index and incremental rescans
// ---------------------------------------------------------------------------

const INDEX_VERSION: u32 = 3;
/// Slow providers (Docker, Homebrew, app leftovers, runtimes) are reused this long.
const SLOW_TTL: i64 = 15 * 60;
/// A full walk at least this often catches anything the journal cannot tell.
const FULL_EVERY: i64 = 24 * 3600;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Index {
    pub version: u32,
    pub fingerprint: String,
    pub event_id: u64,
    #[serde(default)]
    journal: Option<[u8; 16]>,
    pub full_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    containers: containers::Checks,
    pub roots: Vec<PathBuf>,
    pub raws: Vec<Raw>,
    pub projects: Vec<FoundProject>,
    /// Local refs can change without an event in any of the linked checkouts.
    #[serde(default)]
    pub worktree_refs: HashMap<PathBuf, String>,
    #[serde(default)]
    pub next_pr_check: Option<i64>,
    pub slow_at: i64,
    /// Sizes of big folders, so rescans re-measure only changed branches.
    #[serde(default)]
    pub dirs: Vec<(PathBuf, Sized)>,
    /// `fingerprint` part by part, so a full walk can say which part changed.
    #[serde(default)]
    pub parts: std::collections::BTreeMap<String, String>,
    /// Rules that need Full Disk Access and had it. Not in the fingerprint: scans run from
    /// the app, a terminal and launchd see different access, and each would otherwise
    /// throw away the others' index.
    #[serde(default)]
    pub gated_on: Vec<String>,
    /// Why the last full walk happened instead of an incremental scan.
    #[serde(default)]
    pub full_reason: String,
    /// `brew_signature()` when Homebrew last answered: unchanged, it is not asked again.
    #[serde(default)]
    pub brew_sig: String,
}

fn index_path() -> PathBuf {
    state_dir().join("index.json")
}

pub fn save_index(idx: &Index) {
    let p = index_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    if let Ok(data) = serde_json::to_vec(idx) {
        let _ = crate::util::replace_file(&p, data);
    }
}

pub fn load_index() -> Option<Index> {
    serde_json::from_slice(&std::fs::read(index_path()).ok()?).ok()
}

/// Drops cleaned paths from the index so the next incremental scan does not resurrect them.
pub fn forget_in_index(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    // After a scan that is saving its index, not before it (which would bring them back).
    let _lock = match scan_turn(false) {
        ScanTurn::Go(lock) => lock,
        ScanTurn::Done(_) => unreachable!("never reuses"),
    };
    if let Some(mut idx) = load_index() {
        let gone = |r: &Raw| {
            let p = r.path.to_string_lossy();
            paths.iter().any(|g| p == g.as_str() || p.starts_with(&format!("{}/", g)))
        };
        if idx.raws.iter().any(|r| r.origin == "slow" && gone(r)) {
            idx.slow_at = 0;
            idx.brew_sig.clear();
        }
        idx.raws.retain(|r| !gone(r));
        save_index(&idx);
    }
}

/// Changes to rules, roots or scan settings invalidate the index. Hashed part by part.
///
/// A rule that needs Full Disk Access counts as the config leaves it, not as this process's
/// access makes it: the app, a terminal and launchd jobs differ in access, and the rules
/// it gates are path rules and leftovers, which incremental scans list afresh anyway.
fn fingerprint_parts(cfg: &Config, cat: &Catalog, roots: &[PathBuf]) -> std::collections::BTreeMap<String, String> {
    let rules: Vec<(&str, &RuleSpec)> = cat.rules.iter().map(|r| (r.id.as_str(), &r.spec)).collect();
    let enabled: Vec<(&str, bool)> = cat.rules.iter().map(|r| (r.id.as_str(), configured_enabled(cfg, r))).collect();
    let parts = [
        ("v", serde_json::json!(crate::VERSION)),
        ("rules", serde_json::json!(rules)),
        ("enabled", serde_json::json!(enabled)),
        ("roots", serde_json::json!(roots)),
        ("homes", serde_json::json!(cat.worktree_homes)),
        ("depth", serde_json::json!(cfg.scan.max_depth)),
        ("exclude", serde_json::json!(cfg.scan.exclude)),
        ("pr_lookup", serde_json::json!(providers::prs::PrCache::enabled(cfg.scan.pr_lookup))),
        ("backup", serde_json::json!([cfg.backup.config_files, cfg.backup.ignored_data, cfg.backup.stash_dirty, cfg.backup.max_file_bytes, cfg.backup.max_total_bytes])),
        // An isolated scan finds less; it must not seed a normal scan's index, or the reverse.
        ("isolated", serde_json::json!(isolated())),
    ];
    parts.into_iter().map(|(k, v)| (k.to_string(), crate::util::short_hash(&v.to_string()))).collect()
}

fn fingerprint_of(parts: &std::collections::BTreeMap<String, String>) -> String {
    crate::util::short_hash(&serde_json::json!(parts).to_string())
}

/// Whether a rule is on, with Full Disk Access assumed for the rules gated on it.
fn configured_enabled(cfg: &Config, r: &Rule) -> bool {
    if !r.needs_permission {
        return r.enabled;
    }
    !cfg.disabled_rules.contains(&r.id) && cfg.rule_overrides.get(&r.id).and_then(|o| o.enabled).unwrap_or(true)
}

/// Rules gated on Full Disk Access that this process runs.
fn gated_on(cat: &Catalog) -> Vec<String> {
    cat.rules.iter().filter(|r| r.needs_permission && r.enabled).map(|r| r.id.clone()).collect()
}

/// Why the last incremental scan in this process gave up, for the full walk's index.
static FULL_REASON: Mutex<Option<String>> = Mutex::new(None);

/// Records why an incremental scan falls back to a full walk (`POO_TRACE=1` prints it).
fn full_walk_because(started: &Instant, reason: String) -> Option<Report> {
    trace(started, &format!("full walk: {}", reason));
    *FULL_REASON.lock().unwrap() = Some(reason);
    None
}

fn access_warnings(cat: &Catalog) -> Vec<String> {
    let gated = cat.rules.iter().filter(|r| r.needs_permission && !r.enabled).count();
    if gated > 0 && !crate::util::has_full_disk_access() {
        return vec![format!(
            "{} rules (browser profiles, Mail, Messages, app containers) are off until poo has Full Disk Access: System Settings > Privacy & Security > Full Disk Access",
            gated
        )];
    }
    vec![]
}

/// Where a default scan walks: configured (or detected) roots, mod roots and agent worktree
/// homes, canonical and without nesting. The bool says the roots were detected.
pub fn scan_roots(cfg: &Config, cat: &Catalog) -> (Vec<PathBuf>, Vec<(PathBuf, String)>, bool) {
    let (mut roots, detected) = cfg.effective_roots();
    roots.extend(cat.roots.iter().map(|r| expand(r)).filter(|p| p.is_dir()));
    let homes: Vec<(PathBuf, String)> = cat
        .worktree_homes
        .iter()
        .map(|h| (expand(&h.path), h.agent.clone()))
        .filter(|(p, _)| p.is_dir())
        .collect();
    roots.extend(homes.iter().map(|(p, _)| p.clone()));
    let roots = dedupe_roots(roots.into_iter().filter_map(|r| crate::util::canonicalize(&r).ok()).collect());
    (roots, homes, detected)
}

/// Folders the file-change journal is read for.
pub fn watch_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut w = vec![home()];
    if let Ok(t) = std::env::var("TMPDIR") {
        if let Ok(c) = crate::util::canonicalize(t) {
            w.push(c);
        }
    }
    for r in roots {
        if !r.starts_with(home()) {
            w.push(r.clone());
        }
    }
    w
}

/// FSEvents reports /private/var/...; poo may know the same folder as /var/...
pub fn path_forms(p: &Path) -> Vec<PathBuf> {
    let s = p.to_string_lossy();
    let mut v = vec![p.to_path_buf()];
    for (a, b) in [("/private/var/", "/var/"), ("/private/tmp/", "/tmp/")] {
        if let Some(rest) = s.strip_prefix(a) {
            v.push(PathBuf::from(format!("{}{}", b, rest)));
        }
    }
    v
}

pub fn nearest_known(p: &Path, known: &HashSet<PathBuf>) -> Option<PathBuf> {
    for form in path_forms(p) {
        for a in form.ancestors() {
            if known.contains(a) {
                return Some(a.to_path_buf());
            }
        }
    }
    None
}

/// Rescans using the index and the FSEvents journal. None when a full scan is needed.
pub fn scan_incremental(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> Option<Report> {
    in_scan_pool(cfg, opts, || scan_incremental_in(cfg, cat, opts))
}

fn scan_incremental_in(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> Option<Report> {
    let started = Instant::now();
    if opts.roots.is_some() || opts.no_providers || opts.roots_only {
        return full_walk_because(&started, "partial scan (roots or providers chosen)".into());
    }
    let Some(idx) = load_index() else { return full_walk_because(&started, "no index".into()) };
    if idx.version != INDEX_VERSION {
        return full_walk_because(&started, format!("index version {} (now {})", idx.version, INDEX_VERSION));
    }
    if now() - idx.full_at > FULL_EVERY {
        return full_walk_because(&started, format!("last full walk {}h ago", (now() - idx.full_at) / 3600));
    }
    // Same roots and rules as when the index was built.
    let (roots, homes, detected) = scan_roots(cfg, cat);
    let parts = fingerprint_parts(cfg, cat, &roots);
    if fingerprint_of(&parts) != idx.fingerprint {
        let changed: Vec<&str> = parts.iter().filter(|(k, v)| idx.parts.get(*k) != Some(v)).map(|(k, _)| k.as_str()).collect();
        let what = if idx.parts.is_empty() { "index from an older poo".to_string() } else { changed.join(", ") };
        return full_walk_because(&started, format!("settings changed: {}", what));
    }
    trace(&started, "load");
    let journal = crate::fsevents::data_journal();
    if journal.is_none() || journal != idx.journal {
        return full_walk_because(&started, "file-change journal changed or unavailable".into());
    }
    let new_id = crate::fsevents::current_id();
    // The journal replay mostly waits on fseventsd: meanwhile, do the work that does not
    // depend on what changed.
    let since = idx.event_id;
    if since == 0 || since > new_id {
        return full_walk_because(&started, "invalid file-change journal position".into());
    }
    let wroots = watch_roots(&roots);
    let (changes, all_candidates, cheap_base, procs_list) = std::thread::scope(|s| {
        let replay = s.spawn(|| crate::fsevents::changes_since(&wroots, since, new_id, std::time::Duration::from_secs(20)));
        let (candidates, (cheap, procs_list)) = rayon::join(
            || path_candidates(cat),
            || rayon::join(|| cheap_providers_except_simulators(cat), procs::list),
        );
        (replay.join().ok().flatten(), candidates, cheap, procs_list)
    });
    let Some(changes) = changes else {
        return full_walk_because(&started, "file-change journal did not answer in time".into());
    };
    if changes.lost || crate::fsevents::data_journal() != journal {
        return full_walk_because(&started, "file-change journal lost events".into());
    }
    trace(&started, "replay");
    let gated = gated_on(cat);
    let mut checks = if gated == idx.gated_on { idx.containers } else { containers::Checks::default() };
    checks.invalidate(&changes);
    let state = state_dir();
    let changed: Vec<PathBuf> = changes.paths.into_iter().filter(|p| !p.starts_with(&state)).collect();
    if let Some(d) = changes.rescan_dirs.iter().find(|d| roots.iter().any(|r| d.starts_with(r) || r.starts_with(d))) {
        return full_walk_because(&started, format!("file-change journal asks to rescan {}", d.display()));
    }
    if let Some(cb) = &opts.on_progress {
        cb(&Progress { phase: "updating".into(), detail: format!("{} changed folders", changed.len()), files: 0, bytes: 0, items: idx.raws.len(), elapsed_ms: started.elapsed().as_millis() as u64 });
    }

    let ctx = SizeCtx::recording(idx.dirs.iter().cloned().collect());
    let old_dirs = idx.dirs;
    let mut raws = idx.raws;
    // A process without Full Disk Access drops what a process with it found, and one that
    // gained rules asks the slow providers (app leftovers) again.
    let off: HashSet<&str> = cat.rules.iter().filter(|r| !r.enabled).map(|r| r.id.as_str()).collect();
    raws.retain(|r| !off.contains(r.rule.as_str()));
    let gained_access = gated.iter().any(|g| !idx.gated_on.contains(g));
    // Slow providers: reuse until their TTL runs out. They run on their own threads while
    // changed items are re-measured.
    // simctl is slow to ask: only when simulators changed on disk, or with the slow providers.
    let refresh_slow = now() - idx.slow_at > SLOW_TTL || gained_access;
    let sim_root = home().join("Library/Developer/CoreSimulator");
    let sim_rules: HashSet<String> = rule_with_provider(cat, "simulator-devices").iter().map(|r| r.id.clone()).collect();
    let refresh_sims = !sim_rules.is_empty() && (refresh_slow || changed.iter().any(|c| c.starts_with(&sim_root)));
    let needs_simctl = refresh_sims || (refresh_slow && !rule_with_provider(cat, "simulator-runtimes").is_empty());
    // Homebrew's answer only changes with what is installed.
    let brew_sig = if refresh_slow { brew_signature() } else { String::new() };
    let skip_brew = !brew_sig.is_empty() && brew_sig == idx.brew_sig;
    let slow_run = (refresh_slow || needs_simctl)
        .then(|| start_slow(cat, if needs_simctl { Devices::Ask } else { Devices::Skip }, refresh_slow, refresh_slow, skip_brew));
    let mut projects = idx.projects;
    // Gone items drop out. A removed folder shows up as a change in one of its ancestors,
    // so only items below a changed folder need a look.
    let changed_set: HashSet<PathBuf> = changed.iter().flat_map(|c| path_forms(c)).collect();
    let maybe_gone: Vec<bool> = raws
        .par_iter()
        .map(|r| !r.is_virtual && r.path.ancestors().any(|a| changed_set.contains(a)) && std::fs::symlink_metadata(&r.path).is_err())
        .collect();
    let mut gone_iter = maybe_gone.into_iter();
    raws.retain(|_| !gone_iter.next().unwrap_or(false));
    trace(&started, "retain gone");
    let known: HashSet<PathBuf> = raws.iter().filter(|r| !r.is_virtual).map(|r| r.path.clone()).collect();
    let project_paths: HashSet<PathBuf> = projects.iter().map(|p| p.path.clone()).collect();

    // Folders the journal could not itemize (outside dev roots): measure what is inside afresh.
    let rescan: Vec<PathBuf> = changes.rescan_dirs.iter().flat_map(|d| path_forms(d)).collect();
    let fresh: HashSet<PathBuf> = known.iter().filter(|k| rescan.iter().any(|d| k.starts_with(d) || d.starts_with(k))).cloned().collect();
    // Changes inside an item make it dirty; others are structural.
    let mut dirty: HashSet<PathBuf> = fresh.clone();
    let mut outside: Vec<PathBuf> = vec![];
    for c in &changed {
        match nearest_known(c, &known) {
            Some(k) => {
                dirty.insert(k);
            }
            None => outside.push(c.clone()),
        }
    }

    // Discover new nested output before reusing the index.
    let mut gb = globset::GlobSetBuilder::new();
    for x in &cfg.scan.exclude {
        if let Ok(g) = globset::Glob::new(&expand(x).to_string_lossy()) {
            gb.add(g);
        }
    }
    let exclude_globs = gb.build().unwrap_or_else(|_| globset::GlobSet::empty());
    let artifacts: Vec<&Rule> = cat
        .enabled_rules()
        .filter(|r| r.kind == RuleKind::Artifact && !r.ignored)
        .collect();
    for raw in &raws {
        if raw.origin != "walk" || !dirty.contains(&raw.path) {
            continue;
        }
        let Some(rule) = cat.rule(&raw.rule) else { continue };
        // A folder that gained a fuzz corpus, a link or other non-cache
        // content may need a different rule, or may no longer be an item.
        if matches!(rule.provider.as_deref(), Some("go-build-cache" | "go-module-cache"))
            && !rule.still_matches_artifact(&raw.path)
        {
            return full_walk_because(&started, "Go cache layout changed".into());
        }
        if depth_of(rule) == 0 {
            continue;
        }
        let Some(dev) = crate::fsutil::dev_of(&raw.path) else {
            continue;
        };
        let nested_rules = nested_rules(rule, &artifacts);
        if artifacts_below(
            &read_entries_lite(&raw.path),
            &nested_rules,
            depth_of(rule),
            dev,
        )
        .iter()
        .any(|(p, _, _)| !known.contains(p) && !exclude_globs.is_match(p))
        {
            return full_walk_because(&started, "new nested artifact".into());
        }
    }

    if std::env::var_os("POO_TRACE").is_some() {
        for d in &dirty {
            let b = raws.iter().find(|r| &r.path == d).and_then(|r| r.sized.as_ref()).map_or(0, |s| s.0.bytes);
            eprintln!("dirty {} {}", crate::util::bytes(b), d.display());
        }
    }
    // Re-measure dirty items, excluding other items nested inside them.
    let known_index = PathIndex::new(known.iter().map(|k| k.as_path()));
    let descendants = |p: &Path| -> HashSet<PathBuf> { known_index.below(p).map(|o| o.to_path_buf()).collect() };
    trace(&started, "dirty sets");
    let mut changed_in: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for c in &changed {
        if let Some(k) = nearest_known(c, &known) {
            let form = path_forms(c).into_iter().find(|f| f.starts_with(&k)).unwrap_or_else(|| c.clone());
            changed_in.entry(k).or_default().push(form);
        }
    }
    let resize = |path: &Path, exclude: &HashSet<PathBuf>| {
        let below: Vec<&Path> = changed_in.get(path).map(|v| v.iter().map(|p| p.as_path()).collect()).unwrap_or_default();
        let t = Instant::now();
        let sized = if fresh.contains(path) {
            ctx.size_path(path, exclude)
        } else {
            ctx.size_path_delta(path, exclude, &below)
        };
        if std::env::var_os("POO_TRACE").is_some() {
            eprintln!("resized {:>5} ms  {} changed  {}", t.elapsed().as_millis(), below.len(), path.display());
        }
        sized
    };
    raws.par_iter_mut().for_each(|r| {
        // Global exclusions aren't final until providers and path rules agree.
        // A provisional measurement would pollute the memo and consume hard links.
        if r.is_virtual || !dirty.contains(&r.path) || matches!(r.origin.as_str(), "worktree" | "global") {
            return;
        }
        if refresh_slow && r.origin == "slow" {
            // The provider may drop this item or hand it to a path rule.
            // Even if it times out and keeps the old row, size the final
            // owner once so a discarded walk never consumes its hard links.
            r.sized = None;
            r.last_used = None;
            return;
        }
        if let Some(s) = resize(&r.path, &descendants(&r.path)) {
            r.sized = Some(s);
            r.last_used = None;
        }
    });

    trace(&started, "resize");
    // Structural changes in dev roots: new build folders, new checkouts.
    let current = Mutex::new(String::new());
    let mut exclude: HashSet<PathBuf> = known.clone();
    exclude.insert(home().join("Library"));
    exclude.insert(home().join("OrbStack"));
    exclude.insert(home().join(".Trash"));
    let walker = Walker {
        cat,
        rules: cat.enabled_rules().filter(|r| r.kind == RuleKind::Artifact).collect(),
        ignored_rule: rule_with_provider(cat, "git-ignored").into_iter().next(),
        ctx: &ctx,
        exclude,
        exclude_globs,
        max_depth: cfg.scan.max_depth,
        items: Mutex::new(vec![]),
        projects: Mutex::new(vec![]),
        known_worktrees: Mutex::new(HashSet::new()),
        homes: homes.clone(),
        dirs: AtomicUsize::new(0),
        current: &current,
        known_projects: project_paths.clone(),
    };
    let mut proj_sorted: Vec<PathBuf> = project_paths.iter().cloned().collect();
    proj_sorted.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    let mut ctx_cache: HashMap<PathBuf, Arc<ProjCtx>> = HashMap::new();
    let mut touched_projects: HashMap<PathBuf, (i64, bool)> = HashMap::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    for d in &outside {
        let d = path_forms(d).into_iter().find(|f| roots.iter().any(|r| f.starts_with(r))).unwrap_or_else(|| d.clone());
        if !roots.iter().any(|r| d.starts_with(r)) || !seen_dirs.insert(d.clone()) {
            continue;
        }
        let proj = proj_sorted.iter().find(|p| d.starts_with(p)).cloned();
        if let Some(p) = &proj {
            let in_git = d.strip_prefix(p).map_or(false, |rel| rel.components().next().map_or(false, |c| c.as_os_str() == ".git"));
            // Edits count as activity, deletions do not: newest file here, not the folder's mtime.
            let newest_file = read_entries_lite(&d).iter().filter(|e| !e.is_dir && e.name != ".DS_Store").map(|e| e.mtime).max().unwrap_or(0);
            let e = touched_projects.entry(p.clone()).or_insert((0, false));
            e.0 = e.0.max(newest_file);
            e.1 |= in_git;
            if in_git {
                continue;
            }
        }
        if !d.is_dir() {
            continue;
        }
        let pctx = proj.map(|p| {
            ctx_cache
                .entry(p.clone())
                .or_insert_with(|| {
                    let ignored = if walker.ignored_rule.is_some() { git::ignored_dirs(&p).into_iter().collect() } else { HashSet::new() };
                    Arc::new(ProjCtx { path: p.clone(), ignored })
                })
                .clone()
        });
        walker.visit_shallow(&d, &known, pctx);
    }
    let new_raws = walker.items.into_inner().unwrap();
    let new_projects = walker.projects.into_inner().unwrap();
    // Several changed folders can lead to the same new checkout: keep the first sighting.
    let mut added: HashSet<PathBuf> = HashSet::new();
    for r in new_raws {
        if !known.contains(&r.path) && added.insert(r.path.clone()) {
            raws.push(r);
        }
    }
    let mut added: HashSet<PathBuf> = HashSet::new();
    for p in new_projects {
        if !project_paths.contains(&p.path) && added.insert(p.path.clone()) {
            projects.push(p);
        }
    }
    for p in projects.iter_mut() {
        if let Some((t, git_touched)) = touched_projects.get(&p.path) {
            let git_t = if *git_touched { git::last_activity(&p.path) } else { None };
            p.last_activity = Some(p.last_activity.unwrap_or(0).max(*t).max(git_t.unwrap_or(0)));
        }
    }

    trace(&started, "structural");
    let mut slow_at = idx.slow_at;
    let mut brew_sig_now = idx.brew_sig;
    let mut warnings: Vec<String> = cat.errors.iter().map(|e| format!("mod error: {}", e)).collect();
    let slow = slow_run.map(|run| run.collect(&started, || raws.clone()));
    // Without an answer from simctl, the device items from last time stand.
    let devices_json: Option<Option<Value>> = slow.as_ref().and_then(|o| o.devices.clone());
    if let Some(slow) = slow.filter(|_| refresh_slow) {
        let old_slow: HashMap<(String, PathBuf), Raw> = raws.iter().filter(|r| r.origin == "slow").map(|r| ((r.rule.clone(), r.path.clone()), r.clone())).collect();
        if slow.brew_answered {
            brew_sig_now = brew_sig;
        }
        let warn = slow.warnings;
        let slow: Vec<Raw> = slow
            .raws
            .into_par_iter()
            .map(|mut r| {
                if r.sized.is_none() && !r.is_virtual {
                    match old_slow.get(&(r.rule.clone(), r.path.clone())) {
                        Some(old) if !dirty.contains(&r.path) => r.sized = old.sized.clone(),
                        _ => r.sized = ctx.size_path(&r.path, &HashSet::new()),
                    }
                }
                r
            })
            .collect();
        raws.retain(|r| r.origin != "slow");
        raws.extend(slow);
        warnings.extend(warn);
        slow_at = now();
    }

    trace(&started, "slow");
    // Global locations: cheap to list again; reuse sizes of unchanged ones.
    let mut cheap = cheap_base;
    if let (true, Some(devices)) = (refresh_sims, &devices_json) {
        cheap.extend(simulator_device_items(cat, devices.as_ref()));
    } else {
        cheap.extend(raws.iter().filter(|r| r.origin == "provider" && sim_rules.contains(&r.rule)).cloned());
    }
    trace(&started, "cheap providers");
    let mut provider_paths: HashSet<PathBuf> = cheap.iter().filter(|r| !r.is_virtual).map(|r| r.path.clone()).collect();
    provider_paths.extend(raws.iter().filter(|r| r.origin == "slow" && !r.is_virtual).map(|r| r.path.clone()));
    let candidates: Vec<_> = all_candidates.into_iter().filter(|(p, _, _)| !provider_paths.contains(p)).collect();
    let mut claimed: HashSet<PathBuf> = candidates.iter().map(|(p, _, _)| p.clone()).collect();
    claimed.extend(provider_paths.iter().cloned());
    let old_global: HashMap<PathBuf, Raw> = raws.iter().filter(|r| r.origin == "global").map(|r| (r.path.clone(), r.clone())).collect();
    let old_provider: HashMap<(String, PathBuf), Raw> = raws.iter().filter(|r| r.origin == "provider").map(|r| ((r.rule.clone(), r.path.clone()), r.clone())).collect();
    raws.retain(|r| r.origin != "global" && r.origin != "provider");
    let all_claimed = PathIndex::new(claimed.iter().map(|p| p.as_path()));
    trace(&started, "candidates");
    let globals: Vec<_> = candidates
        .par_iter()
        .filter_map(|(path, rule, _)| {
            // Reuse the old size unless an item appeared inside it since: that one is counted
            // on its own now (a new DerivedData folder in a tool's cache).
            let excl: HashSet<PathBuf> = all_claimed.below(path).map(|p| p.to_path_buf()).collect();
            // The same children left out as last time, too: one that is no longer an item
            // counts here again.
            if let Some(old) = old_global.get(path).filter(|old| {
                old.rule == rule.id && excl.iter().all(|p| known.contains(p)) && old.sized_without.len() == excl.len()
                    && old.sized_without.iter().all(|p| excl.contains(p))
            }) {
                let mut raw = old.clone();
                if dirty.contains(path) {
                    raw.sized = Some(resize(path, &excl)?);
                    raw.last_used = None;
                }
                return Some((raw, false));
            }
            let sized = ctx.size_path(path, &excl)?;
            let raw = Raw { path: path.clone(), name: path_label(path, rule), rule: rule.id.clone(), sized: Some(sized),
                sized_without: sorted(excl), disjoint: true, origin: "global".into(), ..Default::default() };
            Some((raw, true))
        })
        .collect();
    for (raw, new_scope) in globals {
        if new_scope {
            dirty.insert(raw.path.clone());
        }
        raws.push(raw);
    }
    let providers_now: Vec<Raw> = cheap
        .into_par_iter()
        .map(|mut r| {
            if r.sized.is_none() && !r.is_virtual {
                match old_provider.get(&(r.rule.clone(), r.path.clone())) {
                    Some(old) if old.sized.is_some() => r.sized = old.sized.clone(),
                    _ => r.sized = ctx.size_path(&r.path, &HashSet::new()),
                }
            }
            r
        })
        .collect();
    raws.extend(providers_now);


    trace(&started, "globals");
    // Declared outputs: hints change without the folders changing, so ask again every time.
    let old_declared: HashMap<PathBuf, Raw> = raws.iter().filter(|r| r.origin == "hint").map(|r| (r.path.clone(), r.clone())).collect();
    raws.retain(|r| r.origin != "hint");
    add_declared_outputs(cat, &projects, &mut raws, &ctx, &old_declared);
    // Git keeps linked checkout metadata under the main store, which the
    // filesystem journal may never see. A changed registration also changes
    // how the walker should treat every artifact under that checkout.
    let updated = projects.par_iter_mut()
        .filter(|p| matches!(p.kind.as_str(), "worktree" | "orphan" | "submodule") && p.path.exists())
        .map(|p| {
            if !std::fs::symlink_metadata(p.path.join(".git")).is_ok_and(|m| m.is_file()) {
                return Err(());
            }
            let old = p.clone();
            p.read_gitfile();
            if old.kind != p.kind || old.git_dir != p.git_dir || old.repo != p.repo {
                return Err(());
            }
            p.last_activity = p.last_activity.max(git::last_activity(&p.path));
            let changed = old.branch != p.branch || old.head != p.head || old.locked != p.locked || old.last_activity != p.last_activity;
            Ok(changed.then(|| p.path.clone()))
        }).collect::<Result<Vec<_>, ()>>();
    let Ok(updated) = updated else {
        return full_walk_because(&started, "worktree registration changed".into());
    };
    dirty.extend(updated.into_iter().flatten());
    // Worktrees: recompute the ones with changes inside, refresh nested sizes of the rest.
    let wt_rule = rule_with_provider(cat, "git-worktrees").into_iter().next();
    let refs = if wt_rule.is_some() { worktree_refs(&projects) } else { HashMap::new() };
    let refresh_prs = idx.next_pr_check.is_some_and(|next| now() >= next || now() < idx.updated_at);
    let mut next_pr_check = idx.next_pr_check.filter(|_| !refresh_prs);
    let existing_wt: HashSet<PathBuf> = raws.iter().filter(|r| r.origin == "worktree").map(|r| r.path.clone()).collect();
    let need: Vec<FoundProject> = projects
        .iter()
        .filter(|p| p.kind == "worktree" || p.kind == "orphan")
        .filter(|p| !existing_wt.contains(&p.path) || dirty.contains(&p.path) || touched_projects.contains_key(&p.path)
            || (p.kind == "worktree" && (refresh_prs || p.repo.as_ref().is_none_or(|repo| {
                !refs.contains_key(repo) || refs.get(repo) != idx.worktree_refs.get(repo)
            }))))
        .cloned()
        .collect();
    if let Some(rule) = wt_rule {
        if !need.is_empty() {
            let need_paths: HashSet<&Path> = need.iter().map(|p| p.path.as_path()).collect();
            raws.retain(|r| !(r.origin == "worktree" && need_paths.contains(r.path.as_path())));
            let (fresh, next) = worktree_items(rule, cat, &need, &raws, &ctx, cfg);
            next_pr_check = next_pr_check.into_iter().chain(next).min();
            raws.extend(fresh);
        }
        if raws.iter().any(|r| r.origin == "worktree") {
            let index = PathIndex::new(raws.iter().map(|r| r.path.as_path()));
            let nested_bytes: Vec<u64> = raws.iter().filter(|r| r.origin == "worktree").map(|r| {
                index.entries_below(&r.path).map(|(_, i)| &raws[i])
                    .filter(|child| child.origin != "worktree" && !child.is_virtual)
                    .filter_map(|child| child.sized.as_ref().map(|s| s.0.bytes)).sum()
            }).collect();
            for (r, b) in raws.iter_mut().filter(|r| r.origin == "worktree").zip(nested_bytes) {
                r.nested_bytes = b;
            }
        }
    }
    // Worktrees that are gone.
    raws.retain(|r| r.origin != "worktree" || r.path.exists());
    projects.retain(|p| p.path.exists());

    trace(&started, "worktrees");
    warnings.extend(access_warnings(cat));
    if detected {
        warnings.push(cfg.detected_roots_note());
    }
    let live: HashSet<&Path> = raws.iter().filter(|r| !r.is_virtual).map(|r| r.path.as_path()).collect();
    // Keep the measurements under a reused branch. Otherwise a single
    // sibling edit erases finer-grained measurements for the next scan.
    // New measurements take precedence if an item was subsequently rebuilt.
    let reused = std::mem::take(&mut *ctx.reused.lock().unwrap());
    let mut dirs = std::mem::take(&mut *ctx.big.lock().unwrap());
    dirs.extend(old_dirs
        .into_iter()
        .filter(|(p, _)| {
            let mut in_reused = false;
            for a in p.ancestors() {
                let was_owner = known.contains(a);
                let is_owner = live.contains(a);
                if was_owner || is_owner {
                    return was_owner && is_owner && (!dirty.contains(a) || in_reused);
                }
                in_reused |= reused.contains(a);
            }
            false
        }));
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.dedup_by(|a, b| a.0 == b.0);
    trim_breakdowns(&mut raws);
    let mut index = Index {
        version: INDEX_VERSION,
        containers: checks,
        fingerprint: idx.fingerprint,
        parts: idx.parts,
        gated_on: gated,
        full_reason: idx.full_reason,
        brew_sig: brew_sig_now,
        journal,
        event_id: new_id,
        full_at: idx.full_at,
        updated_at: now(),
        roots: roots.clone(),
        raws: raws.clone(),
        projects: projects.clone(),
        worktree_refs: refs,
        next_pr_check,
        slow_at,
        dirs,
    };
    warnings.extend(blocked_warnings());
    let mut report = build_report(cfg, cat, raws, projects, &procs_list, roots, warnings, started, opts, &mut index.containers, &index.dirs);
    trace(&started, "report");
    save_index(&index);
    trace(&started, "index");
    report.duration_ms = started.elapsed().as_millis() as u64;
    report.warnings.retain(|w| !w.is_empty());
    Some(report)
}

/// Incremental when possible, full otherwise.
pub fn scan_auto(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> Report {
    if !opts.full {
        if let Some(r) = scan_incremental(cfg, cat, opts) {
            return r;
        }
    }
    scan(cfg, cat, opts)
}

/// `scan_auto`, saved, one scan at a time: a scan that finished while this one waited
/// serves instead.
pub fn scan_auto_saved(cfg: &Config, cat: &Catalog, opts: &ScanOptions) -> anyhow::Result<Report> {
    let _lock = match scan_turn(reusable(opts)) {
        ScanTurn::Done(r) => return Ok(r),
        ScanTurn::Go(lock) => lock,
    };
    let mut r = scan_auto(cfg, cat, opts);
    save_or_warn(&mut r);
    Ok(r)
}

/// Whether another scan's report answers a scan with these options: not for a full walk
/// someone asked for, nor for a partial scan.
pub fn reusable(opts: &ScanOptions) -> bool {
    !opts.full && opts.roots.is_none() && !opts.no_providers && !opts.roots_only
}

/// Held while a scan runs and saves its report; released when dropped.
pub struct ScanLock(Option<std::fs::File>);

thread_local! {
    /// This thread holds the scan lock: a nested scan goes ahead instead of waiting on itself.
    static HOLDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Drop for ScanLock {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            // The holder note goes while the lock is still held, so it never names a scan
            // that finished (an older poo may take the lock next and write none).
            let _ = f.set_len(0);
            HOLDING.with(|h| h.set(false));
        }
    }
}

pub enum ScanTurn {
    /// Another scan saved a report while this one waited.
    Done(Report),
    /// Scan, and save the report before dropping the lock.
    Go(ScanLock),
}

/// A scan stuck this long (it should not be: every step has a timeout) is not waited for.
const SCAN_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// Who holds the scan lock: the process and when its scan started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanHolder {
    pub pid: u32,
    pub since: i64,
}

/// A scan is still running: the lock stayed taken for the whole wait, or an MCP call stopped
/// waiting for its update (`ops::report`).
#[derive(Debug, Clone)]
pub struct ScanBusy(pub Option<ScanHolder>);

impl std::fmt::Display for ScanBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(h) => write!(f, "a scan poo process {} started {} ago is still running", h.pid, crate::util::ago_secs(now() - h.since)),
            None => write!(f, "another poo scan is still running"),
        }
    }
}

impl std::error::Error for ScanBusy {}

fn lock_path() -> PathBuf {
    state_dir().join("scan.lock")
}

/// The scan holding the lock, as its holder wrote it, read without touching the lock. The
/// note is cleared before the lock is let go, so it never names a scan that finished; one
/// left by a process that crashed names a process that is gone and does not count. Older poo
/// versions take turns on the same lock without writing a note: then nobody is named.
pub fn scan_holder() -> Option<ScanHolder> {
    holder_in(&lock_path())
}

fn holder_in(path: &Path) -> Option<ScanHolder> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace();
    let h = ScanHolder { pid: it.next()?.parse().ok()?, since: it.next()?.parse().ok()? };
    alive(h.pid).then_some(h)
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    crate::windows::pid_alive(pid)
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Whether a scan holds the lock now, in any poo process (this one included), without
/// waiting. The shared lock it tries for an instant conflicts only with a scan's exclusive
/// one, and a scan that finds the lock taken waits its turn rather than giving up.
pub fn scan_running() -> bool {
    let Ok(f) = std::fs::File::open(lock_path()) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
    }
    #[cfg(windows)]
    {
        f.try_lock_shared().is_err()
    }
}

/// Takes the exclusive lock on `path`, waiting at most `wait`, and writes who holds it.
/// Ok(None): the file cannot be opened, so there is nothing to take turns on. The bool says
/// whether it had to wait.
fn lock_in(path: &Path, wait: std::time::Duration) -> Result<Option<(std::fs::File, bool)>, ScanBusy> {
    use std::io::{Seek, Write};
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path) else {
        return Ok(None);
    };
    let started = Instant::now();
    let mut waited = false;
    while !crate::util::try_lock(&f) {
        if started.elapsed() >= wait {
            return Err(ScanBusy(holder_in(path)));
        }
        waited = true;
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if f.set_len(0).is_ok() && f.rewind().is_ok() {
        let _ = writeln!(f, "{} {}", std::process::id(), now());
    }
    Ok(Some((f, waited)))
}

/// How long MCP calls wait for the report to update before answering from the one on disk
/// (seconds; 0 waits as long as a scan may take). Set from `scan.mcp_wait_seconds`.
static WAIT_BUDGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn set_wait_budget(secs: u64) {
    WAIT_BUDGET.store(secs, Ordering::Relaxed);
}

pub fn wait_budget() -> Option<std::time::Duration> {
    match WAIT_BUDGET.load(Ordering::Relaxed) {
        0 => None,
        n => Some(std::time::Duration::from_secs(n)),
    }
}

/// Scans from the app, `poo watch`, schedule ticks and agents share index.json and
/// report.json, so they take turns (`state/scan.lock`). With `reuse`, a report that another
/// scan saved after this one asked serves instead of scanning again.
pub fn scan_turn(reuse: bool) -> ScanTurn {
    if HOLDING.with(|h| h.get()) {
        return ScanTurn::Go(ScanLock(None));
    }
    let asked = now();
    let started = Instant::now();
    let (f, waited) = match lock_in(&lock_path(), SCAN_WAIT) {
        Ok(Some(l)) => l,
        Ok(None) => return ScanTurn::Go(ScanLock(None)),
        Err(_) => {
            trace(&started, "another scan holds the lock too long; scanning anyway");
            return ScanTurn::Go(ScanLock(None));
        }
    };
    HOLDING.with(|h| h.set(true));
    let lock = ScanLock(Some(f));
    if waited {
        trace(&started, "waited for another scan");
        if reuse {
            if let Some(r) = load_report().filter(|r| r.scanned_at >= asked && r.version == crate::VERSION) {
                trace(&started, "reused the report it saved");
                return ScanTurn::Done(r);
            }
        }
    }
    ScanTurn::Go(lock)
}

/// `POO_TRACE=1` prints how long each step of an incremental scan took.
fn trace(started: &Instant, step: &str) {
    if std::env::var_os("POO_TRACE").is_some() {
        eprintln!("trace {:>6} ms  {}", started.elapsed().as_millis(), step);
    }
}

/// Guarded folders that did not answer: say so instead of hanging on them.
fn blocked_warnings() -> Vec<String> {
    let mut out: Vec<String> = crate::fsutil::blocked_folders()
        .iter()
        .map(|p| format!("skipped {}: macOS is waiting for permission (System Settings > Privacy & Security > Files and Folders, or Full Disk Access)", crate::util::tilde(p)))
        .collect();
    let held = crate::fsutil::held_back_folders();
    if !held.is_empty() {
        let names: Vec<String> = held.iter().take(3).map(|p| crate::util::tilde(p)).collect();
        let more = if held.len() > 3 { format!(" and {} more", held.len() - 3) } else { String::new() };
        out.push(format!(
            "{} folders macOS guards with a prompt ({}{}) are skipped until poo has Full Disk Access: System Settings > Privacy & Security > Full Disk Access",
            held.len(),
            names.join(", "),
            more
        ));
    }
    out
}

#[cfg(all(test, target_os = "macos"))]
mod priority_tests {
    use super::*;

    fn background() -> bool {
        // SAFETY: getpriority takes plain integers; who 0 is the calling thread.
        unsafe { libc::getpriority(libc::PRIO_DARWIN_THREAD, 0) == 1 }
    }

    fn opts(background: bool) -> ScanOptions {
        ScanOptions { background, ..Default::default() }
    }

    #[test]
    fn only_scans_nobody_waits_on_run_in_the_background_and_never_the_caller() {
        let mut cfg = Config::default();
        assert!(cfg.scan.low_priority);
        let workers = in_scan_pool(&cfg, &opts(true), || rayon::broadcast(|_| background()));
        assert!(!workers.is_empty() && workers.iter().all(|b| *b));
        assert!(!background());
        // A scan someone waits on keeps its priority.
        let workers = in_scan_pool(&cfg, &opts(false), || rayon::broadcast(|_| background()));
        assert!(workers.iter().all(|b| !*b));
        cfg.scan.low_priority = false;
        let workers = in_scan_pool(&cfg, &opts(true), || rayon::broadcast(|_| background()));
        assert!(workers.iter().all(|b| !*b));
    }

    #[test]
    fn what_a_background_scan_starts_runs_in_the_background() {
        // The parent lowers priority after spawn. Poll until the child sees background
        // priority (4) or run_capture times out.
        let script = r#"while pri=$(ps -o pri= -p $$); do
            if [ "$pri" -eq 4 ]; then echo "$pri"; exit 0; fi
            sleep 0.05
        done
        exit 1"#;
        let pri = || crate::util::run_capture(&["/bin/sh", "-c", script], 10).map(|s| s.trim().to_string());
        assert_eq!(in_scan_pool(&Config::default(), &opts(true), pri).as_deref(), Some("4"));
    }
}

#[cfg(test)]
mod threads_tests {
    use super::threads_for;

    #[test]
    fn half_the_cores_unless_set() {
        assert_eq!(threads_for(None, 0, None, 14), 7);
        assert_eq!(threads_for(None, 0, None, 1), 1);
        assert_eq!(threads_for(None, 0, None, 3), 1);
        assert_eq!(threads_for(None, 5, None, 14), 5);
    }

    #[test]
    fn poo_env_then_config_then_rayon_env() {
        assert_eq!(threads_for(Some(2), 5, Some(8), 14), 2);
        assert_eq!(threads_for(None, 5, Some(8), 14), 5);
        assert_eq!(threads_for(None, 0, Some(8), 14), 8);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::time::Duration;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("poo-scan-lock-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A process id nobody has: a child that already exited and was reaped.
    fn gone_pid() -> u32 {
        let mut c = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        c.wait().unwrap();
        c.id()
    }

    #[test]
    #[cfg_attr(windows, ignore = "a Windows file lock keeps others from reading the holder's note")]
    fn a_second_scan_waits_for_the_first_then_gives_up_at_its_limit() {
        let d = dir("busy");
        let p = d.join("scan.lock");
        let (first, waited) = lock_in(&p, Duration::from_secs(1)).unwrap().unwrap();
        assert!(!waited);
        let t = Instant::now();
        let busy = lock_in(&p, Duration::from_millis(200)).unwrap_err();
        assert!(t.elapsed() >= Duration::from_millis(200) && t.elapsed() < Duration::from_secs(5));
        let who = busy.0.clone().expect("the file names the scan that holds it");
        assert_eq!(who.pid, std::process::id());
        assert!(busy.to_string().ends_with("is still running"), "{}", busy);
        drop(first);
        let (_second, waited) = lock_in(&p, Duration::from_secs(1)).unwrap().unwrap();
        assert!(!waited);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_waiter_gets_the_lock_once_the_holder_lets_go() {
        let d = dir("handoff");
        let p = d.join("scan.lock");
        let (first, _) = lock_in(&p, Duration::from_secs(1)).unwrap().unwrap();
        let q = p.clone();
        let waiter = std::thread::spawn(move || lock_in(&q, Duration::from_secs(60)).map(|l| l.is_some()));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished(), "took a lock that is held");
        drop(first);
        assert_eq!(waiter.join().unwrap().unwrap(), true);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    #[cfg_attr(windows, ignore = "runs /usr/bin/true")]
    fn only_a_live_holder_is_named() {
        let d = dir("stale");
        let p = d.join("scan.lock");
        // Left by a scan that crashed: nobody holds the lock, and the name is not believed.
        std::fs::write(&p, format!("{} 1\n", gone_pid())).unwrap();
        assert_eq!(holder_in(&p), None);
        let (f, waited) = lock_in(&p, Duration::from_millis(50)).unwrap().unwrap();
        assert!(!waited, "a lock nobody holds is taken at once, whatever the file says");
        assert_eq!(holder_in(&p).map(|h| h.pid), Some(std::process::id()));
        // Let go: the note goes first, so an older poo that takes the lock next (and writes
        // none) is not mistaken for this scan.
        HOLDING.with(|h| h.set(true));
        drop(ScanLock(Some(f)));
        assert!(!HOLDING.with(|h| h.get()));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "");
        assert_eq!(holder_in(&p), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod path_index_tests {
    use super::PathIndex;
    use std::path::{Path, PathBuf};

    #[test]
    fn matches_a_plain_scan() {
        // Siblings that sort between a folder and its children byte-wise ("b-x", "b.x", "b0")
        // must not break the component-wise ranges.
        let names = ["/a", "/a/b", "/a/b/c", "/a/b/c/d", "/a/b-x", "/a/b-x/c", "/a/b.x", "/a/b0", "/a/bc", "/a/b/c-1", "/a/b/c/d", "/z", "/a/b/", "/ab"];
        let paths: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let index = PathIndex::new(paths.iter().map(|p| p.as_path()));
        let probes = ["/", "/a", "/a/b", "/a/b/c", "/a/b-x", "/a/bc", "/q", "/a/b/c/d", "/ab"];
        for probe in probes.iter().map(Path::new) {
            let within: Vec<usize> = (0..paths.len()).filter(|&i| paths[i].starts_with(probe)).collect();
            assert_eq!(index.within(probe), within, "within {probe:?}");
            let mut below: Vec<&Path> = paths.iter().filter(|p| p.starts_with(probe) && p.as_path() != probe).map(|p| p.as_path()).collect();
            let mut got: Vec<&Path> = index.below(probe).collect();
            below.sort();
            got.sort();
            assert_eq!(got, below, "below {probe:?}");
        }
    }
}

#[cfg(test)]
mod tool_keeps_tests {
    use super::*;
    use crate::clean::{Kept, KEPT_FOR};

    fn kept(at: i64) -> Kept {
        Kept { at, bytes: 50_000_000, command: "brew cleanup --prune=14".into() }
    }

    #[test]
    fn a_folder_the_tool_kept_is_not_offered() {
        let t = 2_000_000_000;
        let (mut tier, mut reasons, mut risks) = (Tier::Idle, vec![], vec![]);
        tool_keeps(&kept(t - 3600), 51_000_000, t, &mut tier, &mut reasons, &mut risks);
        assert_eq!(tier, Tier::Warm);
        assert!(reasons[0].contains("brew cleanup --prune=14"));
        assert!(risks.iter().any(|r| r.tag == "tool-keeps" && r.level == RiskLevel::Force));
    }

    #[test]
    fn offered_again_once_it_grows_or_a_week_passes() {
        let t = 2_000_000_000;
        for (k, bytes) in [(kept(t - 3600), 60_000_000), (kept(t - KEPT_FOR), 50_000_000)] {
            let (mut tier, mut reasons, mut risks) = (Tier::Idle, vec![], vec![]);
            tool_keeps(&k, bytes, t, &mut tier, &mut reasons, &mut risks);
            assert_eq!(tier, Tier::Idle);
            assert!(reasons.is_empty() && risks.is_empty());
        }
    }

    #[test]
    fn never_lowers_a_tier() {
        let t = 2_000_000_000;
        let (mut tier, mut reasons, mut risks) = (Tier::Review, vec![], vec![]);
        tool_keeps(&kept(t), 50_000_000, t, &mut tier, &mut reasons, &mut risks);
        assert_eq!(tier, Tier::Review);
        assert!(risks.is_empty());
    }
}
