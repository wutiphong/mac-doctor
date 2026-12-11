//! Cleaner > Duplicates: identical files in the user's document folders.
//!
//! Only on request (`r`): it reads every candidate file. Same size -> same first and last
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
                it.set_level(Level::Safe);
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
pub fn list_files(home: &Path, roots: &[PathBuf], min: u64) -> Vec<(PathBuf, fs::Metadata)> {
    let mut out = Vec::new();
    let mut inodes = HashSet::new();
    let mut stack: Vec<PathBuf> = roots.to_vec();
    while let Some(d) = stack.pop() {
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

/// Group identical files. The kept copy (first path) is the oldest, then the shortest path.
pub fn find_groups(
    files: Vec<(PathBuf, fs::Metadata)>,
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
                    v.sort_by_cached_key(|(p, md)| (md.mtime(), p.as_os_str().len(), p.clone()));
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

/// Items for the Cleaner list: the kept copy CAREFUL, the other copies SAFE.
pub fn items(ctx: &Ctx, groups: &[Group]) -> (Vec<Arc<Item>>, Vec<usize>) {
    let mut items = Vec::new();
    let mut gof = Vec::new();
    for (g, grp) in groups.iter().enumerate() {
        for (i, p) in grp.paths.iter().enumerate() {
            let (level, extra, note) = if i == 0 {
                (
                    Level::Careful,
                    format!("#{} keep", g + 1),
                    "Kept copy. K on another copy keeps that one instead.".to_string(),
                )
            } else {
                (
                    Level::Safe,
                    format!("#{} copy", g + 1),
                    format!("Same content as {}", ctx.tilde(&grp.paths[0])),
                )
            };
            let it = Item::with_isdir(ctx.tilde(p), p.clone(), level, Mode::File, false)
                .note(&note)
                .extra(extra)
                .kb_init(grp.size / 1024);
            items.push(Arc::new(it));
            gof.push(g);
        }
    }
    (items, gof)
}

/// Scan in the background; no-op while one is running.
pub fn scan(ctx: &'static Ctx, state: Arc<Mutex<State>>, busy: Arc<AtomicBool>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    {
        let mut s = state.lock().unwrap();
        s.started = true;
        s.done = false;
        s.status = "Listing files...".into();
    }
    std::thread::spawn(move || {
        let _done = util::ClearOnDrop(busy);
        let home = PathBuf::from(&ctx.home);
        let roots: Vec<PathBuf> = ROOTS.iter().map(|r| home.join(r)).collect();
        let files = list_files(&home, &roots, MIN_BYTES);
        let n = files.len();
        state.lock().unwrap().status = format!("{} files of 1 MB+, comparing...", n);
        let cancel = AtomicBool::new(false);
        let st = state.clone();
        let groups = find_groups(files, &cancel, &move |msg| {
            if let Ok(mut s) = st.try_lock() {
                s.status = msg;
            }
        });
        let (items, gof) = items(ctx, &groups);
        let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
        let mut s = state.lock().unwrap();
        s.status = format!(
            "{} group(s) of identical files, {} in extra copies ({} files checked)",
            groups.len(),
            util::hbytes(wasted),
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
        let files = list_files(home, &roots, 100_000);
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

        let g = find_groups(files, &AtomicBool::new(false), &|_| {});
        assert_eq!(g.len(), 1, "{:?}", g);
        assert_eq!(g[0].paths.len(), 2);
        assert!(g[0].paths.iter().any(|p| p.ends_with("a copy.bin")));
        assert!(!g[0].paths.iter().any(|p| p.ends_with("b.bin")));
        assert_eq!(g[0].wasted(), big.len() as u64);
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
        assert_eq!(st.items[0].level(), Level::Safe);
        assert_eq!(
            st.items
                .iter()
                .filter(|i| i.level() == Level::Careful)
                .count(),
            1
        );
    }
}
