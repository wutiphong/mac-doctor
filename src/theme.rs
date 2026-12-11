//! Colour themes and shared widget styles. Every colour the UI uses comes from the active
//! `Palette`; the theme can be switched while running (`t`) and is remembered between runs.

use std::sync::atomic::{AtomicU8, Ordering};

use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, BorderType};

use crate::safety::Ctx;

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Theme {
    /// 24-bit dark theme (default)
    Dark,
    /// 24-bit light theme
    Light,
    /// The terminal's own 16 ANSI colours (for terminals without truecolor)
    Terminal,
    /// Like Claude Code's dark theme: terminal background, orange accent
    Claude,
}

pub const ALL: [Theme; 4] = [Theme::Dark, Theme::Light, Theme::Terminal, Theme::Claude];

impl Theme {
    pub fn name(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::Terminal => "terminal",
            Theme::Claude => "claude",
        }
    }
    fn parse(s: &str) -> Option<Theme> {
        ALL.into_iter().find(|t| t.name() == s.trim())
    }
    pub fn desc(self) -> &'static str {
        match self {
            Theme::Dark => "24-bit, deep blue background",
            Theme::Light => "24-bit, light background",
            Theme::Terminal => "your terminal's own 16 colours",
            Theme::Claude => "like Claude Code dark, terminal background",
        }
    }
    pub fn next(self) -> Theme {
        ALL[(self as usize + 1) % ALL.len()]
    }
}

pub struct Palette {
    /// App background, painted over the whole screen.
    pub bg: Color,
    /// Raised surfaces: footer bar, dialogs, unfilled gauge track.
    pub surface: Color,
    /// Selected row in lists (background; `Reset` = none).
    pub sel: Color,
    /// Selected row text (`Reset` = keep the row's colours).
    pub sel_fg: Color,
    /// Panel titles and table headers.
    pub title: Color,
    /// Field names in key/value lists (Dashboard).
    pub label: Color,
    pub border: Color,
    pub text: Color,
    pub muted: Color,
    /// Text drawn on top of an accent/warn fill.
    pub on_fill: Color,
    pub accent: Color,
    pub accent2: Color,
    pub info: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
}

const DARK: Palette = Palette {
    bg: Color::Rgb(22, 24, 32),
    surface: Color::Rgb(36, 40, 54),
    sel: Color::Rgb(50, 57, 80),
    sel_fg: Color::Reset,
    title: Color::Rgb(122, 162, 247),
    label: Color::Rgb(122, 162, 247),
    border: Color::Rgb(64, 70, 94),
    text: Color::Rgb(214, 219, 235),
    muted: Color::Rgb(122, 130, 158),
    on_fill: Color::Rgb(22, 24, 32),
    accent: Color::Rgb(122, 162, 247),
    accent2: Color::Rgb(187, 154, 247),
    info: Color::Rgb(125, 207, 255),
    ok: Color::Rgb(158, 206, 106),
    warn: Color::Rgb(224, 175, 104),
    err: Color::Rgb(247, 118, 142),
};

const LIGHT: Palette = Palette {
    bg: Color::Rgb(246, 247, 251),
    surface: Color::Rgb(230, 233, 242),
    sel: Color::Rgb(207, 218, 243),
    sel_fg: Color::Reset,
    title: Color::Rgb(46, 94, 200),
    label: Color::Rgb(46, 94, 200),
    border: Color::Rgb(186, 192, 210),
    text: Color::Rgb(36, 40, 56),
    muted: Color::Rgb(106, 112, 136),
    on_fill: Color::Rgb(255, 255, 255),
    accent: Color::Rgb(46, 94, 200),
    accent2: Color::Rgb(128, 76, 196),
    info: Color::Rgb(0, 116, 166),
    ok: Color::Rgb(36, 132, 58),
    warn: Color::Rgb(176, 104, 0),
    err: Color::Rgb(198, 40, 72),
};

const TERMINAL: Palette = Palette {
    bg: Color::Reset,
    surface: Color::Reset,
    sel: Color::Reset,
    sel_fg: Color::Reset,
    title: Color::Cyan,
    label: Color::Cyan,
    border: Color::DarkGray,
    text: Color::Reset,
    muted: Color::DarkGray,
    on_fill: Color::Black,
    accent: Color::Cyan,
    accent2: Color::Magenta,
    info: Color::Blue,
    ok: Color::Green,
    warn: Color::Yellow,
    err: Color::Red,
};

/// Claude Code's "Dark mode", values taken from its own `/theme` screen (v2.1.345, truecolor):
/// text and bold headings in the terminal's default colour, secondary text rgb(153,153,153),
/// selected item rgb(177,185,249), success rgb(78,186,101), brand orange rgb(215,119,87),
/// prompt border rgb(136,136,136). No backgrounds anywhere: the terminal's own shows through.
const CLAUDE: Palette = Palette {
    bg: Color::Reset,
    surface: Color::Reset,
    sel: Color::Reset,
    sel_fg: Color::Rgb(177, 185, 249),
    title: Color::Reset,
    label: Color::Rgb(153, 153, 153),
    border: Color::Rgb(136, 136, 136),
    text: Color::Reset,
    muted: Color::Rgb(153, 153, 153),
    on_fill: Color::Rgb(20, 20, 20),
    accent: Color::Rgb(215, 119, 87),
    accent2: Color::Rgb(177, 185, 249),
    info: Color::Rgb(72, 150, 140),
    ok: Color::Rgb(78, 186, 101),
    warn: Color::Rgb(255, 193, 7),
    err: Color::Rgb(255, 107, 128),
};

static CURRENT: AtomicU8 = AtomicU8::new(Theme::Dark as u8);

pub fn current() -> Theme {
    ALL[CURRENT.load(Ordering::Relaxed) as usize % ALL.len()]
}

pub fn set(t: Theme) {
    CURRENT.store(t as u8, Ordering::Relaxed);
}

/// The active palette.
pub fn p() -> &'static Palette {
    palette(current())
}

pub fn palette(t: Theme) -> &'static Palette {
    match t {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
        Theme::Terminal => &TERMINAL,
        Theme::Claude => &CLAUDE,
    }
}

// ------------------------------------------------------------------ persistence

fn file(ctx: &Ctx) -> String {
    ctx.lib("Application Support/mac-doctor/theme")
}

/// Theme saved by an earlier run, if any.
pub fn load(ctx: &Ctx) -> Option<Theme> {
    std::fs::read_to_string(file(ctx))
        .ok()
        .and_then(|s| Theme::parse(&s))
}

pub fn save(ctx: &Ctx, t: Theme) -> std::io::Result<()> {
    let f = file(ctx);
    if let Some(dir) = std::path::Path::new(&f).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(f, format!("{}\n", t.name()))
}

// ------------------------------------------------------------------ styles

pub fn base() -> Style {
    Style::new().bg(p().bg).fg(p().text)
}

pub fn muted() -> Style {
    Style::new().fg(p().muted)
}

/// Table column headers.
pub fn header() -> Style {
    Style::new().fg(p().title).add_modifier(Modifier::BOLD)
}

/// Current row in a list.
pub fn highlight() -> Style {
    match current() {
        Theme::Terminal => Style::new().add_modifier(Modifier::REVERSED),
        _ => {
            let mut st = Style::new().bg(p().sel).add_modifier(Modifier::BOLD);
            if p().sel_fg != Color::Reset {
                st = st.fg(p().sel_fg);
            }
            st
        }
    }
}

/// Unfilled part of a gauge; never transparent, so the label stays readable.
pub fn track() -> Color {
    match p().surface {
        Color::Reset => Color::Rgb(55, 55, 55),
        c => c,
    }
}

/// Marker in front of the selected row (Claude Code style `❯`).
pub fn sel_symbol() -> &'static str {
    match current() {
        Theme::Claude => "❯ ",
        _ => "",
    }
}

/// Active tab / sub-view pill.
pub fn tab_active() -> Style {
    Style::new()
        .bg(p().accent)
        .fg(p().on_fill)
        .add_modifier(Modifier::BOLD)
}

pub fn tab_idle() -> Style {
    Style::new().fg(p().muted)
}

/// Key-hint bar at the bottom.
pub fn bar() -> Style {
    match current() {
        Theme::Terminal => Style::new().add_modifier(Modifier::REVERSED),
        _ => Style::new().bg(p().surface).fg(p().muted),
    }
}

/// Rounded panel with a dim border and an accent title.
pub fn panel() -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(p().border))
        .title_style(Style::new().fg(p().title).add_modifier(Modifier::BOLD))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_and_persist() {
        assert_eq!(Theme::Dark.next(), Theme::Light);
        assert_eq!(Theme::Terminal.next(), Theme::Claude);
        assert_eq!(Theme::Claude.next(), Theme::Dark);
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(d.path().to_str().unwrap());
        assert_eq!(load(&ctx), None);
        save(&ctx, Theme::Light).unwrap();
        assert_eq!(load(&ctx), Some(Theme::Light));
        std::fs::write(file(&ctx), "bogus").unwrap();
        assert_eq!(load(&ctx), None);
    }
}
