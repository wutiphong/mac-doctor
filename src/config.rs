//! Remembered settings: `~/Library/Application Support/mac-doctor/config`, plain `key = value`
//! lines (editable by hand; unknown keys are kept as they are). Command-line flags win over
//! these; these win over the built-in defaults.

use std::collections::BTreeSet;
use std::path::Path;

use crate::safety::Ctx;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub min_mb: Option<u64>,
    pub days: Option<u64>,
    pub large_mb: Option<u64>,
    pub interval: Option<f64>,
    pub clean_filter: Option<usize>,
    pub clean_sort: Option<usize>,
    /// "cpu", "mem", "pid", "name"
    pub proc_sort: Option<String>,
    /// paths hidden from the Cleaner lists (`H`)
    pub hidden: BTreeSet<String>,
    /// lines this version doesn't know, written back unchanged
    pub other: Vec<String>,
}

pub fn file(ctx: &Ctx) -> String {
    ctx.lib("Application Support/mac-doctor/config")
}

pub fn parse(text: &str) -> Config {
    let mut c = Config::default();
    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            c.other.push(raw.to_string());
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        let ok = match k {
            "min_mb" => v.parse().map(|x| c.min_mb = Some(x)).is_ok(),
            "days" => v.parse().map(|x| c.days = Some(x)).is_ok(),
            "large_mb" => v.parse().map(|x| c.large_mb = Some(x)).is_ok(),
            "interval" => v
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite() && (0.5..=10.0).contains(x))
                .map(|x| c.interval = Some(x))
                .is_some(),
            "clean_filter" => v.parse().map(|x| c.clean_filter = Some(x)).is_ok(),
            "clean_sort" => v.parse().map(|x| c.clean_sort = Some(x)).is_ok(),
            "proc_sort" => {
                c.proc_sort = Some(v.to_string());
                true
            }
            "hide" => {
                if !v.is_empty() {
                    c.hidden.insert(v.to_string());
                }
                true
            }
            _ => false,
        };
        if !ok {
            c.other.push(raw.to_string());
        }
    }
    c
}

pub fn render(c: &Config) -> String {
    let mut s = String::from("# mac-doctor settings (command-line flags override these)\n");
    let mut kv = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            s.push_str(&format!("{} = {}\n", k, v));
        }
    };
    kv("min_mb", c.min_mb.map(|v| v.to_string()));
    kv("days", c.days.map(|v| v.to_string()));
    kv("large_mb", c.large_mb.map(|v| v.to_string()));
    kv("interval", c.interval.map(|v| v.to_string()));
    kv("clean_filter", c.clean_filter.map(|v| v.to_string()));
    kv("clean_sort", c.clean_sort.map(|v| v.to_string()));
    kv("proc_sort", c.proc_sort.clone());
    for h in &c.hidden {
        // one path per line; a newline in a path can't be stored (and isn't hidden)
        if !h.contains('\n') {
            s.push_str(&format!("hide = {}\n", h));
        }
    }
    for o in &c.other {
        s.push_str(o);
        s.push('\n');
    }
    s
}

pub fn load(ctx: &Ctx) -> Config {
    parse(&std::fs::read_to_string(file(ctx)).unwrap_or_default())
}

pub fn save(ctx: &Ctx, c: &Config) -> std::io::Result<()> {
    let f = file(ctx);
    if let Some(d) = Path::new(&f).parent() {
        std::fs::create_dir_all(d)?;
    }
    // write then rename: a crash never leaves half a file
    let tmp = format!("{}.tmp", f);
    std::fs::write(&tmp, render(c))?;
    std::fs::rename(tmp, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_unknown_lines() {
        let text = "# comment\nmin_mb = 50\ndays=30\ninterval = 99\nhide = /h/Documents/Game\nhide = /h/a b\nfuture_key = 1\nnonsense\n";
        let c = parse(text);
        assert_eq!(c.min_mb, Some(50));
        assert_eq!(c.days, Some(30));
        assert_eq!(c.interval, None); // out of range: ignored (kept as other)
        assert_eq!(c.hidden.len(), 2);
        assert!(c.other.iter().any(|l| l.contains("future_key")));
        let again = parse(&render(&c));
        assert_eq!(again, c);
    }

    #[test]
    fn save_and_load() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        assert_eq!(load(&ctx), Config::default());
        let mut c = Config {
            large_mb: Some(2048),
            proc_sort: Some("mem".into()),
            ..Default::default()
        };
        c.hidden.insert("/x/y".into());
        save(&ctx, &c).unwrap();
        assert_eq!(load(&ctx), c);
    }
}
