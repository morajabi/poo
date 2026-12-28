# Mods

Everything poo knows comes from mods: which folders are build output, which caches are
safe, how worktrees and simulators are found, and how each kind of item is cleaned.
poo's own knowledge ships as the built-in `core` mod, written in the same format you
use. You (or your coding agent) can add rules, override any field of a built-in rule,
disable rules, add scan roots and write custom providers and guards in any language.

The one thing a mod cannot change is the **safety floor** (see the end of this page).

## Where mods live

| Location | Purpose |
|---|---|
| built in (`rules/core/*.toml` in the repo) | the `core` mod, embedded in the binary |
| `~/.config/poo/mods/<id>/` | user and agent mods, loaded in id order |
| `~/.config/poo/config.toml` | roots, project policies, disabled rules, per-rule overrides, what is safe to delete (`[safety]`), tier windows, and Poo.app's own settings |

`poo mods new <id>` scaffolds a mod. `poo mods validate` checks every mod and prints
precise errors. `poo rules explain <path>` shows which rule matches a path and why.

## Layout

```
~/.config/poo/mods/team/
  mod.toml          # manifest
  *.toml            # any number of rule files
  bin/              # optional executables used by exec providers and guards
```

`mod.toml`:

```toml
id = "team"
name = "Team rules"
version = "0.1.0"
description = "Extra build folders our monorepo produces"
priority = 10            # higher priority wins when two mods define the same rule id
```

## Buckets

Buckets are the top-level sections you see in the app, the CLI and MCP. They are mod
data too, so you can rename, reorder, recolor, hide, add or merge them.

```toml
[[bucket]]
id = "build"
name = "Build output"
order = 10
color = "#E8833A"          # chart color
symbol = "hammer"          # SF Symbol name used by the app
description = "Compiled output inside your projects and worktrees"
```

Move a rule to another bucket with `bucket = "..."` in an override, or add a new bucket
and point rules at it. `poo buckets` lists, adds, edits and removes buckets from the
command line (`poo buckets set build --name "Builds" --order 1`), which writes to
`config.toml` so built-in defaults stay untouched. Hidden buckets still count toward the
total under "Hidden".

## Rules

Every rule file holds `[[rule]]` tables. A rule with an id that already exists
(for example `rust.target`) **overrides only the fields you set**.

```toml
[[rule]]
id = "rust.target"
name = "Rust target directories"
bucket = "build"           # top-level bucket id (see Buckets)
group = "Rust"             # subsection shown inside the bucket
kind = "artifact"          # artifact | path | provider
names = ["target"]         # directory names (globs allowed) to match while walking roots
parent_any = ["Cargo.toml"]          # parent folder must contain one of these entries
children_any = ["debug", "release", "CACHEDIR.TAG", ".rustc_info.json"]
cost = "rebuild"           # none | rebuild | redownload | data
rebuild = "cargo build"    # shown to users and agents
warm_days = 14             # touched within N days counts as warm (in use)
description = "Compiled Rust output. Rebuilds on the next cargo build."
action = "delete"          # delete | trash | command
```

### Kinds

- `artifact` matches directories found while walking your dev roots and agent worktree
  homes. Matching uses the directory name plus entries of the parent and of the
  directory itself. The common matchers are `names`, `parent_any`, `parent_all`,
  `parent_none`, `children_any`, `children_all`, `children_none`, `path_contains` and
  `path_excludes`. After those match, `contains` can verify a regular file's prefix.
  The built-in Go rules add a layout check. `provider = "go-build-cache"` verifies
  all 256 cache directories and their entries, skipping caches with fuzz inputs
  or unfamiliar files. `provider = "go-module-cache"` checks that an extracted
  module has matching archives and requires `report_only = true`.
  Inside a worktree whose repository is missing, build output is listed separately
  for review because Git cannot say which files were tracked. A verified Go build
  cache keeps its usual age checks because the detector checks every entry.
- `path` matches fixed locations. `paths` take `~`, `$TMPDIR` and globs; each match is
  one item. `each = true` lists the **children** of each match as separate items instead
  (every folder in `~/Library/Caches`). `files = true` includes files among those
  children, `extensions` restricts them, `exclude` skips names (globs), `path_excludes` skips
  full paths containing any of these texts, `min_age_days`
  keeps only entries untouched for a while, `min_bytes` drops small ones,
  `contents = true` cleans what is inside but keeps the folder, `system = true` allows a
  location outside your home folder.
  An exact path in one rule beats the same path produced by another rule's `each`, and a
  path claimed by a more specific rule is subtracted from its parent's size.
  `params.artifacts_below = 3` on an `each` or artifact rule looks up to that many levels below
  each matched folder for folders an artifact rule recognises (DerivedData a tool keeps per worktree in
  `~/.cache/<tool>`): each becomes its own item, with its own tier and running-build check,
  and the matched folder keeps the rest. An `each` child that is itself an artifact takes that rule.
  Checkouts are not searched. `params.artifacts_below_rules` optionally limits discovery to
  the listed rule IDs. `params.parent_name` and `params.grandparent_file` require a real
  parent directory of that name and a file in its parent. `params.children_by_name` maps
  name globs to lists of child globs, at least one of which must match for that name.
- `provider` asks a provider for items. Built-in providers: `git-worktrees`,
  `git-ignored`, `git-pack-garbage`, `xcode-derived-data`, `simulator-devices`, `simulator-runtimes`,
  `docker`, `homebrew`, `versions`, `exec`. Providers take parameters under `params`.
  `versions` lists old versions in `params.path`, keeping the one any `params.active`
  symlink points into and the newest `params.keep` others.

Matching extras for any kind:

- `ignored = true` (artifact rules) only matches when git ignores the folder, so
  generic names like `dist` or `build` never hit committed folders.
- `params.workspace = "xcode"` (artifact rules) reads the project a DerivedData folder
  was built from (`info.plist`, else the build system's PIF cache), links the item to that
  checkout, and marks it orphaned, so cold, once the project is gone.
- Hints from agents and tools are read on every scan; see [Hints](#hints).
- `running_apps = ["Google Chrome"]` makes items hot while one of those processes runs.
- `tier = "review"` forces a tier (for example archives you should look at first). In an
  override, `tier = "by-use"` undoes a built-in rule's fixed tier, so it goes by use again:
  `poo rules set junk.installers tier=by-use warm_days=14` cleans old installers on schedule.
- `recommend` is advice shown to people and agents.
- `tags = ["needs-permission"]` marks locations macOS protects (browser profiles,
  Safari, Mail, Messages, device backups, other apps' containers). poo only reads them
  when it has Full Disk Access, so a scan never triggers a permission prompt or a
  "Data Access Blocked" notice; `poo rules enable <id>` turns one on anyway.

### Writing safe rules

Core follows these conventions, and mods should too:

- **Generic names need proof.** `build`, `dist`, `out`, `lib`, `site`, `vendor`,
  `release`, `ios`, `android` match only with a marker in the parent (`parent_any`), a
  telltale child (`children_any`) and `ignored = true`, so a committed folder never
  matches.
- **Exclude the source tree.** A rule that matches any folder by its contents (`names =
  ["*"]`) adds `children_none` for the files only sources have: `cmake.build` refuses a
  folder with `CMakeLists.txt` (an in-source build), `python.conda-env` refuses a whole
  conda install.
- **Split by permission.** If some paths of a rule are protected and others are not,
  make two rules so the open part still works without Full Disk Access
  (`browser.chrome-cache` and `browser.chrome-profile-caches`).
- **Toolchains and model weights get `tier = "review"`.** Language versions, SDKs,
  board cores and models are large, slow to fetch again and often pinned by projects.
- **`cost = "data"` for anything a person made or cannot fetch again** (transcripts,
  local databases, VM disks, notebooks' checkpoints). It is shown, never planned.
- **Guard apps that hold their caches open** with `running_apps`.

### Cost and tiers

`cost` says what you pay to get the space back as it was:

| cost | meaning |
|---|---|
| `none` | junk: logs, temp, crash reports, unavailable simulators |
| `rebuild` | regenerated by a build (target, .build, DerivedData) |
| `redownload` | fetched again by a package manager (node_modules, cargo registry) |
| `data` | real data (Docker volumes, model weights you pulled, transcripts); never in plans |

poo combines cost with activity into a tier for each item:

| tier | meaning | in plans |
|---|---|---|
| `junk` | cost `none` | Quick, Not in use, Deep, Emergency |
| `cold` | untouched for longer than `warm_days`, orphaned, or its worktree's work already landed (merged, squash- or rebase-merged, or its PR merged) and the checkout has been quiet for `scan.landed_idle_hours` | Not in use, Deep, Emergency |
| `idle` | nothing uses it now: builds of agent worktrees nobody has open for `scan.worktree_idle_hours`; builds of checkouts other than your `scan.keep_recent_checkouts` newest per repo, untouched for `scan.idle_hours`; landed worktrees with leftover commits or edits; or anything untouched for `idle_days` with nobody working there | Not in use, Deep, Emergency |
| `warm` | in active use (recent, or an agent, editor or shell is open in that checkout) | Deep, Emergency |
| `hot` | in use now (a build tool runs there, an app that owns it is open, touched in the last hour) | never |
| `review` | needs a human look (unknown ignored folder, worktree with uncommitted work) | never |
| `protected` | never cleaned without `--danger` (data, protected projects) | never |

### Risks and modes

Every item carries `risks`. Each risk names the mode that may clean it anyway:

| mode (JSON) | CLI flag | allows |
|---|---|---|
| `safe` | (default) | items without risks; plans and schedules only ever use this |
| `in-use` | `--include-in-use` | `recent`, `agent-active`, `review`, `whole-checkout`, `dirty` (poo stashes the real changes first, never build output), `credential` and `credential-check-incomplete` (a build folder holding a file named like a key or `.env`, or one poo could not finish checking) |
| `dangerous` | `--dangerously-include-protected` | `build-running`, `app-running` (also a running program started from inside the item, such as a Claude Code version a session still runs), `data`, `protected`, `unreachable-commits` (saved to a `poo/<name>` branch first), `git-operation` (a bisect, rebase, merge, cherry-pick or revert paused in a worktree, which removal loses), paths outside your home folder except system trees (your own `roots` on an external drive need no flag) |

Status labels people see: junk, unused (cold), idle, in use (warm), active now (hot), check
first (review), kept (protected).

A clean looks again at what changed since the scan, so a folder used since is not cleaned by
the tier the scan gave it: a file inside it modified within `scan.hot_minutes` is `recent`
(`--include-in-use`), and one modified since the scan, longer ago, makes it at least warm, so
a run capped below warm (an agent's autonomy tier, a schedule) leaves it. Junk is only looked
at when its rule lists what sat untouched (`min_age_days`) or it keeps items inside it; then
any change since the scan needs `--include-in-use`. A folder poo cannot read all of, or not
within 20 seconds, counts as used.

## Hints

Agents and scripts can tell poo what they made. A hint informs; it never decides alone.
Hints are off by default while they get more testing: turn them on with
`poo config set hints.enabled true`. Off, poo reads none of them (`poo hint` still writes them).
On or off, nothing git tracks and no checkout anywhere below is ever deleted because a hint
calls it build output: poo asks git and looks for `.git` on every scan and again right before
cleaning, in every mode. poo re-checks what it can on every scan and again before cleaning. A hint that asks for more
care is taken as is. One that allows less only shortens a wait: running builds, recent use,
an open agent or editor, uncommitted or unpushed work, `[safety]` and the floor still decide.

| where | what |
| --- | --- |
| `.poo.json` in a folder | that folder is build output (rule `hint.folder` when no specific rule knows it) |
| `~/.config/poo/hints/*.json` | the same with a `path`, one object or an array, for places poo does not walk (rule `hint.declared`) |
| `poo.json` in a checkout's git dir | the agent working there, its task's status, and untracked `outputs` |

Artifact fields: `owner` (absolute path of the project or worktree; gone means orphaned
unless `"delete_with_owner": false`), `kind`, `by`, `session`, `rebuild` (shown instead of the
rule's), `cost` (`rebuild`, `redownload` or `data`; only ever raises the rule's), `pid` and
`process` (hot while that process runs under that name), `expires` (ISO 8601 or unix seconds:
cold after), `idle_hours` (cold once unused that long), `keep_until` (warm until), `keep`
(review first). A registry entry whose path is gone is ignored; a checkout is never taken.

Checkout fields: `by`, `session`, `task`, `pr`, `pid` and `process` (an agent present while it
runs), `status` (`active`: an agent is present, ignored after 72 hours without a rewrite or
once its `pid` is gone; `done` or `abandoned`: skips `landed_idle_hours` and
`worktree_idle_hours`, cancelled by any commit or edit after it; `keep`: review), `outputs`
(paths inside the checkout; each becomes an item, and is not uncommitted work, only while it
exists, is not a symlink, holds no checkout anywhere inside and git tracks nothing in it; a string or
`{"path", "kind", "rebuild", "cost"}`), `keep_paths` (untracked paths that hold work; the
checkout goes to review while one exists).

`poo hint <folder> --owner <checkout> --rebuild "<command>"` writes a `.poo.json` (`--registry`
for the registry), and `poo hint --checkout --status done` the checkout hint; both merge into
what is there. `poo rules explain <path>` shows the hints poo read for a path.

## Backups

Before removing a worktree poo copies small ignored files (`.env`, `Local.xcconfig`) into a
dated folder (`~/.local/state/poo/backups/2026-11-15/194407-<name>`). Other ignored content
goes with the worktree. With `backup.ignored_data = true` (off by default) poo also copies
ignored folders and ignored files no artifact rule calls build output (run output, notes,
saves, and what checkouts inside ignored folders ignore); with `backup.config_files` on, the
small top-level files are the config backup's, otherwise they count here too. Together they
must fit in `backup.max_total_bytes` (50 MB), and a worktree holding more, or holding an
ignored folder poo cannot read, stays (risk `ignored-data`) until
`--dangerously-include-protected` erases it, so give recurring tool or scratch folders a rule
in your mod. It also stashes uncommitted work when you chose `--include-in-use`, and saves
detached commits to a `poo/` branch. Every one is recorded: `poo backups` lists them,
`poo backups restore <id>` copies files back into the worktree (never overwriting), and once the
worktree is gone `poo backups recover <id>` recreates it at its branch or commit, applies its
stash and copies its files back, all in one step (in its old folder, or `--to` a new or empty one). `poo backups prune <id>|--older-than 30d` removes them. File backups have a budget
(`backup.max_backup_bytes`, 2 GB) and an age limit (`backup.auto_prune_days`, 90); stashes
and branches stay until you prune them unless `backup.auto_prune_git = true`.
`backup.use_trash = true` moves deleted folders to the Trash instead.

## Agent hooks (opt-in)

`poo hooks install claude|codex|antigravity|all` adds a hook (Claude Code `SessionEnd`, Codex and Antigravity `Stop`)
that runs `poo hook agent-done` in the background when an agent finishes in a linked
worktree. With `hooks.on_agent_done = "landed"` (default), poo cleans the worktree's build
output once its commits have landed. Like a scan, it checks Git first. When
`scan.pr_lookup` is on, it can also ask GitHub through `gh` about merged pull requests
and a fork's parent repository. A merged pull request alone counts only when the
checkout is at that pull request's head commit. Set `scan.pr_lookup = false` for
local checks only.

`"always"` also cleans after each Claude Code session in that worktree.
`hooks.remove_landed_worktrees = true` also allows removal of a landed, clean
worktree once it is quiet. A shell, editor or agent still open there keeps the
checkout. The main checkout always stays.

A later agent stop can retry one unfinished cleanup, starting with the oldest. A retry
requires landed work, a quiet checkout with no pending edits, and the same worktree,
branch and commit. Worktree removal must have been enabled at both stops. Entries
expire after 60 days. Turn this off with `hooks.on_agent_done = "off"` or remove the
hooks with `poo hooks uninstall all`. `poo config keys` lists all settings.

### Tags and stacks

`tags = ["rust", "build-output"]` group rules into packs that can be switched on or off
together: `poo rules disable --tag games`, `poo rules enable --stack android`, also
`--group` and `--bucket`. `stacks = ["rust"]` tells poo which stack a rule belongs to so the
app and CLI show what is relevant to the machine (`poo rules ls --hits` lists rules that
matched something). Rules with `enabled = false` are opt-in packs.

Project policies (`poo projects set <path> active|stale|protected`) move every item of a
project up or down.

### Actions

- `delete` removes the folder (fast: it is renamed into poo's graveyard first and
  erased in the background).
- `trash` moves it to the macOS Trash.
- `command` runs `command = ["xcrun", "simctl", "delete", "{id}"]` where `{path}`,
  `{id}` and `{name}` are replaced with item fields.

## Plans

Recommended plans are data too. Core ships `quick`, `stale`, `deep` and `emergency`.

```toml
[[plan]]
id = "weekly"
name = "Weekly tidy"
order = 15
description = "Junk plus cold build output, never caches"
tiers = ["junk", "cold"]
max_cost = "rebuild"
exclude_buckets = ["caches"]
```

`greedy = true` with `target_free_percent` (or `poo free 30G`) picks the least
regrettable items (safest tier, cheapest cost, longest unused) until the target is met.
Override a built-in plan from config with `[plan_overrides.stale]`.

## Stacks

`[[stack]] id = "rust" markers = ["Cargo.toml"]` tells poo what a project is built with.
Stacks show up in `poo projects`, help agents reason about rebuild costs, and decide
which rule packs the app offers: a rule whose `stacks` you never use stays out of the way.
Core ships about 96 stacks, from Rust, Swift and Node to Lean, PlatformIO and Electron;
`poo catalog` lists them.

`tools = ["cargo", "rustc"]` names the build tools that write a stack's build output. poo
uses them to tell which items a running build is not using, and stays on the safe side
whenever it cannot tell:

- Anything the build runs in or names in its arguments is in use: its working folder, the
  folders its flags point at (`make -C`, `--manifest-path`, `-project`), and every path it
  passes (`-o`, `-I`, `-derivedDataPath`, `SYMROOT=`, compiler response files,
  `CARGO_TARGET_DIR`).
- Everything else in its checkout stays in use too, except build output of the build's own
  toolchain (rules in the `build` and `xcode` buckets whose stacks name the tool):
  - a tool that said where this kind of output goes does not use other copies of it:
    `xcodebuild -derivedDataPath .dd-a` leaves `.dd-b` alone, `cargo --target-dir`
    another `target/`, and a compiler with `-o` everything it did not name;
  - in stacks marked `isolated = true` (SwiftPM), a build uses only output at or
    above its folder: `swift build` in one package leaves its sibling's `.build`.
- Another toolchain's output stays in use (Xcode may link a Rust staticlib from `target/`,
  `go:embed` may read `web/dist`), and so do dependencies and caches (Xcode run-script
  phases and Gradle read `node_modules` in React Native apps). So does everything near a
  build whose arguments poo could not read, and everything in a checkout where a tool that
  runs anything is at work (make, ninja, bazel, buck2, turbo, nx, fastlane).

poo sees through interpreters: `node .../npm-cli.js` is npm, `ruby .../pod` is pod,
`java ...GradleDaemon` is gradle, `python -m pip` is pip, `arm-none-eabi-gcc` is gcc. Name
tools as they appear that way.

Only the core mod narrows this check. Tools a mod adds to a stack count as builds but never
free anything; a stack may not name an interpreter, shell or agent (node, zsh, claude) or a
tool that runs anything; and a core rule that a mod or config changed is no longer scoped.

## Launchers

`[[launcher]]` entries tell "Ask your agent" how to hand a prompt to a coding agent.
`kind = "terminal"` runs `command` in the item's folder (`{prompt}` is replaced),
`kind = "url"` opens `url`. `detect` lists commands and `detect_app` app bundles that
must exist for the launcher to show. Core ships Claude Code, Codex, Cursor (app and
CLI), Gemini, OpenCode, Copilot CLI, Qwen Code, Factory Droid, Goose, Kiro CLI and the
Claude app.

```toml
[[launcher]]
id = "my-agent"
name = "My agent"
kind = "terminal"
command = ["my-agent", "--prompt", "{prompt}"]
detect = ["my-agent"]
order = 200
```

## Schedules

Schedules live in `config.toml` and are managed with `poo schedule` (presets: nightly,
quick, guard, weekly) or the MCP `schedules` tool. A macOS launchd agent or a Linux
systemd user timer wakes poo every 15 minutes. Due schedules rescan, apply their filters
and clean in standard mode.

`poo schedule` and `poo doctor` check the installed program and the last recorded tick.
If an upgrade removed the executable, run `poo schedule install` from the current
installation. New Homebrew installs use the stable link when it points at the running
binary. Reinstalling the scheduler keeps the schedules in your config.

On Linux, disabling the last schedule removes poo's timer and service while any current
job finishes. A user manager normally stops after logout. See `loginctl enable-linger`
if you need checks to continue. Without a user manager, run `poo schedule tick` every
15 minutes from cron, using the same `POO_*` and `XDG_*` settings. If the manager is
unreachable during removal, stop any still-loaded timer when it is back with
`systemctl --user stop com.morajabi.poo.scheduler.timer`.

```toml
[[schedule]]
id = "nightly"
plan = "stale"
every = "1d"
at = "03:30"
exclude_buckets = ["ai"]
exclude_tags = ["browsers"]
max_bytes = "200G"

[[schedule]]
id = "guard"
plan = "emergency"
every = "30m"
when_free_below = "10%"
target_free = "20%"
clean_in_use_when_free_below = "never"
```

`poo schedule show <id>` says in plain words what a schedule does and lists every setting.
`poo schedule set <id> key=value` changes some and keeps the rest (`default` unsets one), and
`poo schedule preview <id> --if-free 4G key=value` shows what it would clean on a fuller disk,
with settings you have not saved. Over MCP these are the `list`, `set` and `preview` actions.

A schedule with `when_free_below` is a low-disk guard. It works in two steps:

| setting | not set | what it does |
|---|---|---|
| `when_free_below` | | runs only when less than this is free |
| `target_free` | the plan's target | step 1: clean what nothing is using until this much is free |
| `clean_in_use_when_free_below` | `5G` | step 2: if less than this is free after step 1, also clean things in use, least regret first; `never` skips it |
| `clean_in_use_until_free` | twice `clean_in_use_when_free_below` | stop step 2 once this much is free |
| `wait_if_nothing_to_clean` | `1h` | if the disk is still low and there is nothing more it may clean, wait this long before the next try |
| `skip_wait_if_free_drops_by` | `1G` | do not sit that wait out if free space has dropped by this much since the last run |
| `notify_min_freed` | `100M` | only notify if a run freed at least this much (`0`: any amount); cleaning things in use always notifies |

Sizes are `5G` or `10%` of the disk (`notify_min_freed` only a size). A trigger or target below
`clean_in_use_when_free_below` counts instead of it. How far step 1 goes is `safety.auto_max_tier`. Active,
check-first and kept items are never cleaned on their own, whatever these say.

Some ways to set it:

```sh
# Never lose a build I still use, even on a full disk
poo schedule set guard clean_in_use_when_free_below=never
# Always keep lots of room, even if caches in use go: what poo did up to 0.1.30
poo schedule set guard when_free_below=20G target_free=50G clean_in_use_when_free_below=20G clean_in_use_until_free=50G
# Big builds: keep more room before touching anything in use
poo schedule set guard when_free_below=60G target_free=100G clean_in_use_when_free_below=15G clean_in_use_until_free=30G
# Only tell me about big cleans
poo schedule set guard notify_min_freed=5G
```

## Exec providers

An exec provider is any executable that prints JSON. Agents use this to teach poo about
tools it does not know.

```toml
[[rule]]
id = "team.big-fixtures"
name = "Downloaded test fixtures"
bucket = "build"
group = "Fixtures"
kind = "provider"
provider = "exec"
params.command = ["bin/list-fixtures.sh"]
cost = "redownload"
```

The command prints:

```json
{"items": [{"path": "/Users/me/dev/app/fixtures/cache", "name": "fixtures cache",
            "bytes": 123456, "last_used": 1731600000, "cost": "redownload"}]}
```

`bytes` is optional (poo measures when missing).

## Guards

Guards veto cleaning. They run right before poo deletes anything.

```toml
[[guard]]
id = "team.running-file"
description = "Skip projects with an active build listed in .running"
kind = "file-nonempty"     # file-nonempty | process | exec
file = "{project}/.running"
```

`process` guards list process names (`names = ["xcodebuild", "cargo"]`) and block items
whose project contains the working directory of such a process. `exec` guards get the
item as JSON on stdin and exit non-zero to block, printing a reason.

## Roots and worktree homes

```toml
[[root]]
path = "~/work"            # extra dev root to walk

[[worktree_home]]
path = "~/.codex/worktrees"
agent = "codex"
```

## Config file

```toml
# ~/.config/poo/config.toml
roots = ["~/dev", "~/Developer"]   # a root on an external drive (/Volumes/SSD/dev) cleans like one in home
disabled_rules = ["system.downloads-installers"]
disabled_mods = []

[rule_overrides."rust.target"]
warm_days = 7
bucket = "rust"

[[bucket]]                  # add or override buckets from config too
id = "rust"
name = "Rust"
order = 5

[bucket_overrides.system]
hidden = true

[projects."/Users/me/dev/old-app"]
policy = "stale"           # active | stale | protected | auto

[agents]
auto_clean_max_tier = "cold"   # MCP may clean junk and cold without asking

[safety]
# schedules and the guard: junk | cold | idle (default) | warm. On an almost full disk the guard
# goes on to items in use, as its own clean_in_use_when_free_below and clean_in_use_until_free say
auto_max_tier = "idle"
keep = ["~/dev/data-app/fixtures"]            # never cleaned
check_first = ["bucket:models", "rule:docker.*"]  # only when you pick it
disposable = ["~/scratch/**", "tag:logs"]     # unused as soon as nothing uses it

[scan]                         # when things count as active, idle or unused
hot_minutes = 60
warm_days = 7
idle_days = 3
pace = "default"               # relaxed doubles every window, eager halves
threads = 0                    # scan threads; 0 is half the logical cores (POO_SCAN_THREADS overrides)
low_priority = true            # `poo watch` scans yield CPU and disk to your work (macOS)
mcp_wait_seconds = 20          # agents wait this long for a scan, then get the last report (clean by ids: no wait; by plan: busy)

[menubar]
show = true                    # Poo.app follows these too, live

[app]
overview_items = "all"         # all | not_in_use

[updates]
check = true                   # also Poo.app's automatic update checks
auto = true
```

`[safety]` entries are folders (with everything inside them, and any parent whose removal
would take them), globs, `bucket:<id>`, `rule:<id>` (globs allowed) or `tag:<tag>`.
Change them with `poo config add|rm <key> <entry>`, reset any key with `poo config unset`,
and open the file with `poo config edit`. A mod can add rules and change their windows;
only config.toml (yours) can keep, check first or mark disposable.

## Share a rule

Rules that help you probably help others. The loop:

1. `poo suggest` lists big folders no specific rule explains: git-ignored folders in projects,
   `~/Library/Caches` and `~/.cache` folders only the catch-all rules cover, and big dot or
   Application Support folders. `poo suggest --write mine` drafts a disabled rule for each
   into the mod `mine`.
2. Fill in the TODOs, check with `poo rules explain <path>`, set `enabled = true`.
3. `poo mods lint` runs the safety lint (paths under `~` or `$TMPDIR`, nothing on the never
   list, generic names with markers, descriptions and stacks set).
4. `poo mods submit mine` removes personal details, shows the exact files and pull request
   text, saves them under `~/.local/state/poo/submissions/`, and with your yes opens a pull
   request through `gh`. Without `gh` it prints prefilled GitHub links. `--dry-run` only shows,
   `--no-evidence` leaves out sizes, tool versions and fixtures, `--json` is for agents.

New rules go to the core file for their stack, or `rules/core/contrib-<name>.toml` when no
file fits. Changes to built-in rules go to `rules/proposals/` for a maintainer to fold in.
Matcher fixtures go to `tests/rule-fixtures/`. [CONTRIBUTING.md](../CONTRIBUTING.md) has the
conventions reviewers check.

## Safety floor

These checks run for every item and no mod or config can turn them off:

- Only paths inside your home folder, your temp folder, or rule-declared system cache
  folders, never the home folder itself, a dev root, or a parent of one.
- Never a symlink, never a path through `.ssh`, `.gnupg`, `Keychains`, `Mobile Documents`
  or `.Trash` of another volume, never anything named like `.env`.
- Project artifacts must not contain a `.git` entry; whole worktrees are only removed
  through `git worktree remove`, which refuses uncommitted changes.
- The item is re-checked against its rule immediately before cleaning.
- Items a running build process may be using are skipped (see Stacks for how poo tells),
  whatever guards a mod or config turns off.
  The process list is read again during long cleans.
