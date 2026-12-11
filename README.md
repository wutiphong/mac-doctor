# mac-doctor

A terminal "system doctor" for macOS, in the spirit of the GUI cleaner/optimizer apps -
but transparent: every change is shown and confirmed first, cleaning only moves things to
the Trash, and nothing runs as root unless you approve that one command.

| Tab | What it does |
|-----|--------------|
| 1 Dashboard | Live CPU (per core), memory + pressure, swap, network, disk, battery health, thermal, top processes, health summary |
| 2 Cleaner | Caches, developer junk (Xcode, Gradle, npm, Docker...), project `node_modules`/`Pods`/`target`, large files, old downloads, unused apps. Moves to Trash. |
| 3 Processes | Sort/filter all processes, quit or force-kill (sudo for other users) |
| 4 Startup | Launch agents/daemons: enable/disable (reversible), spot orphans whose app was deleted |
| 5 Maintenance | Health checks with one-key fixes (FileVault, firewall, Gatekeeper, SIP, SMART, FDA, Trash...) and tasks (flush DNS, rebuild Spotlight / Launch Services, thin TM snapshots, brew upkeep...) |

## Install
```bash
cargo build --release
cp target/release/mac-doctor ~/bin/      # or anywhere on PATH
```

## Use
```bash
mac-doctor               # TUI, press ? on any tab for keys
mac-doctor --quick       # skip the slow large-file and app scans
mac-doctor --report      # print a report and exit
```
Give your terminal **Full Disk Access** (System Settings > Privacy & Security) for complete
results; without it the Trash, Mail, Messages and Safari folders can't be read.

## Safety
- Cleaning = move to Trash (Put Back works). Only `T` (Empty Trash) deletes permanently.
- Protected: home folder roots, Documents/Desktop/Downloads/Pictures..., Keychains,
  Preferences, iCloud, Mail, Messages, `.ssh`, `.gnupg`, Photos libraries. Symlinks are
  moved as links, never followed.
- Company-managed / security software (CrowdStrike, Forcepoint, Jamf, Zscaler, ...) and
  core macOS processes are never disabled, killed or trashed.
