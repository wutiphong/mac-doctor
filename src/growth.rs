//! "What grew": a size snapshot of the Cleaner's candidates per day in
//! `~/Library/Application Support/mac-doctor/sizes.tsv` (`day \t KB \t path`, 35 days kept),
//! compared with the snapshot closest to a week before. Snapshots come from the app (after a
//! scan) and from `--check` (the daily LaunchAgent), so history builds up without opening it.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;

use crate::cleaner;
use crate::safety::Ctx;
use crate::util;

pub const KEEP_DAYS: i64 = 35;
/// Look back this far for the baseline (the oldest snapshot within the window).
pub const WINDOW_DAYS: i64 = 7;
/// Smaller changes are not shown.
pub const MIN_SHOWN_KB: i64 = 100 * 1024;

pub type Snapshots = BTreeMap<i64, HashMap<String, u64>>;

pub fn file(ctx: &Ctx) -> String {
    ctx.lib("Application Support/mac-doctor/sizes.tsv")
}

pub fn today() -> i64 {
    (util::now_secs() as i64 + util::local_offset_secs()).div_euclid(86400)
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn unesc(s: &str) -> String {
    let mut out = String::new();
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

pub fn parse(text: &str) -> Snapshots {
    let mut s = Snapshots::new();
    for l in text.lines() {
        let mut f = l.splitn(3, '\t');
        let (Some(d), Some(kb), Some(p)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let (Ok(d), Ok(kb)) = (d.parse::<i64>(), kb.parse::<u64>()) else {
            continue;
        };
        s.entry(d).or_default().insert(unesc(p), kb);
    }
    s
}

pub fn render(s: &Snapshots) -> String {
    let mut out = String::new();
    for (d, m) in s {
        let mut v: Vec<_> = m.iter().collect();
        v.sort();
        for (p, kb) in v {
            out.push_str(&format!("{}\t{}\t{}\n", d, kb, esc(p)));
        }
    }
    out
}

pub fn load(ctx: &Ctx) -> Snapshots {
    parse(&std::fs::read_to_string(file(ctx)).unwrap_or_default())
}

/// Store today's sizes (replacing an earlier snapshot of the same day) and drop old days.
pub fn record(ctx: &Ctx, day: i64, sizes: HashMap<String, u64>) -> std::io::Result<()> {
    if sizes.is_empty() {
        return Ok(());
    }
    let mut s = load(ctx);
    s.insert(day, sizes);
    s.retain(|d, _| *d > day - KEEP_DAYS);
    let f = file(ctx);
    if let Some(dir) = Path::new(&f).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = format!("{}.tmp", f);
    std::fs::write(&tmp, render(&s))?;
    std::fs::rename(tmp, f)
}

/// The snapshot to compare `day` with: the oldest one at least a day and at most a week older.
pub fn baseline(s: &Snapshots, day: i64) -> Option<(i64, &HashMap<String, u64>)> {
    s.range(day - WINDOW_DAYS..day).next().map(|(d, m)| (*d, m))
}

/// path -> (change in KB, over how many days), for paths in both snapshots.
pub fn diff(
    base: (i64, &HashMap<String, u64>),
    day: i64,
    now: &HashMap<String, u64>,
) -> HashMap<String, (i64, i64)> {
    now.iter()
        .filter_map(|(p, kb)| {
            let b = base.1.get(p)?;
            Some((p.clone(), (*kb as i64 - *b as i64, day - base.0)))
        })
        .collect()
}

/// Growth of the latest snapshot vs its baseline: biggest first, only growth >= MIN_SHOWN_KB.
/// None while there is no baseline yet (with the first snapshot's day, if any).
pub fn latest_growth(s: &Snapshots) -> Result<Vec<(String, i64, i64)>, Option<i64>> {
    let Some((&day, now)) = s.iter().next_back() else {
        return Err(None);
    };
    let Some(base) = baseline(s, day) else {
        return Err(s.keys().next().copied());
    };
    let mut v: Vec<(String, i64, i64)> = diff(base, day, now)
        .into_iter()
        .filter(|(_, (d, _))| *d >= MIN_SHOWN_KB)
        .map(|(p, (d, n))| (p, d, n))
        .collect();
    v.sort_by_key(|(p, d, _)| (std::cmp::Reverse(*d), p.clone()));
    Ok(v)
}

/// "+1.2 GB/7d"
pub fn label(delta_kb: i64, days: i64) -> String {
    let sign = if delta_kb < 0 { "-" } else { "+" };
    format!(
        "{}{}/{}d",
        sign,
        util::hsize_kb(Some(delta_kb.unsigned_abs())),
        days.max(1)
    )
}

/// Measure the known cleanup candidates now (no TUI): for `--check`.
pub fn measure_candidates(ctx: &Ctx) -> HashMap<String, u64> {
    let list: cleaner::Shared = Default::default();
    cleaner::scan_known(ctx, &list);
    let t = std::time::Instant::now();
    while cleaner::PENDING.load(Ordering::Relaxed) > 0 && t.elapsed().as_secs() < 600 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let v = list.lock().unwrap();
    v.iter()
        .filter_map(|it| Some((it.path.clone(), it.kb()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: &[(&str, u64)]) -> HashMap<String, u64> {
        v.iter().map(|(p, k)| (p.to_string(), *k)).collect()
    }

    #[test]
    fn round_trip_and_prune() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        record(&ctx, 100, m(&[("/a\tb", 1), ("/c", 2)])).unwrap();
        record(&ctx, 101, m(&[("/c", 3)])).unwrap();
        record(&ctx, 101, m(&[("/c", 4)])).unwrap(); // same day: replaced
        let s = load(&ctx);
        assert_eq!(s.len(), 2);
        assert_eq!(s[&100]["/a\tb"], 1);
        assert_eq!(s[&101]["/c"], 4);
        record(&ctx, 100 + KEEP_DAYS, m(&[("/c", 5)])).unwrap();
        assert!(!load(&ctx).contains_key(&100)); // older than KEEP_DAYS dropped
    }

    #[test]
    fn measures_known_candidates_headless() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("h");
        std::fs::create_dir_all(home.join(".npm/_cacache")).unwrap();
        std::fs::write(home.join(".npm/_cacache/blob"), vec![1u8; 300 * 1024]).unwrap();
        let ctx = Ctx::new(home.to_str().unwrap());
        let sizes = measure_candidates(&ctx);
        let npm = sizes[&format!("{}/.npm", ctx.home)];
        assert!(npm >= 300, "npm {} KB", npm);
    }

    #[test]
    fn growth_against_a_week_ago() {
        let mut s = Snapshots::new();
        s.insert(90, m(&[("/x", 1)])); // too old for day 100's window
        s.insert(
            94,
            m(&[("/dd", 1_000_000), ("/npm", 500_000), ("/gone", 9)]),
        );
        s.insert(97, m(&[("/dd", 2_000_000)]));
        s.insert(
            100,
            m(&[("/dd", 13_000_000), ("/npm", 450_000), ("/new", 7_000_000)]),
        );
        assert_eq!(baseline(&s, 100).map(|b| b.0), Some(94));
        let g = latest_growth(&s).unwrap();
        // only /dd grew enough; /npm shrank; /new has no baseline
        assert_eq!(g, vec![("/dd".to_string(), 12_000_000, 6)]);
        assert_eq!(label(12_000_000, 6), "+11.4 GB/6d");
        assert_eq!(label(-2048, 7), "-2 MB/7d");
        let mut one = Snapshots::new();
        one.insert(100, m(&[("/a", 1)]));
        assert_eq!(latest_growth(&one), Err(Some(100)));
        assert_eq!(latest_growth(&Snapshots::new()), Err(None));
    }
}
