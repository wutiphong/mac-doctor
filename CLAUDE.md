# mac-doctor

Rust TUI "system doctor" for macOS: live resources, disk cleanup, processes, startup items,
health checks and maintenance tasks.

## Build / run / test
```bash
cargo build --release
./target/release/mac-doctor                 # TUI
./target/release/mac-doctor --quick         # skip large-file + app scans
./target/release/mac-doctor --report        # one-shot text report, no TUI (read-only)
./target/release/mac-doctor --check-updates # also check Sparkle app feeds online (Maintenance > Updates)
./target/release/mac-doctor --check         # health checks, print WARN/FAIL, macOS notification if any
cargo test                                  # unit + safety regression tests (fake HOME in tempdirs)
cargo clippy --release                      # keep at 0 warnings
```
TUI smoke test without touching real files (drive it with tmux send-keys / capture-pane):
```bash
HOME=/path/to/fakehome MAC_DOCTOR_TRASH=rename ./target/release/mac-doctor --min-mb 0 --quick
```
`MAC_DOCTOR_TRASH=rename` forces rename-into-`$HOME/.Trash` (no `/usr/bin/trash`, no Finder),
so a fake HOME never sends files to the real user's Trash.

## Release
- Version in `Cargo.toml` (alpha for now: `0.1.0-alpha.N`). Bump it, commit `Release vX`, push
  main, then push the tag `vX`: `.github/workflows/release.yml` (same pipeline as podlight, macOS
  only) gates on fmt/clippy/test, cargo audit/deny, zizmor and CodeQL, builds arm64 + x86_64,
  brew-installs the formula from `packaging/homebrew/formula.sh`, publishes the GitHub Release
  (pre-release for `-` tags) with notes from `packaging/release-notes.sh`, and the `tap` job
  (environment `release`, approval + `TAP_GITHUB_TOKEN`) commits `Formula/mac-doctor.rb` to
  wutiphong/homebrew-tap. Dry run: Actions > Release > Run workflow on a branch.
- CI (`ci.yml`) runs on macOS: tests need launchctl, sh and macOS paths.

## Hard rules
- **Never delete permanently** except the explicit "Empty Trash" action (`T`). All cleaning =
  move to Trash. Never add `remove_dir_all` / `remove_file` / `rm` code paths for user data.
- **Every destructive or system-changing action needs a confirm dialog** that lists exactly
  what will happen (paths or the literal commands).
- **sudo only per action, after confirm**, and always in the real terminal (TUI suspended via
  `run_in_terminal`) so sudo prompts normally. The app itself never runs as root.
- **Never touch company-managed / security software** (`managed.rs`): no disable, kill or trash.
  Also refused: `com.apple.*` launchd items and core macOS processes (`CRITICAL_PROCS`).
- **Never delete real files while testing.** Tests use `tempfile` fake homes and
  `TrashMode::RenameOnly`. Ask the user before anything touches their real home folder.
- Commands are argv vectors (`util::Cmd`), not shell strings. `Cmd::sh` only for fixed literals.
- sudo runs `/usr/bin/sudo` with the program from /usr/bin, /bin, /usr/sbin, /sbin only
  (`util::which_system`), never via the user's PATH. Commands run with HOME as cwd.
- Managed-software checks go through `managed::is_managed_path` / `is_managed_process` at every
  trash/kill entry point (Plan::build, trash_paths, Browse, kill_refusal), not only in one view.
- Sorting items whose size/level atomics change in the background: `sort_by_cached_key` only
  (a key that changes mid-sort makes Rust's sort panic). Never hold the metrics lock while sleeping.

## Architecture (src/)
- `main.rs` - args (clap), event loop, `run_in_terminal` (suspend TUI for commands/sudo).
- `app.rs` - all state + key handling. Approved actions go `Modal::Confirm` -> `deferred`
  (executed after a "Working..." frame) -> optional `terminal_request`.
- `runner.rs` - in-app command runner: non-sudo commands run on a background thread (stdin
  closed, `setsid` = no controlling tty so nothing can prompt behind the TUI, cwd HOME),
  stdout/stderr streamed into `Modal::Run` (ANSI stripped, `\r` rewrites the line). Esc cancels
  (SIGTERM to the session, again = SIGKILL). Used by Cleaner cleanup commands and Maintenance
  tasks (`RunIn::View`); sudo commands and `cleaner::NEEDS_TTY` (interactive pickers) still go
  to `run_in_terminal`.
- `ui.rs` - ratatui drawing only. 6 tabs: Dashboard, Cleaner, Processes, Startup, Maintenance, Network.
- `theme.rs` - palettes (dark, light, terminal, claude) + shared styles; `t` opens a picker with live preview, saved in
  `~/Library/Application Support/mac-doctor/theme`, `--theme` overrides. No colours in `ui.rs`.
- `safety.rs` - `Ctx` (HOME-derived paths), `can_trash()` (PROTECTED + PROTECTED_TREES,
  parent dirs resolved so symlinked folders can't escape), `move_to_trash()`
  (symlinks via rename only -> `/usr/bin/trash` -> Finder AppleScript -> rename).
- `cleaner.rs` - `KNOWN` table `(level, label, path, mode, cmd, fallback, note)`, `Item`
  (atomics, shared with scanner threads), `Scanner` (background thread; sizes via rayon
  parallel walker `dir_kb`, like `du -sk`), `Plan` (dedupe children, refuse protected/CAREFUL),
  `export_script` (shell-quoted, all commented out).
- `metrics.rs` - sysinfo sampler thread (`--interval`, default 1.5 s): CPU/cores, memory,
  pressure (sysctl), swap, load, net rates, disk (statvfs on /System/Volumes/Data), battery
  (pmset + ioreg), thermal, processes (other users' uid/rss/cpu/age filled from `ps`, cached 5 s).
  The process list (the costly part) is only sampled while Dashboard/Processes is shown
  (`WANT_PROCS`, set in `App::set_tab`).
- `events.rs` - event-driven values, no polling: thermal (notify `com.apple.system.thermalpressurelevel`
  + its state), power/battery (notify `com.apple.system.powersources*`, then re-read pmset/ioreg),
  memory pressure (dispatch source). Stored in `events::STATE`, patched into the shared `Metrics`
  at once and copied into every sample; a source that fails to register stays polled.
- `startup.rs` - LaunchAgents (user/global) + LaunchDaemons; disabled state from
  `launchctl print-disabled`, running from `launchctl list` / `launchctl print system`.
  Toggle = `launchctl disable|enable` + `bootout|bootstrap` (reversible). Remove = own agents only.
  Enter = details view from `launchctl print` (read-only; falls back to the plist if not loaded).
- `uninstall.rs` - app uninstaller (Apps view: Enter) and orphans (Apps view: `L`). Leftovers by
  bundle id in ~/Library (`ID_DIRS`, an id nested under a *longer* installed id belongs to that
  app), app groups and app-name folders as REVIEW. Preferences (protected tree), LaunchAgents
  (need bootout: Startup tab) and system-wide files are `Mode::Manual` with instructions.
  Orphans: id-named entries no installed app / embedded bundle / pluginkit extension / launchd
  label owns; Apple ids skipped; all REVIEW. Shown as a titled Browse level (`BrowseLevel.title`);
  a plan containing an `.app` needs the app name typed.
- `btm.rs` - Startup > Login items: `sfltool dumpbtm` (no sudo on macOS 27), current UID's
  section only, types that run (login item, agent, legacy agent, background tasks...). Read-only:
  no supported command toggles them; `o` opens System Settings > Login Items.
- `ext.rs` - Startup > Extensions: `pluginkit -mAvvv` (macOS's own hidden unless `a`) and
  `systemextensionsctl list` (read-only). Space = `pluginkit -e ignore|use -i <id>` after confirm;
  Apple, managed and system extensions refused.
- `net.rs` - Network tab (read-only): route/ipconfig/scutil/networksetup, ping gateway + 1.1.1.1,
  DNS lookup timing, `lsof -FpcLun` listening TCP ports (PUBLIC = bound to all interfaces; `x`/`K`
  go through `App::ask_kill`), Wi-Fi from `system_profiler SPAirPortDataType -xml` *after* the
  pings (it makes the card scan, which stalls traffic). `n` runs `networkQuality` in the run view.
  A terminal without Local Network permission can't ping the router (tmux tests hit this).
- `updates.rs` - Maintenance > Updates: `brew outdated --formula|--cask --verbose --greedy`
  (HOMEBREW_NO_AUTO_UPDATE) + `mas outdated` if installed; Enter = `brew upgrade [--cask] x` /
  `mas upgrade id` in the run view, then re-check. Sparkle feeds (SUFeedURL, https only, curl
  10 s) only after `s` + confirm listing the hosts, or `--check-updates`; beta channels skipped.
- `dupes.rs` - Cleaner > Duplicates (starts after 1 s in the view via `App::tick_dupes`; leaving
  the view or Esc sets `dup_cancel`; `r` re-scans; old results kept on cancel): files 1 MB+ in Downloads/Documents/Desktop/
  Movies/Music/Pictures (no hidden, .app, *library bundles, ~/Music/Music, symlinks; one path per
  inode; iCloud dataless files skipped so nothing downloads). Size -> first+last 64 KB -> 128-bit
  content hash. Kept copy (not accidental, then oldest) is CAREFUL so `Plan` never empties a
  group; other copies SAFE only if `accidental()` (Downloads/Desktop, `x copy`, `x (1)`, `x 2`),
  else REVIEW (game/app data keeps identical files on purpose); `K` keeps another;
  `ask_clean` re-checks the kept copy exists with the same size.
- Browse `v`: squarified treemap (`ui::squarify`, cells counted 2 units tall).
- `security.rs` - health checks "XProtect definitions" (`xprotect version`, WARN > 60 days) and
  "Suspicious launch items" (adware name list, program in /tmp or /Users/Shared or a hidden
  folder, unsigned per `codesign -v`). Points to Startup; never removes anything itself.
- `history.rs` - Cleaner > History: every trash by the app (Clean, Uninstall, Duplicates, Remove
  agent, daily check off) appended to `~/Library/Application Support/mac-doctor/history.tsv`
  (`history::trash` wraps `move_to_trash`; a folder's contents = one summary line). ~/.Trash
  can't be listed without Full Disk Access but known names can be stat'ed/renamed: the plain
  name is recorded only if it wasn't taken before; a clash (`name HH-MM-SS-mmm.ext`) is found via
  Finder at put-back time. `u` puts back (never replaces an existing path).
- Cleaner `/` search: words (any case) over label + path in every view; `App::matches`.
- `config.rs` - remembered settings in `~/Library/Application Support/mac-doctor/config` (key = value,
  unknown lines kept): min_mb/days/large_mb/interval (`,` Settings modal; `main::parse_args` uses
  them only for flags not given on the command line), Cleaner filter/sort, Processes sort,
  `hide = <path>` (Cleaner `H`; hides the path and everything under it; Duplicates hides the
  group's folder; `.` shows hidden).
- `growth.rs` - daily size snapshots of Candidates + Projects in `sizes.tsv` (35 days), written
  by the app after the first full scan (`App::tick_growth`) and by `--check`; growth vs the oldest
  snapshot within 7 days: Cleaner column (`+1.2 GB/6d`), sort "growth", health check
  "Growth (7 days)" (WARN >= 5 GB).
- `maint.rs` - health checks (parallel, each with an optional `Fix`) and maintenance `tasks()`;
  `--check` (`check_and_notify`, osascript notification with the text as argv). Task
  "Daily check notification" is handled by the app: writes/loads or unloads/trashes
  `~/Library/LaunchAgents/local.mac-doctor.check.plist` (`<exe> --check` at 10:00). Privacy task:
  Recent Items lists to the Trash via /usr/bin/trash (only listed with Full Disk Access) + QL cache;
  `--report` printer.

## Status
- Built and smoke-tested on macOS 27.2 / Apple M4 (tmux-driven, fake HOME): dashboard,
  cleaner `a` -> `d` -> `y` regression, startup refusal of managed agents, kill refusal.
- Not yet exercised for real: the daily-check LaunchAgent (load + notification at 10:00), the
  privacy task with Full Disk Access, uninstalling a real app (root-owned apps in /Applications may need
  Finder's admin prompt), sudo tasks, launchctl enable/disable, Finder trash path with
  Put Back, Empty Trash, Apps-tab trashing. Try these by hand first.

## Ideas
- Login items (Background Task Management) - needs `sfltool dumpbtm` (sudo).
- App uninstaller: find leftovers (Containers, Application Support, Preferences) by bundle id.
- Persist settings (thresholds, hidden items) in `~/Library/Application Support/mac-doctor`.
- Signed/notarized universal binary + Homebrew tap.
