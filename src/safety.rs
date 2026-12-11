//! Safety gate and Trash handling. Everything destructive goes through here.
//!
//! Rules:
//! - Nothing is ever deleted permanently except the explicit "Empty Trash" action.
//! - `can_trash()` refuses protected folders/trees and anything outside HOME except
//!   `/Applications/**.app`. It also resolves parent directories so a symlinked folder
//!   can't smuggle a path outside HOME or into a protected tree.
//! - Symlinks are moved with `rename()` only, so the link moves and never its target.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::util::tilde_with;

pub struct Ctx {
    pub home: String,
    pub real_home: String,
    pub trash: String,
    protected: HashSet<String>,
    trees: Vec<String>,
}

const PROTECTED: &[&str] = &[
    "",
    "Library",
    "Library/Application Support",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Caches",
    "Library/Developer",
    "Library/LaunchAgents",
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Public",
    "Applications",
    ".Trash",
    ".config",
    ".local",
    ".cache",
];

const PROTECTED_TREES: &[&str] = &[
    "Library/Keychains",
    "Library/Preferences",
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Mail",
    "Library/Messages",
    ".ssh",
    ".gnupg",
    ".Trash",
];

static CTX: OnceLock<Ctx> = OnceLock::new();

/// The process-wide context, built from $HOME.
pub fn ctx() -> &'static Ctx {
    CTX.get_or_init(|| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        Ctx::new(&home)
    })
}

/// Lexical normalisation like Python's os.path.normpath (no filesystem access).
pub fn normpath(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            _ => out.push(part),
        }
    }
    let joined = out.join("/");
    if abs {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

fn join(a: &str, b: &str) -> String {
    if b.is_empty() {
        a.to_string()
    } else if a.ends_with('/') {
        format!("{}{}", a, b)
    } else {
        format!("{}/{}", a, b)
    }
}

impl Ctx {
    pub fn new(home: &str) -> Ctx {
        let home = normpath(home);
        let real_home = std::fs::canonicalize(&home)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| home.clone());
        Ctx {
            trash: join(&home, ".Trash"),
            protected: PROTECTED
                .iter()
                .map(|p| normpath(&join(&home, p)))
                .collect(),
            trees: PROTECTED_TREES.iter().map(|p| join(&home, p)).collect(),
            real_home,
            home,
        }
    }

    pub fn lib(&self, rel: &str) -> String {
        join(&join(&self.home, "Library"), rel)
    }

    pub fn home_join(&self, rel: &str) -> String {
        join(&self.home, rel)
    }

    pub fn expand(&self, p: &str) -> String {
        if p == "~" {
            self.home.clone()
        } else if let Some(rest) = p.strip_prefix("~/") {
            join(&self.home, rest)
        } else {
            p.to_string()
        }
    }

    pub fn tilde(&self, p: &str) -> String {
        tilde_with(&self.home, p)
    }

    fn allowed(&self, p: &str) -> bool {
        if self.protected.contains(p) || p.contains(".photoslibrary") {
            return false;
        }
        for t in &self.trees {
            if p == t || p.starts_with(&format!("{}/", t)) {
                return false;
            }
        }
        if p.starts_with(&format!("{}/", self.home)) {
            return true;
        }
        p.starts_with("/Applications/") && p.ends_with(".app")
    }

    /// Check the path as written and where it really lives: every parent directory is
    /// resolved (a symlinked folder may point outside HOME or into a protected tree), but
    /// not the last component, so a symlink is judged as the link itself.
    pub fn can_trash(&self, path: &str) -> bool {
        let p = normpath(path);
        if !self.allowed(&p) {
            return false;
        }
        let pp = Path::new(&p);
        let (Some(parent), Some(name)) = (pp.parent(), pp.file_name()) else {
            return false;
        };
        let real_parent = std::fs::canonicalize(parent)
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_else(|_| parent.to_string_lossy().into_owned());
        let mut real = join(&real_parent, &name.to_string_lossy());
        if real == self.real_home || real.starts_with(&format!("{}/", self.real_home)) {
            real = format!("{}{}", self.home, &real[self.real_home.len()..]);
        }
        self.allowed(&real)
    }
}

pub fn is_symlink(p: &str) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn lexists(p: &str) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrashMode {
    /// /usr/bin/trash, then Finder (supports Put Back), then rename into ~/.Trash.
    System,
    /// Only rename into ~/.Trash. Used by tests and MAC_DOCTOR_TRASH=rename.
    RenameOnly,
}

pub fn trash_mode() -> TrashMode {
    match std::env::var("MAC_DOCTOR_TRASH").as_deref() {
        Ok("rename") => TrashMode::RenameOnly,
        _ => TrashMode::System,
    }
}

fn rename_to_trash(ctx: &Ctx, p: &str, errors: &mut Vec<String>) {
    let name = Path::new(p.trim_end_matches('/'))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let _ = std::fs::create_dir_all(&ctx.trash);
    let mut dest = join(&ctx.trash, &name);
    let mut n = 1;
    while lexists(&dest) {
        dest = join(
            &ctx.trash,
            &format!("{} {}-{}", name, crate::util::timestamp(), n),
        );
        n += 1;
    }
    if let Err(e) = std::fs::rename(p, &dest) {
        errors.push(format!("{}: {}", ctx.tilde(p), e));
    }
}

const FINDER_DELETE: &[&str] = &[
    "on run argv",
    "set fs to {}",
    "repeat with p in argv",
    "set end of fs to ((POSIX file (p as text)) as alias)",
    "end repeat",
    "tell application \"Finder\" to delete fs",
    "end run",
];

/// Check a batch again right before handing it to `trash`/Finder (both resolve symlinks):
/// a path that became a symlink since the first check is moved as a link instead, and one
/// that no longer passes `can_trash` is skipped.
fn recheck(ctx: &Ctx, batch: &[String], errors: &mut Vec<String>) -> Vec<String> {
    let mut ok = Vec::with_capacity(batch.len());
    for p in batch.iter().filter(|p| lexists(p)) {
        if !ctx.can_trash(p) {
            errors.push(format!("{}: protected, skipped", ctx.tilde(p)));
        } else if is_symlink(p) {
            rename_to_trash(ctx, p, errors);
        } else {
            ok.push(p.clone());
        }
    }
    ok
}

/// Move paths to the Trash. Every path must already have passed `can_trash`.
/// Returns error strings (empty on full success).
pub fn move_to_trash(ctx: &Ctx, paths: &[String], mode: TrashMode) -> Vec<String> {
    let mut errors = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for p in paths.iter().filter(|p| lexists(p)) {
        if !ctx.can_trash(p) {
            errors.push(format!("{}: protected, skipped", ctx.tilde(p)));
        } else if is_symlink(p) {
            // Finder's "as alias" (and maybe /usr/bin/trash) resolves links: move the link itself.
            rename_to_trash(ctx, p, &mut errors);
        } else {
            rest.push(p.clone());
        }
    }
    if mode == TrashMode::System {
        if !rest.is_empty() && Path::new("/usr/bin/trash").exists() {
            for c in rest.chunks(200) {
                let c = recheck(ctx, c, &mut errors);
                let _ = Command::new("/usr/bin/trash")
                    .args(c)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            rest.retain(|p| lexists(p));
        }
        for c in rest.chunks(100) {
            let c = recheck(ctx, c, &mut errors);
            if c.is_empty() {
                continue;
            }
            let mut cmd = Command::new("/usr/bin/osascript");
            for line in FINDER_DELETE {
                cmd.arg("-e").arg(line);
            }
            match cmd
                .args(&c)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
            {
                Ok(o) if !o.status.success() => {
                    let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    if !e.is_empty() {
                        errors.push(format!(
                            "Finder: {}",
                            e.chars().take(160).collect::<String>()
                        ));
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        rest.retain(|p| lexists(p));
    }
    for p in rest.iter().filter(|p| lexists(p)) {
        rename_to_trash(ctx, p, &mut errors);
    }
    errors
}

pub const EMPTY_TRASH: &str = "tell application \"Finder\" to empty trash";

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn fake_home() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        for p in [
            "Library/Caches/app",
            "Library/Preferences",
            "Documents",
            ".Trash",
            ".ssh",
        ] {
            fs::create_dir_all(home.join(p)).unwrap();
        }
        let ctx = Ctx::new(home.to_str().unwrap());
        (d, ctx)
    }

    #[test]
    fn normpath_works() {
        assert_eq!(normpath("/a//b/./c/../d/"), "/a/b/d");
        assert_eq!(normpath("/.."), "/");
    }

    #[test]
    fn protected_paths_refused() {
        let (_d, c) = fake_home();
        let h = c.home.clone();
        assert!(!c.can_trash(&h));
        assert!(!c.can_trash(&format!("{}/Documents", h)));
        assert!(!c.can_trash(&format!("{}/Library/Caches", h)));
        assert!(!c.can_trash(&format!("{}/Library/Preferences/x.plist", h)));
        assert!(!c.can_trash(&format!("{}/.ssh/id_rsa", h)));
        assert!(!c.can_trash(&format!("{}/.Trash/foo", h)));
        assert!(!c.can_trash(&format!("{}/Pictures/Photos Library.photoslibrary", h)));
        assert!(!c.can_trash("/etc/hosts"));
        assert!(!c.can_trash("/Applications"));
        assert!(c.can_trash("/Applications/Foo.app"));
        assert!(c.can_trash(&format!("{}/Library/Caches/app", h)));
        assert!(c.can_trash(&format!("{}/Documents/../Library/Caches/app", h)));
        assert!(!c.can_trash(&format!("{}/Library/Caches/../../Documents", h)));
    }

    #[test]
    fn symlinked_parent_outside_home_refused() {
        let (d, c) = fake_home();
        let outside = d.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "keep").unwrap();
        let link = format!("{}/Library/Caches/evil", c.home);
        symlink(&outside, &link).unwrap();
        // the link itself may be trashed (moves the link)...
        assert!(c.can_trash(&link));
        // ...but nothing reached through it
        assert!(!c.can_trash(&format!("{}/precious.txt", link)));
        // link into a protected tree
        let link2 = format!("{}/Library/Caches/prefs", c.home);
        symlink(format!("{}/Library/Preferences", c.home), &link2).unwrap();
        assert!(!c.can_trash(&format!("{}/x.plist", link2)));
    }

    #[test]
    fn trashing_symlink_moves_link_not_target() {
        let (d, c) = fake_home();
        let outside = d.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "keep").unwrap();
        let link = format!("{}/Library/Caches/evil", c.home);
        symlink(&outside, &link).unwrap();
        // even in System mode a symlink only goes through rename()
        let errs = move_to_trash(&c, std::slice::from_ref(&link), TrashMode::System);
        assert!(errs.is_empty(), "{:?}", errs);
        assert!(!lexists(&link));
        assert!(outside.join("precious.txt").exists());
        assert!(is_symlink(&format!("{}/evil", c.trash)));
    }

    #[test]
    fn move_refuses_protected_even_if_asked() {
        let (_d, c) = fake_home();
        let doc = format!("{}/Documents", c.home);
        let errs = move_to_trash(&c, std::slice::from_ref(&doc), TrashMode::RenameOnly);
        assert_eq!(errs.len(), 1);
        assert!(Path::new(&doc).is_dir());
    }

    #[test]
    fn rename_collision_gets_unique_name() {
        let (_d, c) = fake_home();
        for _ in 0..2 {
            let f = format!("{}/Library/Caches/app/a.bin", c.home);
            fs::write(&f, "x").unwrap();
            assert!(move_to_trash(&c, &[f], TrashMode::RenameOnly).is_empty());
        }
        assert_eq!(fs::read_dir(&c.trash).unwrap().count(), 2);
    }

    #[test]
    fn recheck_moves_a_swapped_in_symlink_as_a_link() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        let outside = d.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "keep").unwrap();
        fs::create_dir_all(home.join(".Trash")).unwrap();
        fs::create_dir_all(home.join("Library/Caches/x")).unwrap();
        let c = Ctx::new(home.to_str().unwrap());
        let p = home.join("Library/Caches/x").to_string_lossy().into_owned();
        // checked as a folder, then swapped for a symlink before the trash call
        fs::remove_dir(&p).unwrap();
        std::os::unix::fs::symlink(&outside, &p).unwrap();
        let mut errs = vec![];
        let left = recheck(&c, std::slice::from_ref(&p), &mut errs);
        assert!(left.is_empty(), "symlink must not reach trash/Finder");
        assert!(errs.is_empty(), "{:?}", errs);
        assert!(outside.join("precious").exists());
        assert!(!lexists(&p));
    }
}
