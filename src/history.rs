//! History of what mac-doctor moved to the Trash, and putting things back.
//!
//! One line per item in `~/Library/Application Support/mac-doctor/history.tsv`:
//! `time \t original path \t KB \t source \t name in ~/.Trash (or empty)`.
//!
//! ~/.Trash can't be listed without Full Disk Access, but a known name can be checked and
//! renamed. So the Trash name is worked out when trashing: the plain name if nothing had it
//! before; `/usr/bin/trash` names a clash `<name> HH-MM-SS-mmm<.ext>`, which is looked up
//! through Finder when putting back. Restoring never replaces anything at the original path.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use crate::safety::{self, Ctx, TrashMode};
use crate::util;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub time: u64,
    pub path: String,
    pub kb: u64,
    pub source: String,
    /// name inside ~/.Trash, when known
    pub trash: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// in the Trash (its name is known and it is there)
    InTrash,
    /// back at its original path
    Back,
    /// not found: the Trash was emptied, it was put back elsewhere, or the name is unknown
    Unknown,
    /// "contents of" entries (cache folders): many items, not restorable here
    Summary,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::InTrash => "in Trash",
            Status::Back => "back in place",
            Status::Unknown => "not in Trash",
            Status::Summary => "contents",
        }
    }
}

pub fn file(ctx: &Ctx) -> String {
    ctx.lib("Application Support/mac-doctor/history.tsv")
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn unesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn line(e: &Entry) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        e.time,
        esc(&e.path),
        e.kb,
        esc(&e.source),
        esc(e.trash.as_deref().unwrap_or(""))
    )
}

pub fn parse(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 5 {
                return None;
            }
            Some(Entry {
                time: f[0].parse().ok()?,
                path: unesc(f[1]),
                kb: f[2].parse().unwrap_or(0),
                source: unesc(f[3]),
                trash: Some(unesc(f[4])).filter(|t| !t.is_empty()),
            })
        })
        .collect()
}

pub fn append(ctx: &Ctx, entries: &[Entry]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let f = file(ctx);
    if let Some(d) = Path::new(&f).parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&f)?;
    let mut buf = String::new();
    for e in entries {
        buf.push_str(&line(e));
    }
    out.write_all(buf.as_bytes())
}

/// Newest first.
pub fn load(ctx: &Ctx) -> Vec<Entry> {
    let mut v = parse(&std::fs::read_to_string(file(ctx)).unwrap_or_default());
    v.reverse();
    v
}

fn base(p: &str) -> String {
    Path::new(p.trim_end_matches('/'))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Move `paths` to the Trash like `safety::move_to_trash` and log what left: one entry per
/// path in `logged` (path -> (KB, source)); `summaries` are logged as is (contents of a
/// folder). Returns the trash errors.
pub fn trash(
    ctx: &Ctx,
    paths: &[String],
    mode: TrashMode,
    logged: &HashMap<String, (u64, String)>,
    summaries: Vec<Entry>,
) -> Vec<String> {
    // a name already in the Trash means ours will get another name
    let taken: HashSet<String> = paths
        .iter()
        .filter(|p| logged.contains_key(*p))
        .map(|p| base(p))
        .filter(|n| safety::lexists(&format!("{}/{}", ctx.trash, n)))
        .collect();
    let errors = safety::move_to_trash(ctx, paths, mode);
    let now = util::now_secs();
    let mut entries = summaries;
    for p in paths {
        let Some((kb, source)) = logged.get(p) else {
            continue;
        };
        if safety::lexists(p) {
            continue; // not moved
        }
        let n = base(p);
        let plain = format!("{}/{}", ctx.trash, n);
        let trash = (!taken.contains(&n) && safety::lexists(&plain)).then_some(n);
        entries.push(Entry {
            time: now,
            path: p.clone(),
            kb: *kb,
            source: source.clone(),
            trash,
        });
    }
    let _ = append(ctx, &entries);
    errors
}

/// `/usr/bin/trash` clash names for `name` trashed at local time `secs`: `name HH-MM-SS-` +
/// ms + extension. Matches `candidate` within 3 seconds of that time.
pub fn clash_match(name: &str, candidate: &str, secs: u64) -> bool {
    let Some(rest) = candidate.strip_prefix(&format!("{} ", name)) else {
        return false;
    };
    // HH-MM-SS-mmm
    let t: Vec<&str> = rest.get(..12).unwrap_or("").split('-').collect();
    if t.len() != 4 {
        return false;
    }
    let (Ok(h), Ok(m), Ok(s)) = (
        t[0].parse::<i64>(),
        t[1].parse::<i64>(),
        t[2].parse::<i64>(),
    ) else {
        return false;
    };
    let local = secs as i64 + util::local_offset_secs();
    let day = local.rem_euclid(86400);
    let got = h * 3600 + m * 60 + s;
    let d = (got - day).rem_euclid(86400);
    d <= 3 || d >= 86400 - 3
}

/// Names in the Trash that start with `name`, through Finder (no Full Disk Access needed).
fn finder_names(name: &str) -> Vec<String> {
    let (ok, out) = util::output_all(&[
        "/usr/bin/osascript".into(),
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "set AppleScript's text item delimiters to linefeed".into(),
        "-e".into(),
        "tell application \"Finder\" to set ns to name of every item of trash whose name starts with (item 1 of argv)".into(),
        "-e".into(),
        "return ns as text".into(),
        "-e".into(),
        "end run".into(),
        name.into(),
    ]);
    if !ok {
        return vec![];
    }
    out.lines()
        .map(|l| l.to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Where this entry is in the Trash now, if it can be found.
pub fn locate(ctx: &Ctx, e: &Entry, use_finder: bool) -> Option<String> {
    if e.path.ends_with("/*") {
        return None;
    }
    if let Some(t) = &e.trash {
        let p = format!("{}/{}", ctx.trash, t);
        return safety::lexists(&p).then_some(p);
    }
    if !use_finder {
        return None;
    }
    let n = base(&e.path);
    finder_names(&n)
        .into_iter()
        .find(|c| clash_match(&n, c, e.time))
        .map(|c| format!("{}/{}", ctx.trash, c))
        .filter(|p| safety::lexists(p))
}

pub fn status(ctx: &Ctx, e: &Entry) -> Status {
    if e.path.ends_with("/*") {
        Status::Summary
    } else if locate(ctx, e, false).is_some() {
        Status::InTrash
    } else if safety::lexists(&e.path) {
        Status::Back
    } else {
        Status::Unknown
    }
}

/// Move it from the Trash back to where it was. Never replaces an existing item; recreates
/// missing parent folders.
pub fn restore(ctx: &Ctx, e: &Entry, use_finder: bool) -> Result<String, String> {
    if e.path.ends_with("/*") {
        return Err("a folder's contents: put items back from the Trash in Finder".into());
    }
    if safety::lexists(&e.path) {
        return Err(format!(
            "{} already exists - nothing moved",
            ctx.tilde(&e.path)
        ));
    }
    let Some(src) = locate(ctx, e, use_finder) else {
        return Err("not found in the Trash (emptied, or open the Trash and use Put Back)".into());
    };
    if let Some(d) = Path::new(&e.path).parent() {
        std::fs::create_dir_all(d).map_err(|err| format!("{}: {}", d.display(), err))?;
    }
    std::fs::rename(&src, &e.path).map_err(|err| err.to_string())?;
    Ok(format!("Put back {}", ctx.tilde(&e.path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn home() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join("h");
        fs::create_dir_all(h.join(".Trash")).unwrap();
        fs::create_dir_all(h.join("Library/Caches/app")).unwrap();
        let ctx = Ctx::new(h.to_str().unwrap());
        (d, ctx)
    }

    #[test]
    fn lines_round_trip() {
        let e = Entry {
            time: 1_800_000_000,
            path: "/h/odd\tname\\x\n.txt".into(),
            kb: 42,
            source: "npm cache".into(),
            trash: None,
        };
        assert_eq!(parse(&line(&e)), vec![e.clone()]);
        let e2 = Entry {
            trash: Some("odd name.txt".into()),
            ..e
        };
        assert_eq!(parse(&format!("garbage\n{}", line(&e2))), vec![e2]);
    }

    #[test]
    fn trash_log_and_put_back() {
        let (_d, ctx) = home();
        let a = format!("{}/Library/Caches/app/a.bin", ctx.home);
        let b = format!("{}/Library/Caches/app/b.bin", ctx.home);
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        // something called a.bin is in the Trash already: ours gets another name
        fs::write(format!("{}/a.bin", ctx.trash), "old").unwrap();
        let logged: HashMap<String, (u64, String)> = [
            (a.clone(), (4, "app cache".to_string())),
            (b.clone(), (4, "app cache".to_string())),
        ]
        .into();
        let errs = trash(
            &ctx,
            &[a.clone(), b.clone()],
            TrashMode::RenameOnly,
            &logged,
            vec![],
        );
        assert!(errs.is_empty(), "{:?}", errs);
        let h = load(&ctx);
        assert_eq!(h.len(), 2);
        let eb = h.iter().find(|e| e.path == b).unwrap();
        assert_eq!(eb.trash.as_deref(), Some("b.bin"));
        assert_eq!(status(&ctx, eb), Status::InTrash);
        let ea = h.iter().find(|e| e.path == a).unwrap();
        assert_eq!(ea.trash, None); // clash: name unknown, not guessed
        // put back b; a second time refuses (already there)
        fs::remove_dir_all(format!("{}/Library/Caches/app", ctx.home)).unwrap();
        assert!(restore(&ctx, eb, false).is_ok());
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        assert_eq!(status(&ctx, eb), Status::Back);
        assert!(
            restore(&ctx, eb, false)
                .unwrap_err()
                .contains("already exists")
        );
        // the old a.bin in the Trash is never taken for ours
        assert!(restore(&ctx, ea, false).is_err());
        assert!(safety::lexists(&format!("{}/a.bin", ctx.trash)));
    }

    #[test]
    fn clash_names() {
        let off = util::local_offset_secs();
        // a time whose local clock reads 02:53:11
        let secs = (86400 * 20000 + 2 * 3600 + 53 * 60 + 11 - off) as u64;
        assert!(clash_match("x.txt", "x.txt 02-53-11-027.txt", secs));
        assert!(clash_match("x.txt", "x.txt 02-53-13-500.txt", secs));
        assert!(!clash_match("x.txt", "x.txt 02-53-20-000.txt", secs));
        assert!(!clash_match("x.txt", "y.txt 02-53-11-027.txt", secs));
        assert!(!clash_match("x.txt", "x.txt", secs));
        assert!(clash_match("Folder", "Folder 02-53-11-001", secs));
    }
}
