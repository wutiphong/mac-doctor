//! Cleaner > Duplicates: identical files in the user's document folders.
//!
//! Starts after the view has been open for a second (not while paging past it), stops when
//! the view is left or on Esc: it reads every candidate file. Same size -> same first and last
//! 64 KB -> same 128-bit hash of the whole content. Hard links (one inode) are not
//! duplicates; iCloud files that are not downloaded (dataless) are skipped, as reading them
//! would download them. Each group keeps one copy (the oldest) as CAREFUL, which `Plan`
//! refuses to trash, so a group can never lose its last copy; `K` keeps another one instead.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hasher;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::cleaner::{Item, Level, Mode};
use crate::safety::Ctx;
use crate::util;

/// Folders searched, under HOME.
pub const ROOTS: &[&str] = &[
    "Downloads",
    "Documents",
    "Desktop",
    "Movies",
    "Music",
    "Pictures",
];
/// Smaller files are not worth it.
pub const MIN_BYTES: u64 = 1024 * 1024;
/// iCloud file whose content is not on this Mac (`SF_DATALESS`).
const SF_DATALESS: u32 = 0x4000_0000;
const EDGE: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub size: u64,
    /// paths, the kept copy first
    pub paths: Vec<String>,
}

impl Group {
    pub fn wasted(&self) -> u64 {
        self.size * (self.paths.len() as u64 - 1)
    }
}

#[derive(Default)]
pub struct State {
    pub groups: Vec<Group>,
    /// one Item per file, group order; `items[i]` belongs to `group_of[i]`
    pub items: Vec<Arc<Item>>,
    pub group_of: Vec<usize>,
    pub status: String,
    pub started: bool,
    pub done: bool,
}

impl State {
    /// The kept (CAREFUL) item of group `g`.
    pub fn kept(&self, g: usize) -> Option<&Arc<Item>> {
        self.items
            .iter()
            .zip(&self.group_of)
            .find(|(it, gi)| **gi == g && it.level() == Level::Careful)
            .map(|(it, _)| it)
    }

    pub fn group_of_path(&self, path: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|it| it.path == path)
            .map(|i| self.group_of[i])
    }

    /// Keep `path` instead of the group's current kept copy.
    pub fn keep(&self, path: &str) -> bool {
        let Some(g) = self.group_of_path(path) else {
            return false;
        };
        for (it, gi) in self.items.iter().zip(&self.group_of) {
            if *gi != g {
                continue;
            }
            if it.path == path {
                it.set_level(Level::Careful);
                it.set_selected(false);
                it.set_extra(format!("#{} keep", g + 1));
            } else if it.level() == Level::Careful {
                // the previous kept copy: not auto-selected by `a`
                it.set_level(Level::Review);
                it.set_extra(format!("#{} copy", g + 1));
            }
        }
        true
    }
}

fn skip_dir(home: &Path, p: &Path) -> bool {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    name.starts_with('.')
        || name.ends_with(".app")
        || name.ends_with(".photoslibrary")
        || name.ends_with(".musiclibrary")
        || name.ends_with(".tvlibrary")
        // the Music app's media folder: duplicates there are the library's business
        || p == home.join("Music/Music")
}

/// Regular, local, big-enough files under `roots` (no symlinks, one path per inode).
pub fn list_files(
    home: &Path,
    roots: &[PathBuf],
    min: u64,
    cancel: &AtomicBool,
) -> Vec<(PathBuf, fs::Metadata)> {
    let mut out = Vec::new();
    let mut inodes = HashSet::new();
    let mut stack: Vec<PathBuf> = roots.to_vec();
    while let Some(d) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return out;
        }
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                if !skip_dir(home, &p) {
                    stack.push(p);
                }
            } else if md.is_file()
                && md.len() >= min
                && std::os::macos::fs::MetadataExt::st_flags(&md) & SF_DATALESS == 0
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                && inodes.insert((md.dev(), md.ino()))
            {
                out.push((p, md));
            }
        }
    }
    out
}

/// First and last 64 KB.
fn edges(p: &Path, size: u64) -> Option<u64> {
    let mut f = fs::File::open(p).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut buf = vec![0u8; EDGE as usize];
    let n = f.read(&mut buf).ok()?;
    h.write(&buf[..n]);
    if size > 2 * EDGE {
        f.seek(SeekFrom::Start(size - EDGE)).ok()?;
        let n = f.read(&mut buf).ok()?;
        h.write(&buf[..n]);
    }
    Some(h.finish())
}

/// 128 bits over the whole content (two differently-seeded SipHashes).
fn full(p: &Path, cancel: &AtomicBool) -> Option<(u64, u64)> {
    let mut f = fs::File::open(p).ok()?;
    let mut a = std::collections::hash_map::DefaultHasher::new();
    let mut b = std::collections::hash_map::DefaultHasher::new();
    b.write_u64(0x9E37_79B9_7F4A_7C15);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        a.write(&buf[..n]);
        b.write(&buf[..n]);
    }
    Some((a.finish(), b.finish()))
}

/// A copy that was most likely made by accident: anywhere in Downloads or Desktop, or named
/// like Finder / browser copies (`x copy.jpg`, `x copy 2.jpg`, `x (1).jpg`, `x 2.jpg`).
/// Other identical files are often kept on purpose (game and app data, libraries, projects).
pub fn accidental(path: &Path, home: &Path) -> bool {
    if path.starts_with(home.join("Downloads")) || path.starts_with(home.join("Desktop")) {
        return true;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let digits = |s: &str| !s.is_empty() && s.len() <= 3 && s.chars().all(|c| c.is_ascii_digit());
    if stem.ends_with(" copy") {
        return true;
    }
    if let Some((head, n)) = stem.rsplit_once(' ')
        && digits(n)
        && !head.is_empty()
    {
        // `x 2` or `x copy 2`
        return true;
    }
    if let Some(inner) = stem.strip_suffix(')')
        && let Some((head, n)) = inner.rsplit_once(" (")
    {
        return digits(n) && !head.is_empty();
    }
    false
}

/// Deepest folder that holds every path of a group.
pub fn common_dir(paths: &[String]) -> String {
    let mut parts: Vec<&str> = match paths.first() {
        Some(p) => p
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("")
            .split('/')
            .collect(),
        None => return String::new(),
    };
    for p in &paths[1..] {
        let d: Vec<&str> = p
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("")
            .split('/')
            .collect();
        let n = parts.iter().zip(&d).take_while(|(a, b)| a == b).count();
        parts.truncate(n);
    }
    parts.join("/")
}

/// Group identical files. The kept copy (first path) is one that doesn't look accidental,
/// then the oldest, then the shortest path.
pub fn find_groups(
    files: Vec<(PathBuf, fs::Metadata)>,
    home: &Path,
    cancel: &AtomicBool,
    progress: &(dyn Fn(String) + Sync),
) -> Vec<Group> {
    let mut by_size: HashMap<u64, Vec<(PathBuf, fs::Metadata)>> = HashMap::new();
    for f in files {
        by_size.entry(f.1.len()).or_default().push(f);
    }
    let cands: Vec<(u64, Vec<(PathBuf, fs::Metadata)>)> =
        by_size.into_iter().filter(|(_, v)| v.len() > 1).collect();
    let total: u64 = cands.iter().map(|(s, v)| s * v.len() as u64).sum();
    let done = std::sync::atomic::AtomicU64::new(0);
    let mut groups: Vec<Group> = cands
        .into_par_iter()
        .flat_map_iter(|(size, v)| {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let mut by_edge: HashMap<u64, Vec<(PathBuf, fs::Metadata)>> = HashMap::new();
            for f in v {
                if let Some(h) = edges(&f.0, size) {
                    by_edge.entry(h).or_default().push(f);
                }
            }
            let mut out = Vec::new();
            for (_, v) in by_edge.into_iter().filter(|(_, v)| v.len() > 1) {
                let mut by_full: HashMap<(u64, u64), Vec<(PathBuf, fs::Metadata)>> = HashMap::new();
                for f in v {
                    if let Some(h) = full(&f.0, cancel) {
                        by_full.entry(h).or_default().push(f);
                    }
                    let d = done.fetch_add(size, Ordering::Relaxed) + size;
                    progress(format!(
                        "Comparing {} of {}",
                        util::hbytes(d),
                        util::hbytes(total)
                    ));
                }
                for (_, mut v) in by_full.into_iter().filter(|(_, v)| v.len() > 1) {
                    v.sort_by_cached_key(|(p, md)| {
                        (
                            accidental(p, home),
                            md.mtime(),
                            p.as_os_str().len(),
                            p.clone(),
                        )
                    });
                    out.push(Group {
                        size,
                        paths: v
                            .into_iter()
                            .map(|(p, _)| p.to_string_lossy().into_owned())
                            .collect(),
                    });
                }
            }
            out
        })
        .collect();
    groups.sort_by_cached_key(|g| (std::cmp::Reverse(g.wasted()), g.paths[0].clone()));
    groups
}

/// Items for the Cleaner list: the kept copy CAREFUL; other copies SAFE when they look
/// accidental (`a` selects them), else REVIEW. Labels drop the group's common folder (named
/// in the note) when it is deeper than one of the searched folders.
pub fn items(ctx: &Ctx, groups: &[Group]) -> (Vec<Arc<Item>>, Vec<usize>) {
    let home = Path::new(&ctx.home);
    let mut items = Vec::new();
    let mut gof = Vec::new();
    for (g, grp) in groups.iter().enumerate() {
        let common = common_dir(&grp.paths);
        let deep = Path::new(&common)
            .strip_prefix(home)
            .is_ok_and(|r| r.components().count() >= 2);
        let place = if deep {
            format!("In {}: ", ctx.tilde(&common))
        } else {
            String::new()
        };
        for (i, p) in grp.paths.iter().enumerate() {
            let (level, extra, note) = if i == 0 {
                (
                    Level::Careful,
                    format!("#{} keep", g + 1),
                    format!(
                        "{}kept copy. K on another copy keeps that one instead.",
                        place
                    ),
                )
            } else if accidental(Path::new(p), home) {
                (
                    Level::Safe,
                    format!("#{} copy", g + 1),
                    format!("{}same content as the kept copy.", place),
                )
            } else {
                (
                    Level::Review,
                    format!("#{} copy", g + 1),
                    format!(
                        "{}same content - but outside Downloads/Desktop an app may use it (game or project data): check first.",
                        place
                    ),
                )
            };
            let label = match p.strip_prefix(&format!("{}/", common)) {
                Some(rel) if deep => rel.to_string(),
                _ => ctx.tilde(p),
            };
            let it = Item::with_isdir(label, p.clone(), level, Mode::File, false)
                .note(&note)
                .extra(extra)
                .kb_init(grp.size / 1024);
            items.push(Arc::new(it));
            gof.push(g);
        }
    }
    (items, gof)
}

/// Scan in the background; no-op while one is running. Setting `cancel` stops it and
/// keeps the previous results (if any).
pub fn scan(
    ctx: &'static Ctx,
    state: Arc<Mutex<State>>,
    busy: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    cancel.store(false, Ordering::SeqCst);
    let before = {
        let mut s = state.lock().unwrap();
        s.started = true;
        std::mem::replace(&mut s.status, "Listing files...".into())
    };
    std::thread::spawn(move || {
        let _done = util::ClearOnDrop(busy);
        let stopped = |state: &Mutex<State>| {
            let mut s = state.lock().unwrap();
            s.status = if s.done {
                format!("{} (re-scan stopped)", before)
            } else {
                "stopped".into()
            };
        };
        let home = PathBuf::from(&ctx.home);
        let roots: Vec<PathBuf> = ROOTS.iter().map(|r| home.join(r)).collect();
        let files = list_files(&home, &roots, MIN_BYTES, &cancel);
        if cancel.load(Ordering::SeqCst) {
            return stopped(&state);
        }
        let n = files.len();
        state.lock().unwrap().status = format!("{} files of 1 MB+, comparing...", n);
        let st = state.clone();
        let groups = find_groups(files, &home, &cancel, &move |msg| {
            if let Ok(mut s) = st.try_lock() {
                s.status = msg;
            }
        });
        if cancel.load(Ordering::SeqCst) {
            return stopped(&state);
        }
        let (items, gof) = items(ctx, &groups);
        let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
        let mut s = state.lock().unwrap();
        let easy = items.iter().filter(|i| i.level() == Level::Safe).count();
        s.status = format!(
            "{} group(s), {} in extra copies, {} look accidental (a selects them); {} files checked",
            groups.len(),
            util::hbytes(wasted),
            easy,
            n
        );
        s.groups = groups;
        s.items = items;
        s.group_of = gof;
        s.done = true;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, data: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    #[test]
    fn finds_identical_not_lookalikes() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut other = big.clone();
        other[150_000] ^= 1; // same size, same edges, different middle
        write(&home.join("Downloads/a.bin"), &big);
        write(&home.join("Documents/sub/a copy.bin"), &big);
        write(&home.join("Desktop/b.bin"), &other);
        write(&home.join("Downloads/small.txt"), b"tiny");
        write(&home.join("Downloads/.hidden.bin"), &big);
        write(&home.join("Pictures/x.photoslibrary/img.bin"), &big);
        write(&home.join("Downloads/App.app/blob.bin"), &big);
        fs::create_dir_all(home.join("Movies")).unwrap();
        fs::create_dir_all(home.join("Music")).unwrap();
        // hard link: same inode, no space wasted
        fs::hard_link(home.join("Downloads/a.bin"), home.join("Movies/link.bin")).unwrap();
        // symlink to a duplicate: never followed
        std::os::unix::fs::symlink(home.join("Downloads/a.bin"), home.join("Music/ln.bin"))
            .unwrap();

        let roots: Vec<PathBuf> = ROOTS.iter().map(|r| home.join(r)).collect();
        let files = list_files(home, &roots, 100_000, &AtomicBool::new(false));
        let names: Vec<String> = files
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names
                .iter()
                .any(|n| n == ".hidden.bin" || n == "img.bin" || n == "blob.bin" || n == "ln.bin"),
            "{:?}",
            names
        );
        assert_eq!(
            names
                .iter()
                .filter(|n| *n == "a.bin" || *n == "link.bin")
                .count(),
            1
        );

        let g = find_groups(files, home, &AtomicBool::new(false), &|_| {});
        assert_eq!(g.len(), 1, "{:?}", g);
        assert_eq!(g[0].paths.len(), 2);
        assert!(g[0].paths.iter().any(|p| p.ends_with("a copy.bin")));
        assert!(!g[0].paths.iter().any(|p| p.ends_with("b.bin")));
        assert_eq!(g[0].wasted(), big.len() as u64);
        // cancelled: nothing listed, nothing grouped
        let stop = AtomicBool::new(true);
        assert!(list_files(home, &roots, 100_000, &stop).is_empty());
        let files = list_files(home, &roots, 100_000, &AtomicBool::new(false));
        assert!(find_groups(files, home, &stop, &|_| {}).is_empty());
    }

    #[test]
    fn accidental_copies_and_labels() {
        let home = Path::new("/h");
        for p in [
            "/h/Downloads/x/a.jpg",
            "/h/Desktop/a.jpg",
            "/h/Documents/a copy.jpg",
            "/h/Documents/a copy 2.jpg",
            "/h/Documents/a (1).jpg",
            "/h/Pictures/a 2.jpg",
        ] {
            assert!(accidental(Path::new(p), home), "{}", p);
        }
        for p in [
            "/h/Documents/Game/Previews/a.jpg",
            "/h/Documents/(1).jpg",
            "/h/Documents/a (x).jpg",
            "/h/Documents/a 2024.jpg",
        ] {
            assert!(!accidental(Path::new(p), home), "{}", p);
        }
        assert_eq!(
            common_dir(&["/h/D/G/c1/x.jpg".into(), "/h/D/G/c2/P/x.jpg".into()]),
            "/h/D/G"
        );
        // game data: kept + REVIEW copies with short labels; a Downloads copy is SAFE
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        let h = &ctx.home;
        let groups = vec![
            Group {
                size: 1 << 20,
                paths: vec![
                    format!("{}/Documents/Game/c1/x.jpg", h),
                    format!("{}/Documents/Game/c1/Previews/x.jpg", h),
                ],
            },
            Group {
                size: 1 << 20,
                paths: vec![
                    format!("{}/Pictures/y.jpg", h),
                    format!("{}/Downloads/y.jpg", h),
                ],
            },
        ];
        let (items, _) = items(&ctx, &groups);
        assert_eq!(items[0].label, "x.jpg");
        assert_eq!(items[1].label, "Previews/x.jpg");
        assert_eq!(items[1].level(), Level::Review);
        assert!(items[1].note.contains("~/Documents/Game/c1"));
        assert_eq!(items[3].label, "~/Downloads/y.jpg");
        assert_eq!(items[3].level(), Level::Safe);
    }

    #[test]
    fn keeps_one_per_group_and_can_swap() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        let groups = vec![Group {
            size: 2 << 20,
            paths: vec!["/h/old".into(), "/h/new1".into(), "/h/new2".into()],
        }];
        let (items, gof) = items(&ctx, &groups);
        let st = State {
            groups,
            items,
            group_of: gof,
            ..Default::default()
        };
        assert_eq!(st.kept(0).unwrap().path, "/h/old");
        assert_eq!(
            st.items
                .iter()
                .filter(|i| i.level() == Level::Careful)
                .count(),
            1
        );
        st.items[1].set_selected(true);
        assert!(st.keep("/h/new1"));
        assert_eq!(st.kept(0).unwrap().path, "/h/new1");
        assert!(!st.items[1].selected()); // the kept copy can't stay selected
        assert_eq!(st.items[0].level(), Level::Review);
        assert_eq!(
            st.items
                .iter()
                .filter(|i| i.level() == Level::Careful)
                .count(),
            1
        );
    }
}
