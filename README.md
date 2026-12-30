<p align="center">
  <img src="docs/images/icon.png" alt="Poo" width="128">
</p>

<h1 align="center">Poo</h1>

<p align="center">
  Always have free disk space.
  <br>
  Built for heavy dev use: builds, caches, worktrees, simulators and SDKs.
</p>

<p align="center">
  <a href="https://poo.morajabi.com">Website</a>
  ·
  <a href="https://github.com/morajabi/poo/releases/latest/download/Poo.app.zip">Download</a>
  ·
  <a href="#install">Install</a>
  ·
  <a href="docs/mods.md">Rules and mods</a>
  ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <a href="https://github.com/morajabi/poo/releases/latest"><img src="https://img.shields.io/github/v/release/morajabi/poo?sort=semver&label=release" alt="Latest release"></a>
  <a href="https://github.com/morajabi/poo/actions/workflows/ci.yml"><img src="https://github.com/morajabi/poo/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="#install"><img src="https://img.shields.io/badge/macOS-15%2B-black?logo=apple" alt="macOS 15+"></a>
  <a href="#linux"><img src="https://img.shields.io/badge/CLI-Linux%20%C2%B7%20Windows-555" alt="CLI on Linux and Windows"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">
  <img src="docs/images/overview.png" alt="The Poo window: free space, and what is not in use grouped by what a clean costs you" width="100%">
</p>
<p align="center">
  <img src="docs/images/menubar-expanded.png" alt="The menu bar panel: free space, one Clean button, the areas behind it" width="49%">
  <img src="docs/images/cli-overview.png" alt="The poo terminal UI overview" width="49%">
</p>

I got tired of agents getting stuck on "out of disk space" while I had 50 GB of unused
worktrees and duplicate builds. Yes, you can ask Claude or Codex to "clean some disk
space". poo gives them a CLI to do it 10x better, even without the app.

Install it, give it Full Disk Access, set up the skill for your agents and forget about it.

## Why poo

- **Made for people building stuff with agents**, not for general Mac cleanup. It finds
  unused git worktrees and the stale build caches duplicated across them.
- **Knows what is safe to delete.** It understands warm caches and active work, and backs
  up worktrees before removing them.
- **Fits your workflow.** CleanMyMac and Mole ship static, generic rules. poo's rules and
  checks are inspectable and editable from the config, CLI or app, and your agent can tailor
  them to your system for you.
- **Cleans on its own** with schedules, a low-disk trigger and agent hooks, so you never
  think about freeing disk manually again.
- **Open source**, with a CLI and MCP server so your LLM can analyze and free space within
  poo's safety rules.

## Install

The app is macOS only. The `poo` CLI, which does all the work, also runs on Linux and,
experimentally, on Windows.

### macOS

**App:** [download Poo.app](https://github.com/morajabi/poo/releases/latest/download/Poo.app.zip)
and move it to Applications. macOS 15+, signed and notarized. Updates itself.

**CLI:**

```sh
curl -fsSL poo.morajabi.com/install | sh
```

Already have the app? Use **Poo › Install Command-Line Tool** instead.

**Homebrew:**

```sh
brew install morajabi/tap/poo             # CLI
brew install --cask morajabi/tap/poo-app  # Poo.app, with its CLI
```

### Linux

The CLI scans and cleans on Linux (x86_64 and arm64), with the same safety checks, and serves
agents over MCP. There is no desktop app yet. Adding a schedule starts a systemd user
timer that checks every 15 minutes. Check it with `poo schedule` or `poo doctor`.
Without a user service manager, schedules stay in your config. Run `poo schedule tick`
from cron every 15 minutes with the same config and state settings.

```sh
curl -fsSL poo.morajabi.com/install | sh
```

### Windows (experimental)

The CLI runs on Windows (x86_64), where it scans and reports only: `poo clean` and `poo free`
refuse, and so do schedules, hooks and agents, because poo cannot yet tell there which
programs use a folder. There is no desktop app, and poo does not update itself: run the
installer again to update. In PowerShell:

```powershell
irm poo.morajabi.com/install.ps1 | iex
```

It puts `poo.exe` in `%LOCALAPPDATA%\Programs\poo` and adds that folder to your PATH.

Other builds are on the [releases page](https://github.com/morajabi/poo/releases/latest).

## Quick start

- **App:** open Poo, confirm your project folders, then press **Clean** and review the list.
- **CLI:** `poo setup`, then `poo` for the interactive view, or:

  ```sh
  poo plan stale              # preview what nothing is using
  poo clean --plan stale      # clean it, after you confirm
  ```

- **Agent:** `poo integration install all`, then ask your agent to
  *"set up poo for me with `poo setup --agent`"*.

## What it finds

Every worktree (yours, Claude Code's, Codex's, Conductor's) gets its own `target`, `.build`,
DerivedData, `node_modules` and `dist`. poo finds those, plus merged worktrees, old
simulators, toolchains and agent CLI versions, and checks each worktree for uncommitted
work and whether it landed. It also covers app, browser and system caches, logs, Docker and
Homebrew.

| | |
|---|---|
| ![Browse every item, with why it is there and what cleaning it costs](docs/images/browse.png) | ![Elsewhere on This Mac: snapshots, purgeable space and device backups Poo explains but leaves alone](docs/images/elsewhere.png) |
| ![Cleaning progress with a running total and Stop](docs/images/cleaning.png) | ![After a clean: freed space and what was backed up](docs/images/freed.png) |

## Tiers

| tier | meaning | cleaned by plans |
|---|---|---|
| junk | nothing to rebuild: logs, temp, crash reports | quick, stale, deep, emergency |
| cold | unused for days, orphaned, or its worktree landed | stale, deep, emergency |
| idle | builds of older checkouts, untouched for hours | stale, deep, emergency |
| warm | in active use | deep, emergency |
| hot | a build or its app is running | never |
| review | big downloads, unknown folders, uncommitted worktrees, build folders holding a likely credential | never |
| protected | data, Docker volumes, projects you protected | never |

A build folder holding a file named like a credential (`.env`, `*.p12`, `*.p8`, `*.jks`,
`*.keystore`, `*.key`, an SSH key) goes to `review`, and so does one poo could not finish
checking. Only names are read, never contents. Example `.env` files and downloaded dependencies
inside the folder (node_modules, SwiftPM checkouts, Pods) are skipped: reinstalling brings
those back.

Schedules and the low-disk guard stop at `idle` by default. There is one exception: with less
than 5 GB free even after that, the guard also cleans `warm` items, least regret first, and only
until 10 GB are free. Both numbers are yours to change, and `never` turns it off (see
[Routine cleanups](#routine-cleanups)). Nothing automatic ever touches `review` or `protected`.
Change what counts as safe in Settings or with `poo config`.

## Safety

- Nothing is deleted until you confirm it or turn on a schedule or hook.
- A worktree with a Git bisect, rebase, merge, cherry-pick or revert in progress is kept,
  checked again right before removal; only `--dangerously-include-protected` removes it.
- A worktree with another volume mounted inside it (a disk image at `build/`, an sshfs mount)
  is kept in every mode, since removing it would erase that volume's files: unmount it and
  clean again. Nothing else poo deletes crosses into another volume either.
- When the disk is so full that poo cannot save its report, scans and the low-disk guard
  carry on from the scan in memory, and the report says it was not saved.
- Worktrees are backed up first: uncommitted work is stashed, detached commits saved to a
  branch, small ignored files like `.env` copied aside. `poo backups` restores them.
  Other ignored files go with the worktree; `backup.ignored_data = true` backs up the ones
  no rule explains (run output, notes) and data like archives and local databases too, and
  keeps a worktree whose backup would not fit in `backup.max_backup_bytes`. Once a worktree
  is gone, `poo backups recover <id>` puts it back in one step: it recreates the worktree at
  its branch (or its commit, if the branch moved), applies its stash and copies its files back,
  in its old folder or `--to <folder>`, which must be new or empty. `--dry-run` shows the steps
  first; the backups stay until you prune them.
- Folders git ignores in a project that no rule explains are shown, never cleaned.
- Pack files Git itself reports as garbage (left by an interrupted fetch or repack) are shown
  once per repository, with each file's size and age, never cleaned: the item says how `git gc`
  removes them. Anything Git's answer leaves unclear is skipped.
- poo skips projects with a running build or agent and anything a running program was started from (an old CLI version a session still runs), never deletes through a symlink or
  outside your home and temp folders, and never touches `.ssh`, Keychains or iCloud Drive.
  The one exception is a root you added on an external drive (`poo roots add
  /Volumes/SSD/dev`): build output and dependencies inside it clean as they do in home.
- Every clean is logged (`poo history`).
- No account. Error reports are off unless you turn them on, and never include paths or names.

## Routine cleanups

```sh
poo schedule add nightly    # every night: clean what nothing is using
poo schedule add guard      # below 5 GB free, clean until 20 GB are free
poo hooks install all       # agents clean a worktree once its work landed
```

Every number is a setting. Change them in the app (Settings > Automation), ask your agent, or:

```sh
poo schedule show guard                                    # what it does in plain words, and every setting
poo schedule preview guard --if-free 4G                    # what it would clean on a fuller disk
poo schedule set guard clean_in_use_when_free_below=never  # leave things in use alone, whatever happens
poo schedule set guard when_free_below=20G target_free=60G
```

## CLI

```
poo                         interactive terminal UI
poo scan [--full]           update the report
poo ls [bucket] [--tier unused] [--min 1G]
poo show <id|path>          why it is there and what it costs to rebuild
poo plan stale              preview a plan (quick, stale, deep, emergency)
poo clean <id>... | --plan stale [--dry-run] [--trash]
poo free 30G                least-regret items until 30 GB are free
poo growth                  what grew, and when the disk fills
poo rules explain <path>    which rule matches and why
```

Piped, every command prints JSON. `poo --help` lists everything.

## For coding agents

```sh
poo integration install all   # skill + MCP for Claude Code, Codex, Cursor, Gemini CLI and more
```

Agents can inspect, plan and clean up to the tier you allow
(`agents.auto_clean_max_tier`, `cold` by default). Anything above needs your approval.

## Rules and mods

Everything poo knows is about 650 rules in plain TOML, covering Apple, JS, Python, Rust,
Go, JVM, Docker, local models, agent tools and macOS caches. Settings live in
`~/.config/poo/config.toml`. To add or override rules, see [docs/mods.md](docs/mods.md).
`poo suggest` drafts rules for big folders nothing explains yet, and `poo mods submit`
shares one as a pull request after showing you what is sent.

## Development

```sh
cargo build --release          # CLI
./scripts/build-app.sh         # dist/Poo.app with the CLI bundled
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [docs/releasing.md](docs/releasing.md).

## License

[MIT](LICENSE)
