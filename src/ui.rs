//! Rendering. Pure drawing from App state (only TableState / page size are written).

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, Paragraph, Row, Sparkline, Table, TableState, Tabs, Wrap,
};

use crate::app::*;
use crate::cleaner::{Level, PENDING};
use crate::maint::{Fix, St};
use crate::metrics::Metrics;
use crate::startup::{DRow, Tone};
use crate::theme::{self, panel};
use crate::util::{fmt_duration, hbytes, hsize_kb};

fn level_style(l: Level) -> Style {
    match l {
        Level::Safe => Style::new().fg(theme::p().ok).bold(),
        Level::Review => Style::new().fg(theme::p().warn).bold(),
        Level::Careful => Style::new().fg(theme::p().err).bold(),
        Level::None => Style::new(),
    }
}

fn st_style(s: St) -> Style {
    match s {
        St::Ok => Style::new().fg(theme::p().ok).bold(),
        St::Info => Style::new().fg(theme::p().info).bold(),
        St::Warn => Style::new().fg(theme::p().warn).bold(),
        St::Fail => Style::new().fg(theme::p().err).bold(),
    }
}

fn pct_color(p: f64) -> Color {
    if p >= 0.9 {
        theme::p().err
    } else if p >= 0.7 {
        theme::p().warn
    } else {
        theme::p().ok
    }
}

fn highlight() -> Style {
    theme::highlight()
}

fn trunc(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else if w > 3 {
        format!("{}...", s.chars().take(w - 3).collect::<String>())
    } else {
        s.chars().take(w).collect()
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    if area.width < 80 || area.height < 20 {
        f.render_widget(
            Paragraph::new("Terminal too small (need 80x20). Resize or press q."),
            area,
        );
        return;
    }
    f.render_widget(Block::new().style(theme::base()), area);
    let m = app.metrics();
    let [header, tabs, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(area);

    // header
    let mut spans = vec![
        Span::styled(" Mac Doctor ", theme::tab_active()),
        Span::styled(format!(" {}  {}  ", m.info.host, m.info.os), theme::muted()),
        Span::styled(
            format!("CPU {:>3.0}% ", m.cpu),
            Style::new().fg(pct_color(m.cpu as f64 / 100.0)),
        ),
        Span::styled(
            format!("MEM {:>3.0}% ", m.mem_pct() * 100.0),
            Style::new().fg(pct_color(m.mem_pct())),
        ),
        Span::styled(
            format!("Free {} ", hbytes(m.disk_free)),
            Style::new().fg(pct_color(m.disk_used_pct())),
        ),
    ];
    if app.trashed_kb > 0 {
        spans.push(Span::styled(
            format!(" Moved to Trash: {} ", hsize_kb(Some(app.trashed_kb))),
            Style::new().fg(theme::p().accent),
        ));
    }
    f.render_widget(Line::from(spans), header);

    let titles: Vec<Line> = TABS
        .iter()
        .enumerate()
        .map(|(i, t)| Line::from(format!("{} {}", i + 1, t)))
        .collect();
    f.render_widget(
        Tabs::new(titles)
            .select(app.tab)
            .style(theme::tab_idle())
            .highlight_style(theme::tab_active())
            .divider(" "),
        tabs,
    );

    match app.tab {
        T_DASH => draw_dash(f, app, &m, body),
        T_CLEAN => draw_clean(f, app, body),
        T_PROC => draw_proc(f, app, &m, body),
        T_START => draw_start(f, app, body),
        T_NET => draw_net(f, app, &m, body),
        T_MAINT => draw_maint(f, app, body),
        _ => {}
    }

    // footer
    let (text, style) = if let Some(b) = &app.busy {
        (
            format!(" {}", b),
            Style::new()
                .bg(theme::p().accent)
                .fg(theme::p().on_fill)
                .bold(),
        )
    } else if let Some((msg, t)) = app
        .flash
        .as_ref()
        .filter(|(_, t)| t.elapsed() < Duration::from_secs(8))
    {
        let _ = t;
        (
            format!(" {}", msg),
            Style::new().bg(theme::p().warn).fg(theme::p().on_fill),
        )
    } else {
        let hint = match app.tab {
            T_DASH => " 1-6 tabs  r recheck  t theme  , settings  T empty Trash  ? help  q quit",
            T_NET => " r re-check  n speed test  x quit process  K force kill  o reveal  ? help",
            T_CLEAN if app.cv.sub == BROWSE => {
                " Space select  a all SAFE  d clean  ->/Enter open  <-/Esc back  v treemap  [ ] view  s sort  o Finder  ? help"
            }
            T_CLEAN if app.cv.searching => " type to search  Enter done  Esc clear",
            T_CLEAN if app.cv.sub == HISTORY => {
                " u/Enter put back  o show in Finder  r refresh  / search  <-/-> view  ? help"
            }
            T_CLEAN if app.cv.sub == DUPES => {
                " r re-scan  Esc stop  Space select  a all extra copies  K keep this copy  d clean  o Finder  <-/-> view  ? help"
            }
            T_CLEAN if app.cv.sub == crate::app::APPS => {
                " Enter uninstall  L leftovers of removed apps  Space select  d clean  <-/-> view  s sort  o Finder  ? help"
            }
            T_CLEAN => {
                " Space select  a all SAFE  d clean  Enter open  <-/-> view  / search  f filter  s sort  o Finder  T empty Trash  ? help"
            }
            T_PROC => {
                " c/m/p/n sort  / filter  u mine  x quit proc  K force kill  o reveal  ? help"
            }
            T_START if app.sv.sub == S_LOGIN => {
                " [ ] view  Enter details  o System Settings > Login Items  r rescan  ? help"
            }
            T_START if app.sv.sub == S_EXT => {
                " [ ] view  Enter details  Space turn off/on  a macOS's own  o reveal  r rescan  ? help"
            }
            T_START => {
                " [ ] view  Enter details  Space disable/enable  d remove (own agents)  f filter  o reveal  r rescan  ? help"
            }
            T_MAINT if app.mv.sub == M_UPDATES => {
                " [ ] view  Enter update  s check app feeds online  o open app  r re-check  ? help"
            }
            _ => " [ ] Health/Tasks/Updates  Enter fix/run  r recheck  ? help",
        };
        (hint.to_string(), theme::bar())
    };
    f.render_widget(Paragraph::new(text).style(style), footer);

    if matches!(app.modal, Modal::Detail { .. }) {
        draw_detail(f, app, area);
    } else if matches!(app.modal, Modal::Run(_)) {
        draw_run(f, app, area);
    } else if let Modal::ThemePick { sel, original } = app.modal {
        draw_theme_pick(f, sel, original, area);
    } else if let Modal::Settings { sel, vals } = app.modal {
        draw_settings(f, sel, &vals, area);
    } else {
        draw_modal(f, app, area);
    }
}

fn tone_color(t: Tone) -> Color {
    let p = theme::p();
    match t {
        Tone::Normal => p.text,
        Tone::Muted => p.muted,
        Tone::Accent => p.accent,
        Tone::Ok => p.ok,
        Tone::Warn => p.warn,
        Tone::Err => p.err,
    }
}

/// Split `s` into pieces of at most `w` chars (at least one piece).
fn chunks(s: &str, w: usize) -> Vec<String> {
    let w = w.max(1);
    let cs: Vec<char> = s.chars().collect();
    if cs.is_empty() {
        return vec![String::new()];
    }
    cs.chunks(w).map(|c| c.iter().collect()).collect()
}

/// Detail rows -> wrapped lines. Keys in a run of rows at the same indent share one column.
fn detail_lines(rows: &[DRow], width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        match &rows[i] {
            DRow::Blank => out.push(Line::from("")),
            DRow::Heading(h) => {
                out.push(Line::from(Span::styled(
                    format!(" {} ", h),
                    theme::tab_active(),
                )));
            }
            DRow::Text { indent, text, tone } => {
                let style = Style::new().fg(tone_color(*tone));
                let style = if *tone == Tone::Accent {
                    style.bold()
                } else {
                    style
                };
                for (n, c) in chunks(text, width.saturating_sub(indent + 2))
                    .into_iter()
                    .enumerate()
                {
                    let pad = if n == 0 { *indent } else { indent + 2 };
                    out.push(Line::from(vec![
                        Span::raw(" ".repeat(pad)),
                        Span::styled(c, style),
                    ]));
                }
            }
            DRow::Kv { indent, .. } => {
                // key column for this run
                let run_end = rows[i..]
                    .iter()
                    .position(|r| !matches!(r, DRow::Kv { indent: j, .. } if j == indent))
                    .map(|p| i + p)
                    .unwrap_or(rows.len());
                let kw = rows[i..run_end]
                    .iter()
                    .map(|r| match r {
                        DRow::Kv { key, .. } => key.chars().count(),
                        _ => 0,
                    })
                    .max()
                    .unwrap_or(0)
                    .min(28);
                for r in &rows[i..run_end] {
                    let DRow::Kv { key, val, tone, .. } = r else {
                        continue;
                    };
                    let key_w = kw.max(key.chars().count());
                    let prefix = indent + key_w + 2;
                    let vw = width.saturating_sub(prefix).max(12);
                    for (n, c) in chunks(val, vw).into_iter().enumerate() {
                        let left = if n == 0 {
                            Span::styled(
                                format!("{}{:<w$}  ", " ".repeat(*indent), key, w = key_w),
                                theme::muted(),
                            )
                        } else {
                            Span::raw(" ".repeat(prefix))
                        };
                        out.push(Line::from(vec![
                            left,
                            Span::styled(c, Style::new().fg(tone_color(*tone))),
                        ]));
                    }
                }
                i = run_end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn draw_detail(f: &mut Frame, app: &mut App, area: Rect) {
    // full width between the header line and the footer, so nothing behind shows through
    let r = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    let inner_w = r.width.saturating_sub(4) as usize;
    let inner_h = r.height.saturating_sub(2) as usize;
    let Modal::Detail {
        title,
        rows,
        scroll,
    } = &mut app.modal
    else {
        return;
    };
    let lines = detail_lines(rows, inner_w);
    let max = lines.len().saturating_sub(inner_h);
    *scroll = (*scroll).min(max);
    let pos = format!(
        " {}-{} of {} ",
        (*scroll + 1).min(lines.len()),
        (*scroll + inner_h).min(lines.len()),
        lines.len()
    );
    let title = format!(" {} ", title);
    let shown: Vec<Line> = lines.into_iter().skip(*scroll).take(inner_h).collect();
    app.page = inner_h;
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(shown)
            .block(
                panel()
                    .border_style(Style::new().fg(theme::p().accent))
                    .title(title)
                    .title_bottom(
                        Line::from(" Up/Down PgUp/PgDn Home/End scroll   Esc close ")
                            .style(theme::muted()),
                    )
                    .title_bottom(
                        Line::from(pos)
                            .alignment(Alignment::Right)
                            .style(theme::muted()),
                    )
                    .padding(ratatui::widgets::Padding::horizontal(1)),
            )
            .style(theme::base()),
        r,
    );
}

/// In-app command run: live output of `runner::Job`, sticking to the tail unless scrolled up.
fn draw_run(f: &mut Frame, app: &mut App, area: Rect) {
    use crate::runner::Kind;
    let r = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    let inner_w = r.width.saturating_sub(4) as usize;
    let inner_h = r.height.saturating_sub(2) as usize;
    let Modal::Run(rv) = &mut app.modal else {
        return;
    };
    let p = theme::p();
    let st = rv.job.lock();
    let mut lines: Vec<Line> = Vec::new();
    for (k, s) in st.lines() {
        let style = match k {
            Kind::Head => Style::new().fg(p.accent).bold(),
            Kind::Cmd => Style::new().fg(p.muted),
            Kind::Out => Style::new().fg(p.text),
            Kind::Err => Style::new().fg(p.warn),
            Kind::Ok => Style::new().fg(p.ok),
            Kind::Bad => Style::new().fg(p.err).bold(),
        };
        for c in chunks(s, inner_w) {
            lines.push(Line::from(Span::styled(c, style)));
        }
    }
    let max = lines.len().saturating_sub(inner_h);
    if rv.follow || rv.scroll >= max {
        rv.scroll = max;
        rv.follow = true;
    }
    let secs = rv.job.started.elapsed().as_secs_f64();
    let (status, color) = if !st.done {
        const SPIN: &[char] = &['|', '/', '-', '\\'];
        let spin = SPIN[(rv.job.started.elapsed().as_millis() / 150) as usize % SPIN.len()];
        (
            format!(
                " {} running {}/{}  {:.0}s ",
                spin, st.current, st.total, secs
            ),
            p.accent,
        )
    } else if st.cancelled {
        (" cancelled ".to_string(), p.err)
    } else if st.failed > 0 {
        (format!(" {} failed ", st.failed), p.err)
    } else {
        (" done ".to_string(), p.ok)
    };
    let keys = if st.done {
        " Up/Down PgUp/PgDn Home/End scroll   Esc/Enter close "
    } else {
        " Up/Down PgUp/PgDn scroll   End follow   Esc cancel "
    };
    let pos = format!(
        " {}-{} of {} ",
        (rv.scroll + 1).min(lines.len()),
        (rv.scroll + inner_h).min(lines.len()),
        lines.len()
    );
    let title = format!(" {} ", rv.title);
    let shown: Vec<Line> = lines.into_iter().skip(rv.scroll).take(inner_h).collect();
    drop(st);
    app.page = inner_h;
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(shown)
            .block(
                panel()
                    .border_style(Style::new().fg(color))
                    .title(title)
                    .title(
                        Line::from(Span::styled(status, Style::new().fg(color).bold()))
                            .alignment(Alignment::Right),
                    )
                    .title_bottom(Line::from(keys).style(theme::muted()))
                    .title_bottom(
                        Line::from(pos)
                            .alignment(Alignment::Right)
                            .style(theme::muted()),
                    )
                    .padding(ratatui::widgets::Padding::horizontal(1)),
            )
            .style(theme::base()),
        r,
    );
}

fn draw_settings(f: &mut Frame, sel: usize, vals: &[f64; 4], area: Rect) {
    let p = theme::p();
    let mut lines = vec![Line::from("")];
    for (i, ((label, unit, _), v)) in SETTINGS.iter().zip(vals).enumerate() {
        let on = i == sel;
        let row = if on { theme::highlight() } else { Style::new() };
        let shown = if v.fract() == 0.0 {
            format!("{:.0}", v)
        } else {
            format!("{}", v)
        };
        lines.push(Line::from(vec![
            Span::styled(if on { " > " } else { "   " }, row.fg(p.accent)),
            Span::styled(format!("{:<30}", label), row.fg(p.text)),
            Span::styled(if on { " < " } else { "   " }, row.fg(p.muted)),
            Span::styled(format!("{:>6} {:<4}", shown, unit), row.fg(p.accent).bold()),
            Span::styled(if on { " > " } else { "   " }, row.fg(p.muted)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "   Saved in ~/Library/Application Support/mac-doctor/config.",
        Style::new().fg(p.muted),
    )));
    lines.push(Line::from(Span::styled(
        "   Flags on the command line (--min-mb ...) still win for that run.",
        Style::new().fg(p.muted),
    )));
    let w = 64u16.min(area.width);
    let h = (lines.len() as u16 + 2).min(area.height);
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines)
            .block(
                panel()
                    .border_style(Style::new().fg(p.accent))
                    .title(" Settings ")
                    .title_bottom(
                        Line::from(" Up/Down choose  Left/Right change  Enter save  Esc cancel ")
                            .style(theme::muted()),
                    ),
            )
            .style(theme::base()),
        r,
    );
}

fn draw_theme_pick(f: &mut Frame, sel: usize, original: theme::Theme, area: Rect) {
    let p = theme::p();
    let mut lines = vec![Line::from("")];
    for (i, t) in theme::ALL.iter().enumerate() {
        let tp = theme::palette(*t);
        let on = i == sel;
        let row = if on { theme::highlight() } else { Style::new() };
        let mut spans = vec![
            Span::styled(if on { " > " } else { "   " }, row.fg(p.accent)),
            Span::styled(format!("{} ", i + 1), row.fg(p.muted)),
            Span::styled(format!("{:<10}", t.name()), row.fg(p.text).bold()),
        ];
        for c in [tp.accent, tp.accent2, tp.ok, tp.warn, tp.err] {
            spans.push(Span::styled("██", row.fg(c)));
        }
        spans.push(Span::styled(format!("  {:<44}", t.desc()), row.fg(p.muted)));
        spans.push(Span::styled(
            if *t == original {
                "(current) "
            } else {
                "          "
            },
            row.fg(p.muted),
        ));
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Up/Down preview   Enter keep   Esc cancel",
        theme::muted(),
    )));
    let w = 88.min(area.width.saturating_sub(4));
    let h = lines.len() as u16 + 2;
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines)
            .block(
                panel()
                    .border_style(Style::new().fg(p.accent))
                    .title(format!(" Theme: {} ", theme::ALL[sel].name())),
            )
            .style(Style::new().bg(p.surface).fg(p.text)),
        r,
    );
}

fn draw_modal(f: &mut Frame, app: &App, area: Rect) {
    let (title, lines, prompt, color) = match &app.modal {
        Modal::None
        | Modal::Detail { .. }
        | Modal::ThemePick { .. }
        | Modal::Settings { .. }
        | Modal::Run(_) => return,
        Modal::Confirm {
            title,
            lines,
            phrase: None,
            ..
        } => (
            title,
            lines,
            "[y] Proceed    any other key: Cancel",
            theme::p().warn,
        ),
        Modal::Confirm {
            title,
            lines,
            phrase: Some(_),
            ..
        } => (
            title,
            lines,
            "Enter: confirm    Esc: cancel",
            theme::p().err,
        ),
        Modal::Info { title, lines } => (title, lines, "Press any key", theme::p().accent),
    };
    let typed = match &app.modal {
        Modal::Confirm {
            phrase: Some(ph),
            input,
            ..
        } => Some((ph.clone(), input.clone())),
        _ => None,
    };
    let w = (area.width.saturating_sub(4)).min(110);
    // Empty Trash: size is measured in the background and filled in when ready
    let trash_line = matches!(
        app.modal,
        Modal::Confirm {
            action: Action::EmptyTrash,
            ..
        }
    )
    .then(|| match *app.trash_size.lock().unwrap() {
        None => "Trash size: measuring...".to_string(),
        Some(None) => "Trash size: unknown without Full Disk Access".to_string(),
        Some(Some(kb)) => format!("Trash size: {}", hsize_kb(Some(kb))),
    });
    // Height from *wrapped* rows, with the prompt / typed input always kept on screen.
    let inner_w = w.saturating_sub(2).max(1) as usize;
    let rows_of = |s: &str| s.chars().count().max(1).div_ceil(inner_w);
    let mut fixed = 2 + 1 + rows_of(prompt); // borders, blank, prompt
    if let Some(t) = &trash_line {
        fixed += rows_of(t);
    }
    if let Some((ph, input)) = &typed {
        fixed += rows_of(&format!("Type {} to confirm:", ph))
            + rows_of(&format!("> {}_   matches", input))
            + 1;
    }
    let avail = (area.height as usize).saturating_sub(fixed).max(1);
    let total: usize = lines.iter().map(|l| rows_of(l)).sum();
    let mut used = 0;
    let mut shown: Vec<Line> = Vec::new();
    for l in lines.iter() {
        let r = rows_of(l);
        // when everything doesn't fit, stop one row early and say so
        let budget = if total > avail { avail - 1 } else { avail };
        if used + r > budget {
            shown.push(Line::from("..."));
            used += 1;
            break;
        }
        shown.push(Line::from(l.as_str()));
        used += r;
    }
    let h = (used + fixed).min(area.height as usize) as u16;
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    let mut text = shown;
    if let Some(t) = trash_line {
        text.push(Line::from(Span::styled(
            t,
            Style::new().fg(theme::p().warn).bold(),
        )));
    }
    text.push(Line::from(""));
    if let Some((ph, input)) = &typed {
        let p = theme::p();
        text.push(Line::from(vec![
            Span::raw("Type "),
            Span::styled(ph.clone(), Style::new().fg(p.warn).bold()),
            Span::raw(" to confirm:"),
        ]));
        let ok = input.trim() == ph;
        text.push(Line::from(vec![
            Span::styled("> ", Style::new().fg(p.muted)),
            Span::styled(
                input.clone(),
                Style::new().fg(if ok { p.ok } else { p.text }).bold(),
            ),
            Span::styled("_", Style::new().fg(p.accent)),
            Span::styled(if ok { "   matches" } else { "" }, Style::new().fg(p.ok)),
        ]));
        text.push(Line::from(""));
    }
    text.push(Line::from(Span::styled(
        prompt,
        Style::new().fg(color).bold(),
    )));
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(
                panel()
                    .border_style(Style::new().fg(color))
                    .title(format!(" {} ", title))
                    .title_style(Style::new().fg(color).bold()),
            )
            .style(Style::new().bg(theme::p().surface).fg(theme::p().text)),
        r,
    );
}

// ------------------------------------------------------------------ dashboard

fn last_n(h: &std::collections::VecDeque<u64>, n: usize) -> Vec<u64> {
    let skip = h.len().saturating_sub(n);
    h.iter().skip(skip).copied().collect()
}

fn draw_dash(f: &mut Frame, app: &mut App, m: &Metrics, area: Rect) {
    let [top, graphs, mid, bottom] = Layout::vertical([
        Constraint::Length(8),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Min(5),
    ])
    .areas(area);

    // system + power
    let [sys_a, pow_a] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(top);
    let i = &m.info;
    let kv = |k: &str, v: String| {
        Line::from(vec![
            Span::styled(format!("{:<9}", k), Style::new().fg(theme::p().label)),
            Span::raw(v),
        ])
    };
    let sys = vec![
        kv("Model", format!("{}  ({})", i.chip, i.model)),
        kv("System", i.os.clone()),
        kv(
            "Cores",
            format!("{}    RAM {}", i.cores, hbytes(i.mem_total)),
        ),
        kv("Uptime", fmt_duration(m.uptime)),
        kv(
            "Load",
            format!("{:.2}  {:.2}  {:.2}", m.load[0], m.load[1], m.load[2]),
        ),
        kv("Host", i.host.clone()),
    ];
    f.render_widget(Paragraph::new(sys).block(panel().title(" System ")), sys_a);

    let mut pow = Vec::new();
    match &m.battery {
        Some(b) => {
            pow.push(kv(
                "Battery",
                format!("{}%  {}  {}", b.percent, b.state, b.remaining),
            ));
            pow.push(kv("Source", b.source.clone()));
            pow.push(kv(
                "Health",
                b.health
                    .map(|h| format!("{:.0}% of design", h))
                    .unwrap_or("?".into()),
            ));
            pow.push(kv(
                "Cycles",
                b.cycles.map(|c| c.to_string()).unwrap_or("?".into()),
            ));
        }
        None => pow.push(kv("Power", "No battery (desktop Mac)".into())),
    }
    pow.push(kv("Thermal", m.thermal.clone()));
    let checks = app.checks.list.lock().unwrap().clone();
    let (fails, warns) = (
        checks.iter().filter(|c| c.status == St::Fail).count(),
        checks.iter().filter(|c| c.status == St::Warn).count(),
    );
    let health = if checks.is_empty() {
        Span::styled("checking...", Style::new().fg(theme::p().muted))
    } else if fails + warns == 0 {
        Span::styled(format!("all {} checks OK", checks.len()), st_style(St::Ok))
    } else {
        Span::styled(
            format!("{} fail, {} warning  (press 5)", fails, warns),
            st_style(if fails > 0 { St::Fail } else { St::Warn }),
        )
    };
    pow.push(Line::from(vec![
        Span::styled(
            format!("{:<9}", "Health"),
            Style::new().fg(theme::p().label),
        ),
        health,
    ]));
    f.render_widget(
        Paragraph::new(pow).block(panel().title(" Power & health ")),
        pow_a,
    );

    // cpu + mem sparklines
    let [cpu_a, mem_a] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(graphs);
    let w = cpu_a.width.saturating_sub(2) as usize;
    f.render_widget(
        Sparkline::default()
            .block(panel().title(format!(" CPU {:.0}%  (load {:.2}) ", m.cpu, m.load[0])))
            .data(last_n(&m.cpu_hist, w))
            .max(100)
            .style(Style::new().fg(pct_color(m.cpu as f64 / 100.0))),
        cpu_a,
    );
    f.render_widget(
        Sparkline::default()
            .block(panel().title(format!(
                " Memory {} / {}  pressure {} ",
                hbytes(m.mem_used),
                hbytes(m.mem_total),
                m.pressure_str()
            )))
            .data(last_n(&m.mem_hist, w))
            .max(100)
            .style(Style::new().fg(match m.pressure {
                4 => theme::p().err,
                2 => theme::p().warn,
                _ => theme::p().accent2,
            })),
        mem_a,
    );

    // per-core | network | disk & swap
    let [core_a, net_a, disk_a] = Layout::horizontal([
        Constraint::Percentage(34),
        Constraint::Percentage(33),
        Constraint::Percentage(33),
    ])
    .areas(mid);
    let inner_w = core_a.width.saturating_sub(2) as usize;
    let cols = if m.per_core.len() > 5 { 2 } else { 1 };
    let col_w = inner_w / cols;
    let bar_w = col_w.saturating_sub(10).max(3);
    let rows = m.per_core.len().div_ceil(cols);
    let mut lines = Vec::new();
    for r in 0..rows.min(5) {
        let mut spans = Vec::new();
        for c in 0..cols {
            let idx = c * rows + r;
            if let Some(u) = m.per_core.get(idx) {
                let n = ((*u as f64 / 100.0) * bar_w as f64).round() as usize;
                spans.push(Span::raw(format!("{:>2} ", idx)));
                spans.push(Span::styled(
                    "|".repeat(n.min(bar_w)),
                    Style::new().fg(pct_color(*u as f64 / 100.0)),
                ));
                spans.push(Span::raw(" ".repeat(bar_w - n.min(bar_w))));
                spans.push(Span::raw(format!("{:>4.0}% ", u)));
            }
        }
        lines.push(Line::from(spans));
    }
    if rows > 5 {
        lines.push(Line::from(format!("... {} cores", m.per_core.len())));
    }
    f.render_widget(
        Paragraph::new(lines).block(panel().title(" Cores ")),
        core_a,
    );

    let [rx_a, tx_a] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(net_a);
    let nw = net_a.width.saturating_sub(2) as usize;
    f.render_widget(
        Sparkline::default()
            .block(
                panel()
                    .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
                    .title(format!(" Net down {}/s ", hbytes(m.rx_rate))),
            )
            .data(last_n(&m.rx_hist, nw))
            .style(Style::new().fg(theme::p().ok)),
        rx_a,
    );
    f.render_widget(
        Sparkline::default()
            .block(
                panel()
                    .borders(Borders::BOTTOM | Borders::LEFT | Borders::RIGHT)
                    .title(format!(" up {}/s ", hbytes(m.tx_rate))),
            )
            .data(last_n(&m.tx_hist, nw))
            .style(Style::new().fg(theme::p().info)),
        tx_a,
    );

    let [d1, d2] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(disk_a);
    let du = m.disk_used_pct();
    f.render_widget(
        Gauge::default()
            .block(panel().title(" Disk (Data volume) "))
            .gauge_style(Style::new().fg(pct_color(du)).bg(theme::track()))
            .ratio(du.clamp(0.0, 1.0))
            .label(format!(
                "{} free of {}",
                hbytes(m.disk_free),
                hbytes(m.disk_total)
            )),
        d1,
    );
    let sw = if m.swap_total > 0 {
        m.swap_used as f64 / m.swap_total as f64
    } else {
        0.0
    };
    f.render_widget(
        Gauge::default()
            .block(panel().title(" Swap "))
            .gauge_style(Style::new().fg(pct_color(sw)).bg(theme::track()))
            .ratio(sw.clamp(0.0, 1.0))
            .label(format!(
                "{} / {}",
                hbytes(m.swap_used),
                hbytes(m.swap_total)
            )),
        d2,
    );

    // top processes | warnings
    let [tp_a, warn_a] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(bottom);
    let mut procs = m.procs.clone();
    procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    let n = tp_a.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = procs
        .iter()
        .take(n)
        .map(|p| {
            Row::new(vec![
                p.pid.to_string(),
                format!("{:.1}", p.cpu),
                hbytes(p.mem),
                p.name.clone(),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(7),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Fill(1),
            ],
        )
        .header(Row::new(vec!["PID", "CPU%", "MEM", "NAME"]).style(theme::header()))
        .block(panel().title(" Top processes (3 for all) ")),
        tp_a,
    );
    let wl: Vec<Line> = if checks.is_empty() {
        vec![Line::from("Running health checks...")]
    } else {
        checks
            .iter()
            .filter(|c| matches!(c.status, St::Fail | St::Warn))
            .map(|c| {
                Line::from(vec![
                    Span::styled(format!("{:<5}", c.status.as_str()), st_style(c.status)),
                    Span::raw(format!("{}: {}", c.name, c.detail)),
                ])
            })
            .chain(std::iter::once(Line::from(Span::styled(
                format!(
                    "{} checks OK",
                    checks.iter().filter(|c| c.status == St::Ok).count()
                ),
                st_style(St::Ok),
            ))))
            .collect()
    };
    f.render_widget(
        Paragraph::new(wl)
            .wrap(Wrap { trim: true })
            .block(panel().title(" Attention (5 to fix) ")),
        warn_a,
    );
}

// ------------------------------------------------------------------ cleaner

/// Squarified treemap of `vals` (sizes, largest first) in a w x h box; returns (x, y, w, h).
fn squarify(vals: &[f64], w: f64, h: f64) -> Vec<(f64, f64, f64, f64)> {
    let total: f64 = vals.iter().sum();
    if total <= 0.0 || w <= 0.0 || h <= 0.0 {
        return vec![];
    }
    let scale = w * h / total;
    let a: Vec<f64> = vals.iter().map(|v| v * scale).collect();
    let worst = |row: &[f64], side: f64| -> f64 {
        let s: f64 = row.iter().sum();
        let (mx, mn) = row
            .iter()
            .fold((0f64, f64::MAX), |(mx, mn), v| (mx.max(*v), mn.min(*v)));
        if mn <= 0.0 || s <= 0.0 {
            return f64::MAX;
        }
        (side * side * mx / (s * s)).max(s * s / (side * side * mn))
    };
    let (mut x, mut y, mut w, mut h) = (0.0, 0.0, w, h);
    let mut out = Vec::new();
    let mut i = 0;
    while i < a.len() {
        let side = w.min(h);
        let mut j = i + 1;
        while j < a.len() && worst(&a[i..=j], side) <= worst(&a[i..j], side) {
            j += 1;
        }
        let row = &a[i..j];
        let s: f64 = row.iter().sum();
        if w >= h {
            let cw = s / h;
            let mut yy = y;
            for v in row {
                let hh = v / cw;
                out.push((x, yy, cw, hh));
                yy += hh;
            }
            x += cw;
            w -= cw;
        } else {
            let rh = s / w;
            let mut xx = x;
            for v in row {
                let ww = v / rh;
                out.push((xx, y, ww, rh));
                xx += ww;
            }
            y += rh;
            h -= rh;
        }
        i = j;
    }
    out
}

/// Browse folder as a treemap: one coloured box per entry, the cursor's entry highlighted.
fn draw_treemap(
    f: &mut Frame,
    area: Rect,
    vis: &[std::sync::Arc<crate::cleaner::Item>],
    cur: Option<usize>,
) {
    let p = theme::p();
    // largest first; tiny entries would not get a cell anyway
    let mut idx: Vec<(usize, u64)> = vis
        .iter()
        .enumerate()
        .map(|(i, it)| (i, it.kb().unwrap_or(0)))
        .filter(|(_, kb)| *kb > 0)
        .collect();
    idx.sort_by_key(|(_, kb)| std::cmp::Reverse(*kb));
    idx.truncate(80);
    if idx.is_empty() || area.width < 4 || area.height < 2 {
        f.render_widget(
            Paragraph::new("(sizes still measuring...)").style(theme::muted()),
            area,
        );
        return;
    }
    // a cell is about twice as tall as wide: lay out in square units
    let vals: Vec<f64> = idx.iter().map(|(_, kb)| *kb as f64).collect();
    let rects = squarify(&vals, area.width as f64, area.height as f64 * 2.0);
    let colors = [p.accent, p.accent2, p.ok, p.warn, p.err];
    for (n, ((i, kb), (x, y, w, h))) in idx.iter().zip(rects).enumerate() {
        let x0 = area.x + x.round() as u16;
        let x1 = area.x + (x + w).round() as u16;
        let y0 = area.y + (y / 2.0).round() as u16;
        let y1 = area.y + ((y + h) / 2.0).round() as u16;
        let r = Rect {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0).min(area.right().saturating_sub(x0)),
            height: y1.saturating_sub(y0).min(area.bottom().saturating_sub(y0)),
        };
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let here = cur == Some(*i);
        let style = if here {
            theme::highlight().bold()
        } else {
            Style::new().bg(colors[n % colors.len()]).fg(p.on_fill)
        };
        let it = &vis[*i];
        let mut lines = vec![Line::from(it.label.clone())];
        if r.height > 1 {
            lines.push(Line::from(hsize_kb(Some(*kb))));
        }
        f.render_widget(Paragraph::new(lines).style(style), r);
    }
}

/// Local "YYYY-MM-DD HH:MM" for history rows.
fn local_time(secs: u64) -> String {
    let local = secs as i64 + crate::util::local_offset_secs();
    let (y, m, d) = crate::util::civil_from_days(local.div_euclid(86400));
    let t = local.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        t / 3600,
        t % 3600 / 60
    )
}

fn draw_history(f: &mut Frame, app: &mut App, list_a: Rect, det_a: Rect) {
    use crate::history::Status;
    let p = theme::p();
    let vis = app.history_visible();
    let keys: Vec<String> = vis
        .iter()
        .map(|(e, _)| format!("{}:{}", e.time, e.path))
        .collect();
    app.page = list_a.height.saturating_sub(3) as usize;
    let cur = app.cv.pos[HISTORY].sync(&keys);
    let rows: Vec<Row> = vis
        .iter()
        .map(|(e, st)| {
            let ss = match st {
                Status::InTrash => Style::new().fg(p.ok),
                Status::Back => Style::new().fg(p.accent),
                _ => Style::new().fg(p.muted),
            };
            Row::new(vec![
                Line::from(Span::styled(local_time(e.time), Style::new().fg(p.muted))),
                Line::from(format!("{:>10}", hsize_kb(Some(e.kb)))),
                Line::from(Span::styled(st.as_str(), ss)),
                Line::from(app.ctx.tilde(&e.path)),
                Line::from(Span::styled(e.source.clone(), Style::new().fg(p.muted))),
            ])
        })
        .collect();
    let total: u64 = vis.iter().map(|(e, _)| e.kb).sum();
    let in_trash = vis.iter().filter(|(_, s)| *s == Status::InTrash).count();
    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Length(10),
            Constraint::Length(13),
            Constraint::Fill(1),
            Constraint::Length(22),
        ],
    )
    .header(
        Row::new(vec![
            "WHEN",
            "      SIZE",
            "STATUS",
            "ORIGINAL PATH",
            "FROM",
        ])
        .style(theme::header()),
    )
    .block(panel().title(format!(
        " History: {} item(s), {} - {} still in the Trash ",
        vis.len(),
        hsize_kb(Some(total)),
        in_trash
    )))
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.cv.pos[HISTORY].state);
    if vis.is_empty() {
        f.render_widget(
            Paragraph::new(if app.cv.search.is_empty() {
                "(nothing moved to the Trash by mac-doctor yet)"
            } else {
                "(no match - Esc clears the search)"
            })
            .style(Style::new().fg(p.muted)),
            Rect {
                x: list_a.x + 4,
                y: list_a.y + 3,
                width: list_a.width.saturating_sub(8),
                height: 1,
            },
        );
    }
    let det = match cur.map(|i| &vis[i]) {
        Some((e, st)) => vec![
            Line::from(Span::styled(
                format!("Path: {}", app.ctx.tilde(&e.path)),
                Style::new().fg(p.muted),
            )),
            Line::from(match st {
                Status::InTrash => format!(
                    "In the Trash as \"{}\" - u puts it back.",
                    e.trash.as_deref().unwrap_or("?")
                ),
                Status::Back => "It is back at its original path.".to_string(),
                Status::Summary => {
                    "A folder's contents: put items back from the Trash in Finder (o).".to_string()
                }
                Status::Unknown => {
                    "Not found by name: u looks for it through Finder; o opens the Trash."
                        .to_string()
                }
            }),
        ],
        None => vec![],
    };
    f.render_widget(Paragraph::new(det), det_a);
}

fn draw_clean(f: &mut Frame, app: &mut App, area: Rect) {
    let [subs_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(area);
    if app.cv.sub == BROWSE && app.cv.stack.is_empty() {
        app.cv.sub = 0;
    }

    // sub tabs + scan status
    let mut spans = Vec::new();
    for (i, s) in SUBS.iter().enumerate() {
        if i == BROWSE && app.cv.stack.is_empty() {
            continue;
        }
        let st = if i == app.cv.sub {
            theme::tab_active()
        } else {
            theme::tab_idle()
        };
        spans.push(Span::styled(format!(" {} ", s), st));
        spans.push(Span::raw(" "));
    }
    let pending = PENDING.load(std::sync::atomic::Ordering::Relaxed);
    let status = if !app.scanner.is_done() {
        let spin = ["|", "/", "-", "\\"][(crate::util::now_millis() / 200 % 4) as usize];
        format!("{} {}", spin, app.scanner.status())
    } else if pending > 0 {
        format!("{} ({} measuring)", app.scanner.status(), pending)
    } else {
        app.scanner.status()
    };
    spans.push(Span::styled(
        format!("  {}", status),
        Style::new().fg(theme::p().accent),
    ));
    if app.cv.show_hidden {
        spans.push(Span::styled("   showing hidden", theme::header()));
    }
    if app.cv.searching || !app.cv.search.is_empty() {
        spans.push(Span::styled(
            format!(
                "   / {}{}",
                app.cv.search,
                if app.cv.searching { "_" } else { "" }
            ),
            theme::header(),
        ));
    }
    f.render_widget(Line::from(spans), subs_a);
    if app.cv.sub == HISTORY {
        draw_history(f, app, list_a, det_a);
        return;
    }

    let vis = app.clean_visible();
    let keys: Vec<String> = vis.iter().map(|i| i.path.clone()).collect();
    let browse = app.cv.sub == BROWSE;
    // Uninstall / orphans lists: show why each item is listed instead of a size bar
    let listed = browse && app.cv.stack.last().is_some_and(|b| b.title.is_some());
    let title = if browse {
        let b = app.cv.stack.last().unwrap();
        let tot: u64 = b
            .items
            .iter()
            .filter(|i| !i.gone())
            .map(|i| i.kb().unwrap_or(0))
            .sum();
        match &b.title {
            Some(t) => format!(" {}  ({}) ", t, hsize_kb(Some(tot))),
            None => format!(" {}  ({}) ", app.ctx.tilde(&b.path), hsize_kb(Some(tot))),
        }
    } else if app.cv.sub == DUPES {
        let d = app.cv.dup.lock().unwrap();
        if d.started {
            format!(" Duplicates: {} ", d.status)
        } else {
            " Duplicates ".to_string()
        }
    } else {
        format!(" {} ", SUBS[app.cv.sub])
    };
    // Only the rows on screen are built (a Browse folder can hold 10^5 entries).
    app.page = list_a.height.saturating_sub(3) as usize;
    let page = app.page.max(1);
    let pos = app.clean_pos();
    let cur = pos.sync(&keys);
    let mut offset = pos.state.offset();
    if let Some(c) = cur {
        if c < offset {
            offset = c;
        } else if c >= offset + page {
            offset = c + 1 - page;
        }
    }
    offset = offset.min(keys.len().saturating_sub(page));
    *pos.state.offset_mut() = offset;
    let end = (offset + page).min(vis.len());
    let window = &vis[offset..end];
    // one read per item: sizes change under us while measuring (a second, larger read
    // would push the bar past 10 and underflow `10 - n`)
    let kbs: Vec<Option<u64>> = window.iter().map(|i| i.kb()).collect();
    let maxkb = if browse {
        vis.iter()
            .map(|i| i.kb().unwrap_or(0))
            .max()
            .unwrap_or(1)
            .max(1)
    } else {
        1
    };
    let rows: Vec<Row> = window
        .iter()
        .zip(&kbs)
        .map(|(it, kb)| {
            let mark = if it.mode == crate::cleaner::Mode::Manual {
                " - "
            } else if it.selected() {
                "[x]"
            } else {
                "[ ]"
            };
            let info = if browse && !listed {
                let n = ((10 * kb.unwrap_or(0) / maxkb) as usize).min(10);
                format!("[{}{}]", "#".repeat(n), " ".repeat(10 - n))
            } else {
                // what grew since about a week ago (Candidates / Projects)
                match app.cv.growth.get(&it.path) {
                    Some((d, n)) => crate::growth::label(*d, *n),
                    None => it.get_extra(),
                }
            };
            let st = if it.selected() {
                Style::new().bold()
            } else {
                Style::new()
            };
            Row::new(vec![
                Span::raw(mark),
                Span::styled(it.level().as_str(), level_style(it.level())),
                Span::raw(format!("{:>10}", hsize_kb(*kb))),
                Span::raw(it.label.clone()),
                Span::styled(info, Style::new().fg(theme::p().muted)),
            ])
            .style(st)
        })
        .collect();
    let empty = vis.is_empty();
    let count = format!(" {}/{} ", cur.map(|c| c + 1).unwrap_or(0), keys.len());
    let mut view = TableState::default().with_selected(cur.map(|c| c - offset));
    let table = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(7),
            Constraint::Length(10),
            Constraint::Fill(1),
            Constraint::Length(18),
        ],
    )
    .header(Row::new(vec!["", "LEVEL", "      SIZE", "ITEM", ""]).style(theme::header()))
    .block(
        panel()
            .title(title.clone())
            .title_bottom(Line::from(count).alignment(Alignment::Right)),
    )
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    if browse && !listed && app.cv.treemap {
        let block = panel().title(title).title_bottom(
            Line::from(" v list ")
                .alignment(Alignment::Right)
                .style(theme::muted()),
        );
        let inner = block.inner(list_a);
        f.render_widget(Clear, list_a);
        f.render_widget(block, list_a);
        draw_treemap(f, inner, &vis, cur);
    } else {
        f.render_stateful_widget(table, list_a, &mut view);
    }
    if empty {
        let msg = if app.cv.sub == DUPES {
            let d = app.cv.dup.lock().unwrap();
            if app.cv.dup_busy.load(std::sync::atomic::Ordering::Relaxed) {
                "(comparing files... Esc stops)"
            } else if !d.done && app.cv.dup_user_stop {
                "(stopped - r to look for duplicates)"
            } else if !d.done {
                "(looking for identical files of 1 MB+ in Downloads, Documents, Desktop, Movies, Music, Pictures in a moment - Esc stops)"
            } else if d.groups.is_empty() {
                "(no duplicate files of 1 MB+ found)"
            } else {
                "(nothing here - try f to change the filter)"
            }
        } else if !app.scanner.is_done() {
            "(scanning...)"
        } else {
            "(nothing here - try f to change the filter)"
        };
        f.render_widget(
            Paragraph::new(msg).style(Style::new().fg(theme::p().muted)),
            Rect {
                x: list_a.x + 4,
                y: list_a.y + 3,
                width: list_a.width.saturating_sub(8),
                height: 1,
            },
        );
    }

    // details
    let sel = app.selected_items();
    let skb: u64 = sel.iter().map(|i| i.kb().unwrap_or(0)).sum();
    let mut det = Vec::new();
    if let Some(it) = cur.map(|i| &vis[i]) {
        det.push(Line::from(Span::styled(
            format!("Path: {}", app.ctx.tilde(&it.path)),
            Style::new().fg(theme::p().muted),
        )));
        let mut d = it.describe(app.ctx);
        if !it.note.is_empty() {
            d = format!("{}   {}", d, it.note);
        }
        det.push(Line::from(d));
    } else {
        det.push(Line::from(""));
        det.push(Line::from(""));
    }
    det.push(Line::from(Span::styled(
        format!(
            "Selected: {} item(s), {}    Filter: {}   Sort: {}",
            sel.len(),
            hsize_kb(Some(skb)),
            FILTERS[app.cv.filter].map(|l| l.as_str()).unwrap_or("all"),
            SORTS[app.cv.sort]
        ),
        Style::new().bold(),
    )));
    f.render_widget(Paragraph::new(det), det_a);
}

// ------------------------------------------------------------------ processes

fn draw_proc(f: &mut Frame, app: &mut App, m: &Metrics, area: Rect) {
    let [bar_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(2),
    ])
    .areas(area);
    let sort = match app.pv.sort {
        ProcSort::Cpu => "CPU",
        ProcSort::Mem => "memory",
        ProcSort::Pid => "pid",
        ProcSort::Name => "name",
    };
    let filter = if app.pv.editing {
        format!("{}_", app.pv.filter)
    } else {
        app.pv.filter.clone()
    };
    f.render_widget(
        Line::from(vec![
            Span::raw(format!(" {} processes   sort: ", m.procs.len())),
            Span::styled(sort, theme::header()),
            Span::raw("   filter: "),
            Span::styled(
                if filter.is_empty() {
                    "(none, press /)".to_string()
                } else {
                    filter
                },
                Style::new().fg(theme::p().warn),
            ),
            Span::raw(if app.pv.mine_only {
                "   [only mine]"
            } else {
                ""
            }),
        ]),
        bar_a,
    );
    let vis = app.proc_visible(m);
    let keys: Vec<String> = vis.iter().map(|p| p.pid.to_string()).collect();
    let cur = app.pv.pos.sync(&keys);
    app.page = list_a.height.saturating_sub(3) as usize;
    let total_mem = m.mem_total.max(1);
    let rows: Vec<Row> = vis
        .iter()
        .map(|p| {
            let cpu_style = if p.cpu >= 80.0 {
                Style::new().fg(theme::p().err)
            } else if p.cpu >= 25.0 {
                Style::new().fg(theme::p().warn)
            } else {
                Style::new()
            };
            let mem_style = if p.mem * 10 >= total_mem {
                Style::new().fg(theme::p().err)
            } else if p.mem * 33 >= total_mem {
                Style::new().fg(theme::p().warn)
            } else {
                Style::new()
            };
            Row::new(vec![
                Span::raw(format!("{:>6}", p.pid)),
                Span::raw(trunc(&p.user, 14)),
                Span::styled(format!("{:>6.1}", p.cpu), cpu_style),
                Span::styled(format!("{:>9}", hbytes(p.mem)), mem_style),
                Span::raw(format!("{:>8}", fmt_duration(p.run_time))),
                Span::raw(p.name.clone()),
                Span::styled(p.cmd.clone(), Style::new().fg(theme::p().muted)),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Length(14),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(28),
            Constraint::Fill(1),
        ],
    )
    .header(
        Row::new(vec![
            "   PID",
            "USER",
            "  CPU%",
            "      MEM",
            "    TIME",
            "NAME",
            "COMMAND",
        ])
        .style(theme::header()),
    )
    .block(panel())
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.pv.pos.state);
    let det = cur
        .map(|i| {
            let p = &vis[i];
            vec![
                Line::from(Span::styled(
                    (if p.exe.is_empty() { &p.cmd } else { &p.exe }).to_string(),
                    Style::new().fg(theme::p().muted),
                )),
                Line::from(format!(
                    "pid {}  parent {}  user {}  cpu {:.1}%  mem {}",
                    p.pid,
                    p.ppid,
                    p.user,
                    p.cpu,
                    hbytes(p.mem)
                )),
            ]
        })
        .unwrap_or_default();
    f.render_widget(Paragraph::new(det), det_a);
}

// ------------------------------------------------------------------ startup

fn kv_line(k: &str, v: impl Into<String>, vs: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {:<10}", k), Style::new().fg(theme::p().muted)),
        Span::styled(v.into(), vs),
    ])
}

fn draw_net(f: &mut Frame, app: &mut App, m: &Metrics, area: Rect) {
    let [top, ports_a] = Layout::vertical([Constraint::Length(10), Constraint::Min(5)]).areas(area);
    let [conn_a, checks_a] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(top);
    let st = app.nv.state.lock().unwrap().clone();
    let busy = app.nv.busy.load(std::sync::atomic::Ordering::Relaxed);
    let p = theme::p();
    let normal = Style::new().fg(p.text);
    let dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            s.to_string()
        }
    };

    // connection
    let mut c = vec![
        kv_line(
            "Interface",
            if st.port_name.is_empty() {
                dash(&st.iface)
            } else {
                format!("{} ({})", st.iface, st.port_name)
            },
            normal,
        ),
        kv_line("IP", dash(&st.ip), normal),
        kv_line("Gateway", dash(&st.gateway), normal),
        kv_line(
            "DNS",
            if st.dns.is_empty() {
                "-".into()
            } else {
                st.dns.join(", ")
            },
            normal,
        ),
        kv_line(
            "Traffic",
            format!("down {}/s   up {}/s", hbytes(m.rx_rate), hbytes(m.tx_rate)),
            normal,
        ),
    ];
    match (&st.wifi, st.wifi_done) {
        (Some(w), _) => {
            let (q, qs) = match w.snr() {
                Some(snr) if snr >= 25 => ("good", Style::new().fg(p.ok)),
                Some(snr) if snr >= 15 => ("fair", Style::new().fg(p.warn)),
                Some(_) => ("poor", Style::new().fg(p.err)),
                None => ("?", normal),
            };
            c.push(Line::from(vec![
                Span::styled(format!(" {:<10}", "Wi-Fi"), Style::new().fg(p.muted)),
                Span::styled(
                    match (w.signal, w.noise) {
                        (Some(s), Some(n)) => format!("{} dBm / noise {} dBm  ", s, n),
                        _ => format!("{}  ", w.status),
                    },
                    normal,
                ),
                Span::styled(q, qs.bold()),
            ]));
            c.push(kv_line(
                "",
                format!(
                    "ch {}  {}  {} Mbps  {}",
                    dash(&w.channel),
                    dash(&w.phy),
                    dash(&w.rate),
                    dash(&w.security)
                ),
                Style::new().fg(p.muted),
            ));
        }
        (None, false) => c.push(kv_line("Wi-Fi", "reading...", Style::new().fg(p.muted))),
        (None, true) => c.push(kv_line("Wi-Fi", "-", normal)),
    }
    f.render_widget(
        Paragraph::new(c).block(panel().title(" Connection ")),
        conn_a,
    );

    // checks
    let mut k = Vec::new();
    for pg in &st.pings {
        let (txt, sty) = if !pg.done {
            ("...".to_string(), Style::new().fg(p.muted))
        } else if let Some(e) = &pg.err {
            (e.clone(), Style::new().fg(p.err))
        } else {
            let loss = pg.loss_pct().unwrap_or(100.0);
            let sty = if loss >= 50.0 {
                Style::new().fg(p.err)
            } else if loss > 0.0 || pg.avg_ms.is_some_and(|a| a > 100.0) {
                Style::new().fg(p.warn)
            } else {
                Style::new().fg(p.ok)
            };
            (
                format!(
                    "{}   loss {:.0}%",
                    pg.avg_ms
                        .map(|a| format!("{:.1} ms", a))
                        .unwrap_or("no reply".into()),
                    loss
                ),
                sty,
            )
        };
        k.push(Line::from(vec![
            Span::styled(
                format!(" {:<14}", format!("ping {}", pg.label)),
                Style::new().fg(p.muted),
            ),
            Span::styled(format!("{:<16}", pg.host), normal),
            Span::styled(txt, sty),
        ]));
    }
    if !st.dns_done && !st.pings.is_empty() {
        k.push(kv_line("DNS lookup", "...", Style::new().fg(p.muted)));
    }
    for d in &st.dns_tests {
        let (txt, sty) = match (d.ms, &d.err) {
            (Some(ms), _) => (
                format!("{:.0} ms", ms),
                Style::new().fg(if ms > 500.0 { p.warn } else { p.ok }),
            ),
            (None, Some(e)) => (e.clone(), Style::new().fg(p.err)),
            _ => ("?".into(), normal),
        };
        k.push(Line::from(vec![
            Span::styled(format!(" {:<14}", "DNS lookup"), Style::new().fg(p.muted)),
            Span::styled(format!("{:<16}", d.name), normal),
            Span::styled(txt, sty),
        ]));
    }
    // the router does not answer but the internet does: say why that may be
    let gw_silent = st
        .pings
        .iter()
        .any(|g| g.label == "gateway" && g.done && g.recv == 0);
    let net_ok = st.pings.iter().any(|g| g.label == "internet" && g.recv > 0);
    if gw_silent && net_ok {
        k.push(Line::from(Span::styled(
            " Router doesn't answer ping (some block it), or this terminal lacks",
            Style::new().fg(p.muted),
        )));
        k.push(Line::from(Span::styled(
            " Local Network access: Settings > Privacy & Security > Local Network.",
            Style::new().fg(p.muted),
        )));
    } else {
        k.push(Line::from(""));
    }
    k.push(Line::from(Span::styled(
        if busy {
            " checking...".to_string()
        } else {
            match st.updated {
                Some(t) => format!(
                    " checked {}s ago - r re-check, n speed test",
                    t.elapsed().as_secs()
                ),
                None => " r check, n speed test".into(),
            }
        },
        Style::new().fg(if busy { p.accent } else { p.muted }),
    )));
    f.render_widget(Paragraph::new(k).block(panel().title(" Checks ")), checks_a);

    // listening ports
    let keys: Vec<String> = st
        .ports
        .iter()
        .map(|l| format!("{}:{}", l.pid, l.port))
        .collect();
    app.nv.pos.sync(&keys);
    app.page = ports_a.height.saturating_sub(3) as usize;
    let public = st.ports.iter().filter(|l| l.public()).count();
    let rows: Vec<Row> = st
        .ports
        .iter()
        .map(|l| {
            let (scope, ss) = if l.public() {
                ("PUBLIC", Style::new().fg(p.warn).bold())
            } else {
                ("local", Style::new().fg(p.muted))
            };
            Row::new(vec![
                Line::from(format!("{:>5}", l.port)),
                Line::from(Span::styled(scope, ss)),
                Line::from(l.cmd.clone()),
                Line::from(l.pid.to_string()),
                Line::from(Span::styled(l.addrs.join("  "), Style::new().fg(p.muted))),
            ])
        })
        .collect();
    let title = if st.ports_done || !busy {
        format!(
            " Listening TCP ports: {}  ({} open to the network) ",
            st.ports.len(),
            public
        )
    } else {
        " Listening TCP ports: reading... ".to_string()
    };
    let table = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Percentage(30),
            Constraint::Length(8),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(vec![" PORT", "SCOPE", "PROCESS", "PID", "ADDRESSES"]).style(theme::header()))
    .block(panel().title(title))
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, ports_a, &mut app.nv.pos.state);
}

/// `Launch agents  Login items  Extensions` tabs, then the view's own summary.
fn start_bar(app: &App, mut tail: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, s) in START_SUBS.iter().enumerate() {
        let st = if i == app.sv.sub {
            theme::tab_active()
        } else {
            theme::tab_idle()
        };
        spans.push(Span::styled(format!(" {} ", s), st));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::raw("  "));
    spans.append(&mut tail);
    if app.sv.loading.load(std::sync::atomic::Ordering::Relaxed) {
        spans.push(Span::styled(
            "   scanning...",
            Style::new().fg(theme::p().accent),
        ));
    }
    Line::from(spans)
}

fn on_off_style(on: bool) -> Style {
    if on {
        Style::new().fg(theme::p().ok)
    } else {
        Style::new().fg(theme::p().muted)
    }
}

fn draw_login(f: &mut Frame, app: &mut App, area: Rect) {
    let [bar_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(area);
    let err = app.sv.login.lock().unwrap().clone().err();
    let vis = app.login_visible();
    let on = vis.iter().filter(|i| i.enabled).count();
    f.render_widget(
        start_bar(
            app,
            vec![Span::raw(format!(
                "{} login items / background tasks, {} on",
                vis.len(),
                on
            ))],
        ),
        bar_a,
    );
    let keys: Vec<String> = vis.iter().map(|i| i.identifier.clone()).collect();
    let cur = app.sv.pos_l.sync(&keys);
    app.page = list_a.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = vis
        .iter()
        .map(|it| {
            let mut name = vec![Span::raw(it.name.clone())];
            if it.managed {
                name.push(Span::styled(
                    "  MANAGED",
                    Style::new().fg(theme::p().accent2).bold(),
                ));
            }
            Row::new(vec![
                Line::from(Span::styled(it.status(), on_off_style(it.enabled))),
                Line::from(it.kind.clone()),
                Line::from(name),
                Line::from(it.from().to_string()),
                Line::from(Span::styled(
                    it.path().to_string(),
                    Style::new().fg(theme::p().muted),
                )),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(17),
            Constraint::Percentage(28),
            Constraint::Length(22),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(vec!["STATUS", "TYPE", "NAME", "FROM", "RUNS"]).style(theme::header()))
    .block(panel())
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.sv.pos_l.state);
    let det = match (cur, err) {
        (_, Some(e)) => vec![
            Line::from(Span::styled(e, Style::new().fg(theme::p().warn))),
            Line::from(
                "Login items are still in System Settings > General > Login Items (press o).",
            ),
        ],
        (Some(i), None) => {
            let it = &vis[i];
            vec![
                Line::from(Span::styled(
                    format!("Identifier: {}", it.identifier),
                    Style::new().fg(theme::p().muted),
                )),
                Line::from(format!(
                    "Developer: {}",
                    if it.developer.is_empty() {
                        "?"
                    } else {
                        &it.developer
                    }
                )),
                Line::from(if it.managed {
                    "Company-managed security software - leave it alone."
                } else if it.legacy() {
                    "Legacy launchd agent: toggle it in the Launch agents view ([) or System Settings (o)."
                } else {
                    "Turn it off in System Settings > General > Login Items (press o)."
                }),
            ]
        }
        (None, None) => vec![Line::from(
            if app.sv.loading.load(std::sync::atomic::Ordering::Relaxed) {
                "Reading Background Task Management..."
            } else {
                ""
            },
        )],
    };
    f.render_widget(Paragraph::new(det), det_a);
}

fn draw_ext(f: &mut Frame, app: &mut App, area: Rect) {
    let [bar_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(area);
    let vis = app.ext_visible();
    let off = vis.iter().filter(|i| !i.enabled()).count();
    f.render_widget(
        start_bar(
            app,
            vec![Span::raw(format!(
                "{} extensions, {} off{}",
                vis.len(),
                off,
                if app.sv.show_apple {
                    "   (incl. macOS)"
                } else {
                    "   (a: show macOS's own)"
                }
            ))],
        ),
        bar_a,
    );
    let keys: Vec<String> = vis
        .iter()
        .map(|i| format!("{}{}", if i.system { "sys:" } else { "" }, i.id))
        .collect();
    let cur = app.sv.pos_x.sync(&keys);
    app.page = list_a.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = vis
        .iter()
        .map(|it| {
            let mut name = vec![Span::raw(it.name.clone())];
            if it.managed {
                name.push(Span::styled(
                    "  MANAGED",
                    Style::new().fg(theme::p().accent2).bold(),
                ));
            }
            Row::new(vec![
                Line::from(Span::styled(it.status(), on_off_style(it.enabled()))),
                Line::from(it.kind()),
                Line::from(name),
                Line::from(it.parent.clone()),
                Line::from(Span::styled(
                    it.id.clone(),
                    Style::new().fg(theme::p().muted),
                )),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Length(13),
            Constraint::Percentage(28),
            Constraint::Length(20),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(vec!["STATUS", "KIND", "NAME", "APP", "IDENTIFIER"]).style(theme::header()))
    .block(panel())
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.sv.pos_x.state);
    let det = cur
        .map(|i| {
            let it = &vis[i];
            vec![
                Line::from(Span::styled(
                    format!("Path: {}", if it.path.is_empty() { "?" } else { &it.path }),
                    Style::new().fg(theme::p().muted),
                )),
                Line::from(format!(
                    "Extension point: {}",
                    if it.sdk.is_empty() { "?" } else { &it.sdk }
                )),
                Line::from(
                    it.refusal().unwrap_or(
                        "Space turns it off for you (reversible); the app keeps working.",
                    ),
                ),
            ]
        })
        .unwrap_or_else(|| {
            vec![Line::from(
                if app.sv.loading.load(std::sync::atomic::Ordering::Relaxed) {
                    "Reading extensions..."
                } else {
                    "No third-party extensions (a: show macOS's own)."
                },
            )]
        });
    f.render_widget(Paragraph::new(det), det_a);
}

fn draw_start(f: &mut Frame, app: &mut App, area: Rect) {
    match app.sv.sub {
        S_LOGIN => return draw_login(f, app, area),
        S_EXT => return draw_ext(f, app, area),
        _ => {}
    }
    let [bar_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .areas(area);
    let vis = app.startup_visible();
    let loading = app.sv.loading.load(std::sync::atomic::Ordering::Relaxed);
    let all = app.sv.items.lock().unwrap().clone();
    let orphans = all.iter().filter(|i| i.orphaned()).count();
    f.render_widget(
        start_bar(
            app,
            vec![
                Span::raw(format!("{} agents/daemons   filter: ", all.len())),
                Span::styled(START_FILTERS[app.sv.filter], theme::header()),
                Span::raw(format!("   orphaned: {}", orphans)),
            ],
        ),
        bar_a,
    );
    let keys: Vec<String> = vis.iter().map(|i| i.plist.clone()).collect();
    let cur = app.sv.pos.sync(&keys);
    app.page = list_a.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = vis
        .iter()
        .map(|it| {
            let st = match it.status() {
                "running" => Style::new().fg(theme::p().ok),
                "disabled" => Style::new().fg(theme::p().muted),
                _ => Style::new(),
            };
            let mut flags = Vec::new();
            if it.managed {
                flags.push(Span::styled(
                    "MANAGED ",
                    Style::new().fg(theme::p().accent2).bold(),
                ));
            }
            if it.orphaned() {
                flags.push(Span::styled(
                    "ORPHAN ",
                    Style::new().fg(theme::p().err).bold(),
                ));
            }
            if it.run_at_load {
                flags.push(Span::raw("atload "));
            }
            if it.keep_alive {
                flags.push(Span::raw("keepalive "));
            }
            Row::new(vec![
                Line::from(Span::styled(it.status(), st)),
                Line::from(it.scope.as_str()),
                Line::from(it.label.clone()),
                Line::from(flags),
                Line::from(Span::styled(
                    it.program.clone(),
                    Style::new().fg(theme::p().muted),
                )),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Percentage(40),
            Constraint::Length(28),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(vec!["STATUS", "SCOPE", "LABEL", "FLAGS", "PROGRAM"]).style(theme::header()))
    .block(panel())
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.sv.pos.state);
    let det = cur
        .map(|i| {
            let it = &vis[i];
            let action = if it.managed {
                "Company-managed security software - leave it alone.".to_string()
            } else if it.orphaned() {
                "The program is gone (app deleted?). Safe to disable; remove if it's your own agent.".to_string()
            } else if it.scope == crate::startup::Scope::Daemon {
                "Runs as root at boot. Disable only if you know the app; needs sudo.".to_string()
            } else {
                "Runs at login. Disable if you don't need the app's background helper.".to_string()
            };
            vec![
                Line::from(Span::styled(format!("Plist: {}", app.ctx.tilde(&it.plist)), Style::new().fg(theme::p().muted))),
                Line::from(format!("Program: {}", if it.program.is_empty() { "?" } else { &it.program })),
                Line::from(action),
            ]
        })
        .unwrap_or_else(|| vec![Line::from(if loading { "Scanning launchd..." } else { "" })]);
    f.render_widget(Paragraph::new(det), det_a);
}

// ------------------------------------------------------------------ maintenance

fn draw_updates(f: &mut Frame, app: &mut App, list_a: Rect, det_a: Rect) {
    use crate::updates::Source;
    let st = app.mv.upd.lock().unwrap().clone();
    let busy = app.mv.upd_busy.load(std::sync::atomic::Ordering::Relaxed);
    let p = theme::p();
    let keys: Vec<String> = st.items.iter().map(|u| u.key()).collect();
    let cur = app.mv.pos_u.sync(&keys);
    let rows: Vec<Row> = st
        .items
        .iter()
        .map(|u| {
            Row::new(vec![
                Line::from(u.name.clone()),
                Line::from(Span::styled(u.installed.clone(), Style::new().fg(p.muted))),
                Line::from(Span::styled(u.latest.clone(), Style::new().fg(p.ok).bold())),
                Line::from(u.source.as_str()),
                Line::from(Span::styled(
                    if u.pinned { "pinned" } else { "" },
                    Style::new().fg(p.warn),
                )),
            ])
        })
        .collect();
    let mut status = Vec::new();
    if busy {
        status.push("checking brew / App Store...".to_string());
    }
    if st.sparkle_running {
        status.push("checking app feeds online...".into());
    }
    let title = if !status.is_empty() {
        format!(" Updates: {} ", status.join(", "))
    } else if st.local_done {
        format!(
            " Updates: {} available{} ",
            st.items.len(),
            if st.sparkle_done {
                ""
            } else {
                "   (s: also check apps' own feeds online)"
            }
        )
    } else {
        " Updates ".to_string()
    };
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(35),
            Constraint::Length(18),
            Constraint::Length(18),
            Constraint::Length(14),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(vec!["NAME", "INSTALLED", "LATEST", "FROM", ""]).style(theme::header()))
    .block(panel().title(title))
    .row_highlight_style(highlight())
    .highlight_symbol(theme::sel_symbol());
    f.render_stateful_widget(table, list_a, &mut app.mv.pos_u.state);
    if st.items.is_empty() && st.local_done && !busy && !st.sparkle_running {
        f.render_widget(
            Paragraph::new("Everything listed by Homebrew is up to date.")
                .style(Style::new().fg(p.ok)),
            Rect {
                x: list_a.x + 4,
                y: list_a.y + 3,
                width: list_a.width.saturating_sub(8),
                height: 1,
            },
        );
    }
    let mut det: Vec<Line> = match cur.map(|i| &st.items[i]) {
        Some(u) => vec![Line::from(Span::styled(
            match (&u.source, u.cmd()) {
                (_, Some(c)) => format!("Enter: {} (asks first, output shown here)", c.display()),
                (Source::Sparkle(_), None) => {
                    "Updates itself: o opens it, then use its Check for Updates.".into()
                }
                _ => format!("Pinned: `brew unpin {}` to allow updates.", u.name),
            },
            Style::new().fg(p.accent),
        ))],
        None => vec![],
    };
    for n in &st.notes {
        det.push(Line::from(Span::styled(
            n.clone(),
            Style::new().fg(p.muted),
        )));
    }
    f.render_widget(Paragraph::new(det).wrap(Wrap { trim: true }), det_a);
}

fn draw_maint(f: &mut Frame, app: &mut App, area: Rect) {
    let [subs_a, list_a, det_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(4),
    ])
    .areas(area);
    let running = app
        .checks
        .running
        .load(std::sync::atomic::Ordering::Relaxed);
    let mut spans = Vec::new();
    for (i, s) in MAINT_SUBS.iter().enumerate() {
        let st = if i == app.mv.sub {
            theme::tab_active()
        } else {
            theme::tab_idle()
        };
        spans.push(Span::styled(format!(" {} ", s), st));
        spans.push(Span::raw(" "));
    }
    if running {
        spans.push(Span::styled(
            "  running checks...",
            Style::new().fg(theme::p().accent),
        ));
    }
    f.render_widget(Line::from(spans), subs_a);
    app.page = list_a.height.saturating_sub(3) as usize;

    if app.mv.sub == M_UPDATES {
        draw_updates(f, app, list_a, det_a);
    } else if app.mv.sub == 0 {
        let list = app.checks.list.lock().unwrap().clone();
        let keys: Vec<String> = list.iter().map(|c| c.name.to_string()).collect();
        let cur = app.mv.pos_h.sync(&keys);
        let rows: Vec<Row> = list
            .iter()
            .map(|c| {
                let fix = match &c.fix {
                    Fix::None => "",
                    _ => "fix",
                };
                Row::new(vec![
                    Span::styled(c.status.as_str(), st_style(c.status)),
                    Span::raw(c.name),
                    Span::raw(c.detail.clone()),
                    Span::styled(fix, Style::new().fg(theme::p().accent)),
                ])
            })
            .collect();
        let table = Table::new(
            rows,
            [
                Constraint::Length(5),
                Constraint::Length(28),
                Constraint::Fill(1),
                Constraint::Length(4),
            ],
        )
        .header(Row::new(vec!["", "CHECK", "RESULT", ""]).style(theme::header()))
        .block(panel())
        .row_highlight_style(highlight())
        .highlight_symbol(theme::sel_symbol());
        f.render_stateful_widget(table, list_a, &mut app.mv.pos_h.state);
        let det: Vec<Line> = match cur.map(|i| &list[i]) {
            Some(c) => {
                let fix = match &c.fix {
                    Fix::None => "No automatic fix.".to_string(),
                    Fix::Goto(t, label) => format!("Enter: {} (tab {}).", label, t + 1),
                    Fix::EmptyTrash => "Enter: empty the Trash (asks first).".to_string(),
                    Fix::Cmds(cmds) => format!(
                        "Enter: {}",
                        cmds.iter()
                            .map(|c| c.display())
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                };
                vec![
                    Line::from(format!("{}: {}", c.name, c.detail)),
                    Line::from(Span::styled(fix, Style::new().fg(theme::p().accent))),
                ]
            }
            None => vec![Line::from(if running { "Running checks..." } else { "" })],
        };
        f.render_widget(Paragraph::new(det).wrap(Wrap { trim: true }), det_a);
    } else {
        let keys: Vec<String> = app.mv.tasks.iter().map(|t| t.name.to_string()).collect();
        let cur = app.mv.pos_t.sync(&keys);
        let rows: Vec<Row> = app
            .mv
            .tasks
            .iter()
            .map(|t| {
                let avail = t.available();
                Row::new(vec![
                    Span::styled(
                        if t.needs_sudo() { "sudo" } else { "" },
                        Style::new().fg(theme::p().warn),
                    ),
                    Span::styled(
                        t.name,
                        if avail {
                            Style::new()
                        } else {
                            Style::new().fg(theme::p().muted)
                        },
                    ),
                    Span::styled(
                        if avail {
                            t.desc.to_string()
                        } else {
                            "(not installed)".into()
                        },
                        Style::new().fg(theme::p().muted),
                    ),
                ])
            })
            .collect();
        let table = Table::new(
            rows,
            [
                Constraint::Length(5),
                Constraint::Length(42),
                Constraint::Fill(1),
            ],
        )
        .header(Row::new(vec!["", "TASK", "WHAT IT DOES"]).style(theme::header()))
        .block(panel())
        .row_highlight_style(highlight())
        .highlight_symbol(theme::sel_symbol());
        f.render_stateful_widget(table, list_a, &mut app.mv.pos_t.state);
        let det: Vec<Line> = cur
            .map(|i| {
                let t = &app.mv.tasks[i];
                let mut v = vec![Line::from(t.desc)];
                for c in t.cmds.iter().take(3) {
                    v.push(Line::from(Span::styled(
                        format!("  $ {}", c.display()),
                        Style::new().fg(theme::p().muted),
                    )));
                }
                v
            })
            .unwrap_or_default();
        f.render_widget(Paragraph::new(det), det_a);
    }
}

#[cfg(test)]
mod treemap_tests {
    use super::squarify;

    #[test]
    fn squarify_tiles_the_box() {
        let vals = [50.0, 25.0, 12.0, 8.0, 5.0];
        let r = squarify(&vals, 40.0, 20.0);
        assert_eq!(r.len(), vals.len());
        let area: f64 = r.iter().map(|(_, _, w, h)| w * h).sum();
        assert!((area - 800.0).abs() < 1e-6, "area {}", area);
        for (x, y, w, h) in &r {
            assert!(*x >= -1e-9 && *y >= -1e-9 && x + w <= 40.0 + 1e-6 && y + h <= 20.0 + 1e-6);
        }
        // proportional: the first box holds half the area
        assert!((r[0].2 * r[0].3 - 400.0).abs() < 1e-6);
        assert!(squarify(&[], 10.0, 10.0).is_empty());
        assert!(squarify(&[0.0], 10.0, 10.0).is_empty());
    }
}
