# mac-doctor

A terminal "system doctor" for macOS, in the spirit of the GUI cleaner/optimizer apps -
but transparent: every change is shown and confirmed first, cleaning only moves things to
the Trash (and can be put back), and nothing runs as root unless you approve that one command.

> **Alpha.** It is used daily on macOS 27 / Apple Silicon, but expect rough edges. Every
> change it makes goes through a confirm dialog that lists exactly what will happen.

| Tab | What it does |
|-----|--------------|
| 1 Dashboard | Live CPU (per core), memory + pressure, swap, network, disk, battery health, thermal, top processes, health summary |
| 2 Cleaner | Caches and developer junk (Xcode, Gradle, npm, Docker...), project `node_modules`/`Pods`/`target`, large files, old downloads, apps with their leftovers (uninstaller), leftovers of removed apps, duplicate files, a folder browser with a treemap, and the history of what was moved to the Trash (put back with `u`). Shows what grew in the last week. |
| 3 Processes | Sort/filter all processes, quit or force-kill (sudo for other users) |
| 4 Startup | Launch agents/daemons (enable/disable, reversible; orphans), login items and background tasks, app extensions (turn off/on) |
| 5 Maintenance | Health checks with one-key fixes (FileVault, firewall, Gatekeeper, SIP, XProtect, suspicious launch items, SMART, Trash...), tasks (flush DNS, rebuild Spotlight / Launch Services, Homebrew, privacy...) shown right in the app, and updates (Homebrew, App Store; app feeds on request) |
| 6 Network | Interface, IP, gateway, DNS, Wi-Fi signal, ping and DNS checks, listening TCP ports, `networkQuality` |

## Install

With [Homebrew](https://brew.sh):
```bash
brew install wutiphong/tap/mac-doctor
```

From source (Rust stable):
```bash
cargo install --git https://github.com/wutiphong/mac-doctor
```

## Use
```bash
mac-doctor                  # TUI: press ? on any tab for its keys, , for settings
mac-doctor --quick          # skip the slow large-file and app scans
mac-doctor --report         # print a report and exit
mac-doctor --check          # health checks; a notification if something needs attention
mac-doctor --check-updates  # also check apps' own update feeds (contacts their servers)
```
Give your terminal **Full Disk Access** (System Settings > Privacy & Security) for complete
results; without it the Trash, Mail, Messages, Safari and Recent Items can't be read.

Maintenance > Tasks > "Daily check notification" adds a login agent that runs
`mac-doctor --check` every day at 10:00 (run the task again to remove it).

Settings, hidden items, the Trash history and size snapshots live in
`~/Library/Application Support/mac-doctor/`.

## Safety
- Cleaning = move to Trash (Put Back works, and Cleaner > History puts things back). Only
  `T` (Empty Trash) deletes permanently.
- Protected: home folder roots, Documents/Desktop/Downloads/Pictures..., Keychains,
  Preferences, iCloud, Mail, Messages, `.ssh`, `.gnupg`, Photos libraries. Symlinks are
  moved as links, never followed.
- Company-managed / security software (CrowdStrike, Forcepoint, Jamf, Zscaler, ...) and
  core macOS processes are never disabled, killed or trashed.
- Duplicates always keep one copy per group; copies outside Downloads/Desktop (often app or
  game data) are never selected for you.
- It only goes online for the Network tab's checks (ping to your router and 1.1.1.1, DNS
  lookups, `networkQuality` when you press `n`) and the app update feeds you ask for.

## License

[MIT](LICENSE)
