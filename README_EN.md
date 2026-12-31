# svnui

[中文文档](README.md) | English

An SVN (Subversion) terminal UI client inspired by [gitui](https://github.com/gitui-org/gitui), written in Rust with [ratatui](https://github.com/ratatui/ratatui).

## Architecture map

An interactive runtime architecture map generated from the source with [Archify](https://github.com/tt-a1i/archify) (light editorial theme, switchable to dark; route tracing and guided views):

[![svnui runtime architecture](docs/architecture/svnui-architecture.png)](https://htmlpreview.github.io/?https://github.com/LiuYinCarl/svnui/blob/master/docs/architecture/svnui-architecture.html)

Click the image to explore the interactive version online; the diagram spec lives at [docs/architecture/svnui.architecture.json](docs/architecture/svnui.architecture.json).

## Screenshots & recordings

Demo data is the public [spdlog](https://github.com/gabime/spdlog) commit history (converted to SVN
with git2svn). The recording pipeline is asciinema + agg; see `scripts/record_demos.sh`
(regenerates all assets below).

| Status tab: tree / staging commit set / path filter | Commit: commit set + message + confirm |
| --- | --- |
| ![status tab](docs/screenshots/status.gif) | ![commit flow](docs/screenshots/commit.gif) |

| Log tab: revision diff / marked range diff / full-history search | File finder → file history → blame → in-popup search |
| --- | --- |
| ![log tab](docs/screenshots/log.gif) | ![blame](docs/screenshots/blame.gif) |

| Patch management: save / preview / revert / apply | Help popup (`?`) |
| --- | --- |
| ![patches](docs/screenshots/patches.gif) | ![help](docs/screenshots/help.png) |

| Repository overview (`i`) | |
| --- | --- |
| ![repo info](docs/screenshots/info.png) | |

| .svnignore: hidden-entry filter + live syntax check | invalid rules reported inline (before saving) |
| --- | --- |
| ![.svnignore](docs/screenshots/svnignore.gif) | ![.svnignore syntax check](docs/screenshots/svnignore.png) |

## Features

Covers the most common daily SVN operations:

| Feature | Description |
| --- | --- |
| **Status view** | `svn status` rendered as a collapsible directory tree, with color-coded M/A/D/C/? states; locked (`K`), switched (`S`) and copied (`+`) badges are preserved, so switched-only/locked-only entries are no longer dropped; unversioned (`?`) directories expand too — their children are read from disk on demand (honoring `.svnignore`), so a single file inside can be inspected and staged on its own (`svn add --parents` schedules the missing ancestors); `f` toggles a flat view (M/A/D files only, abbreviated paths with middle elision) |
| **Branch info** | The status bar always shows the current branch; the commit confirmation popup shows the target branch and the files to be committed |
| **Diff pane** | Selecting a file automatically shows its `svn diff` with line numbers and +/− highlighting; tabs are expanded to spaces (no arrow glyphs, like a browser's diff); a whitespace-only edit is shown with **background colours** — dark red on the removed side, dark green on the added side, with tab cells in a neutral grey so a tab never reads as spaces (no `·`-style glyphs for invisible characters); `w` shows only whitespace-only changes (file and hunk headers kept, the reading position is preserved); `f` shows the whole file — the working copy for a pending diff, the file **as of that revision** for a historical one (for multi-file diffs: the `Index:` section under the cursor; patch previews have no file), as a **full-context diff**: every line is there, added lines stay green and removed lines are inserted in red at their position; unversioned files show their content directly |
| **Staging / commit** | `space` stages (adds to the commit set), `A` stages all, `U` unstages all; staged files/directories carry a green `*` in front of their name in the tree (a directory is marked once its whole subtree is staged), unstaged rows carry none; staging an unversioned file runs `svn add` automatically, staging a file/directory deleted from disk runs `svn rm` to schedule the deletion; committing with an empty set is rejected. Unstaging only removes paths from the commit set; an already executed `svn add` stays scheduled in SVN. To undo the add, press `a` (or `r`) on the `A` path: SVN's only un-add is `svn revert` (confirmed; a plain new file stays on disk and simply becomes unversioned again). The input box supports CJK/wide chars and multi-line paste; `Tab` recalls recent commit messages (yours listed first in bright bold, other people's dimmed, the author in a fixed 10-column leading column — filling inserts the message only) |
| **Log view** | `svn log -v` revision list with changed paths and message details; scrolling to the bottom loads older revisions (paged, 50 at a time); `m` toggles "my commits" (scans the latest 200 revisions on the branch, filters to the current user, prefetches the next 20 own commits in the background, reveals them at the bottom and keeps prefetching); `/` opens a search box (live-filters the loaded list while typing, Enter searches the full history with `svn log --search`, also paged); mark revisions with `space` and view a combined diff with `d`/`Enter`; `p` picks one changed path to open that file's diff at the revision |
| **File history** | `t` shows the selected file/directory `svn log` history; `Enter` in the popup opens that revision's diff, `b` opens its blame, `c` toggles `--stop-on-copy` (start at the branch/copy point instead of the source branch's older history). Scrolling to the bottom loads older revisions (paged, 50 at a time), the title shows how many are loaded, and paging stops at the first revision |
| **File finder** | `Ctrl+p` fzf-style fuzzy file search with highlighted matches; Enter jumps to the file's history, `Ctrl+b` opens its blame |
| **Blame** | `svn blame` with per-revision coloring (status tree `b`, file-history popup `b`, file finder `Ctrl+b`); in the popup `j/k` moves the cursor line, `Enter` opens the diff of that line's revision |
| **Revert** | `svn revert` for the selection, or for the whole commit set when it is non-empty (with confirmation) |
| **Update** | `u` first runs `svn status -u` and shows a scrollable preview (incoming paths, local changes, revisions behind); `svn update` runs only after confirmation. Log tab `o` updates to a revision. Both are confirmed |
| **Switch branch** | `s` opens a branch picker: it lists the repository's switch targets asynchronously (`^/trunk`, `^/branches/*`, `^/tags/*`, from `svn list`), and any URL or `^/path` can be typed instead; `↑/↓` picks from the list and `Enter` confirms an `svn switch` (local changes are kept, conflicts are postponed). The status and branch info refresh afterwards |
| **Conflict details** | `x` shows a read-only summary of the selected conflict (text/property/tree conflict, involved properties, source revisions); svnui deliberately does **not** run `svn resolve` — edit/merge the file and resolve it with svn or your tool |
| **Clean up** | `C` runs `svn cleanup` (confirmed, and warns to make sure no other SVN client is writing): it removes write locks left by an interrupted operation and repairs the E155004/E155037 locked state. The target is the working-copy root, so a checkout started in a subdirectory is repaired as a whole; the status refreshes afterwards. svn errors E155004/E155037 get a hint to press `C` (a global key) |
| **Patch management** | `P` saves working-copy changes as a timestamped patch file (an `svn diff` snapshot; the working copy is not reverted); `3` opens the patches tab (newest first) where `Enter`/`p` previews (reusing the diff popup), `a` applies (`svn patch`, confirmed) and `d` deletes (confirmed). Patches live in the platform data dir; override with `SVNUI_PATCH_DIR` |
| **Filtering** | `/` filters files by path (status tab, popup input, live filtering; Esc clears an active filter) / searches commits (log tab). A `.svnignore` file at the working-copy root (.gitignore syntax) additionally hides matching files/dirs from the status tree; while active the status title shows a `[N hidden by .svnignore]` hint. `4` opens a built-in editor with live syntax checking (`Ctrl+s` saves and applies immediately) |
| **Repository browser (read-only)** | `5` opens a lazy tree of `^/` (trunk/branches/tags); `Enter`/`l` expands a directory or previews a file (`svn cat`), `t` shows its `svn log`. Only list/cat/log — no copy/delete/mkdir/switch writes |
| **Repo info** | `i` opens a repository overview popup: the running svnui and svn client versions, working-copy info (path/URL/branch/revision/last change), remote HEAD comparison (how many revisions behind, last commit), and a change summary (per-status counts + commit-set size), all color-coded |
| **Help** | `?` shows all key bindings; `Ctrl+h` toggles the which-key panel listing shortcuts available for the current context (tab / focused pane / popup) and state (clearly unavailable actions are hidden automatically). Any other key hides the panel and is processed normally |
| **Async execution** | Every svn command runs on a background thread; the UI never blocks and the status bar shows the operation name/elapsed time |


## Install & run

```bash
# requires the Rust toolchain and an svn client >= 1.8 (checked asynchronously
# at startup; older versions get a warning popup)
cargo build --release

# optional diagnostic log (svn subcommands, durations and errors; no commit messages/passwords)
svnui --log-file /tmp/svnui.log

# run inside an SVN working copy
svnui
# or point at a directory inside one; svnui re-roots to the working-copy root
svnui /path/to/working-copy/subdir
```

Prebuilt binaries for Linux (x86_64), macOS (arm64) and Windows (x86_64) are attached to every [GitHub Release](https://github.com/LiuYinCarl/svnui/releases).

## Key bindings

| Key | Action |
| --- | --- |
| `q` / `Ctrl+C` | Quit (deferred while a working-copy mutation is running) |
| `j` / `↓` / `k` / `↑` | Move selection |
| `h` / `←` / `l` / `→` | Collapse / expand directory (an unversioned dir is read from disk so its files can be staged individually) |
| `g` / `G` | Jump to first / last entry |
| `PgUp` / `PgDn` | Page up / down |
| `space` | Stage / unstage (toggle commit set) |
| `A` / `U` | Stage all / unstage all |
| `a` | `svn add` selected unversioned files; with nothing unversioned selected, undo the add for scheduled-add (`A`) paths (`svn revert`, confirmed) |
| `r` | `svn revert` selected files (`A` paths only lose the add schedule, no previous version is restored); when the commit set is non-empty, revert the whole staged set (confirmed) |
| `x` | Show conflict details (read-only; never runs `svn resolve`) |
| `c` | Focus the commit message input |
| `Enter` | Commit (inside the input) |
| `Tab` | Commit input: list recent messages (yours first, others dimmed, author shown in a fixed 10-column leading column), select to fill the message |
| `u` | Preview incoming changes (`svn status -u`), then confirm `svn update` |
| `s` | Switch the working copy to another branch/tag (`svn switch`, status tab) |
| `C` | Clean up the working copy (`svn cleanup`: remove stale write locks, global) |
| `Ctrl+x` | Cancel the running `svn update` / `svn switch` / `svn cleanup` (confirmed; commits cannot be cancelled) |
| `d` | Fullscreen diff |
| `f` | Flat view: M/A/D files only, directory names abbreviated (`a/b/c/file`), middle path segments elided when too long; press again for the tree |
| `b` | Blame file (status tab / file-history popup) |
| `t` | Commit history of the selected file/directory |
| `Ctrl+p` | Fuzzy file finder (Enter opens file history) |
| `Ctrl+b` | File finder: blame the highlighted file |
| `/` | Filter files (status tab, popup input, live) / search commits (log tab, popup input, Enter searches full history) / incremental text search inside diff & blame popups (live highlight, scrolls to match) |
| `n` / `N` | Diff / blame popup search: next / previous match (wraps) |
| `Enter` | Blame popup: diff of the cursor line's revision |
| `h` / `l` | Diff / blame views: scroll long lines left / right (narrow terminals) |
| `[` / `]` | Diff view: jump to the previous / next file section (multi-file diffs) |
| `i` | Repository overview (local info + remote HEAD comparison + change summary) |
| `F5` / `R` | Refresh status / log / patch list / reload the open diff popup |
| `P` | Save working-copy changes as a patch file (snapshot, no revert) |
| `Tab` / `Shift+Tab` | Cycle pane focus within the tab (status: tree/diff/commit, log: list/details); in the commit input `Tab` opens the recent-message picker instead. Use `1`-`5` to switch tabs |
| `p` | Log tab: pick a changed path and diff that file at the revision |
| `m` | Log tab: show only the current user's commits (latest 200 revisions; older own commits prefetched 20 at a time; press again for all) |
| `c` | File-history popup: toggle `--stop-on-copy` |
| `5` | Read-only repository browser (branches/tags/files) |
| `1` / `2` / `3` / `4` / `5` | Status / log / patches / `.svnignore` editor / repository tabs |
| `Enter` / `d` | Log tab: diff of the selected (or marked) revisions |
| `space` | Log tab: mark / unmark revision |
| `o` | Log tab: update working copy to the selected revision |
| `v` | Log tab: full commit info |
| `Enter` / `p` | Patches tab: preview patch (diff view) |
| `a` | Patches tab: apply patch (`svn patch`, confirmed) |
| `d` | Patches tab: delete patch file (confirmed) |
| `Ctrl+h` | Toggle the which-key shortcut panel (bottom overlay; lists the operations available for the current context and state, with clearly unavailable actions hidden; any other key hides it and executes normally). Note: the terminal should send `0x7F` for Backspace (`0x08` for Ctrl+h); in the `.svnignore` editor `Ctrl+h` also toggles the panel, so use Backspace to delete |
| `?` | Help |
| `Esc` | Close popup / cancel / clear the status-tab file filter (while searching: first cancels input or clears highlights, a second press closes the popup) |

## CI/CD

[![CI](https://github.com/LiuYinCarl/svnui/actions/workflows/ci.yml/badge.svg)](https://github.com/LiuYinCarl/svnui/actions/workflows/ci.yml)
[![Release](https://github.com/LiuYinCarl/svnui/actions/workflows/bump.yml/badge.svg)](https://github.com/LiuYinCarl/svnui/actions/workflows/bump.yml)

`.github/workflows/` contains four pipelines:

- **ci.yml** — runs on push / PR: fmt, clippy (zero-warning gate), **cargo-deny dependency audit** (RUSTSEC advisories, license allow-list, dependency sources and duplicate versions, policy in `deny.toml`), full tests on Linux/macOS, coverage gate (≥ 80%), release builds on three platforms, and headless stress tests: a parallel matrix of 13 popular open-source repos across languages — redis / tmux (C), clap (Rust), slugify (JS), ts-node (TS), requests (Python), gin (Go), nlohmann/json (C++), gson (Java), jekyll (Ruby), composer (PHP), elixir (Elixir), ohmyzsh (Shell) — each shallow-cloned at depth 500, converted to SVN with git2svn, and driven through 60 randomized rounds (15-minute cap per leg); the source commit is logged so failures can be reproduced.
- **bump.yml** — runs on every push to master/main: bumps the patch version in `Cargo.toml`, commits it (message carries `[skip ci]` so it doesn't trigger itself), tags `vX.Y.Z`, pushes, then calls release.yml to publish. Multiple pushes to the same branch are serialized; a queued run first syncs the branch tip so it never computes a stale version.
- **release.yml** — runs on `v*` tags (also called by bump.yml): verifies the tag matches the `Cargo.toml` version, builds release binaries on Linux (x86_64), macOS (arm64) and Windows (x86_64), and creates a GitHub Release.
- **reconcile.yml** — runs on every push to master/main and on demand: reads the version in `Cargo.toml`, creates the `vX.Y.Z` tag if missing, and publishes the GitHub Release if missing; it is a no-op when the release already exists. Shares a concurrency group with bump.yml so both cannot create the same tag.

### Releasing

Day to day, just push to master/main: bump.yml bumps the patch version and releases automatically — no manual steps.
**Do not** commit a manual version bump with `[skip ci]` and push it together with code changes — GitHub skips every workflow of that push (including bump.yml and reconcile.yml), so nothing gets bumped, tagged or released.

For a minor/major release, set `version` in `Cargo.toml` to the target before pushing (bump only increments the patch part on top of it). You can also tag manually (the tag `vX.Y.Z` must match the `Cargo.toml` version):

```bash
git tag v0.2.0
git push origin v0.2.0
```

If the tagged commit message carries `[skip ci]` (as the automated bump commit does), GitHub skips every
workflow for that push — including the tag-triggered `release.yml`. Dispatch it manually instead (the tag
must already be pushed and match the `Cargo.toml` version):

```bash
gh workflow run release.yml -f tag=v0.2.0
```

## Performance (very large SVN projects)

Optimized for working copies with 100k+ files:

- O(n) tree construction (single HashMap assembly pass)
- Virtualized tree / diff / blame rendering: each draw only processes the visible window
- Cached per-directory staged counts, zero recomputation while navigating
- `cargo bench --bench tree` (criterion benchmarks) + `cargo test perf` (CI time gates against complexity regressions)

## Design notes

The architecture follows gitui:

- `src/main.rs` — terminal setup, event loop (`crossbeam_channel::select` multiplexing input / async svn results / spinner ticks)
- `src/app.rs` — app state, tabs, popup stack, async operation dispatch (gitui's `App`/`Gitui`)
- `src/queue.rs` — inter-component event queue (gitui's `Queue` + `NeedsUpdate`)
- `src/svn/` — svn CLI wrapper and output parsers (gitui's `asyncgit`): all operations run on threads and report back over channels
- `src/components/` — file tree, diff, log, blame, commit input, help, etc. (gitui's `components/`)
- `src/popups/` — confirm, message, output viewer, fullscreen diff, etc. (gitui's `popups/`)
- `src/keys.rs` — central key-binding definitions (gitui's `keys/`)

SVN has no staging area like git, so "staging" is implemented as a **commit set**: the files marked to go into the next commit; staging an unversioned file runs `svn add` automatically; staging a missing (`!`) file/directory deleted from disk runs `svn rm` to schedule the deletion — otherwise `svn commit` would silently skip it and the deletion could never be recorded; committing with an empty set is rejected. Undo a mistaken `svn add` with `svn revert` (in the status tab press `a` or `r` on the `A` path, confirmed); a plain new file stays on disk and becomes unversioned again.

## Testing

```bash
cargo test                 # unit/integration tests (some create real temporary SVN repos)
cargo llvm-cov             # coverage report (needs cargo-llvm-cov + llvm-tools-preview)
cargo clippy --all-targets # zero warnings
cargo deny check           # dependency audit: RUSTSEC advisories / licenses / sources / duplicates (needs cargo-deny)
```

Test strategy:

- **Parsers / models**: unit tests against sample svn output
- **UI components**: off-screen rendering with `ratatui::TestBackend` driven by synthetic crossterm events
- **svn command layer**: tests `svnadmin create` a temporary repo and run real status/diff/log/blame/add/revert/commit/update/list/cat
- **App state machine**: feeds `AsyncSvnNotification` and `InternalEvent` directly to cover every branch, including error paths
- **Event loop**: `run()` is generic and driven to exit via TestBackend

The full workflow is verified on macOS (svn 1.14.5).
