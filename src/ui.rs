//! Rendering. Pure drawing from App state (only TableState / page size are written).

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, Paragraph, Row, Sparkline, Table, Tabs, Wrap,
};

use crate::app::*;
use crate::cleaner::{Level, PENDING};
use crate::maint::{Fix, St};
use crate::metrics::Metrics;
use crate::util::{fmt_duration, hbytes, hsize_kb};

const ACCENT: Color = Color::Cyan;

fn level_style(l: Level) -> Style {
    match l {
        Level::Safe => Style::new().fg(Color::Green).bold(),
        Level::Review => Style::new().fg(Color::Yellow).bold(),
        Level::Careful => Style::new().fg(Color::Red).bold(),
        Level::None => Style::new(),
    }
}

fn st_style(s: St) -> Style {
    match s {
        St::Ok => Style::new().fg(Color::Green).bold(),
        St::Info => Style::new().fg(Color::Blue).bold(),
        St::Warn => Style::new().fg(Color::Yellow).bold(),
        St::Fail => Style::new().fg(Color::Red).bold(),
    }
}

fn pct_color(p: f64) -> Color {
    if p >= 0.9 {
        Color::Red
    } else if p >= 0.7 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn highlight() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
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
        Span::styled(
            " Mac Doctor ",
            Style::new().bg(ACCENT).fg(Color::Black).bold(),
        ),
        Span::raw(format!(" {}  {}  ", m.info.host, m.info.os)),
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
            Style::new().fg(ACCENT),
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
            .highlight_style(Style::new().bg(ACCENT).fg(Color::Black).bold())
            .divider(" "),
        tabs,
    );

    match app.tab {
        T_DASH => draw_dash(f, app, &m, body),
        T_CLEAN => draw_clean(f, app, body),
        T_PROC => draw_proc(f, app, &m, body),
        T_START => draw_start(f, app, body),
        _ => draw_maint(f, app, body),
    }

    // footer
    let (text, style) = if let Some(b) = &app.busy {
        (
            format!(" {}", b),
            Style::new().bg(Color::Yellow).fg(Color::Black).bold(),
        )
    } else if let Some((msg, t)) = app
        .flash
        .as_ref()
        .filter(|(_, t)| t.elapsed() < Duration::from_secs(8))
    {
        let _ = t;
        (
            format!(" {}", msg),
            Style::new().bg(Color::Yellow).fg(Color::Black),
        )
    } else {
        let hint = match app.tab {
            T_DASH => " 1-5 tabs  r recheck  T empty Trash  ? help  q quit",
            T_CLEAN if app.cv.sub == BROWSE => {
                " Space select  a all SAFE  d clean  ->/Enter open  <-/Esc back  [ ] view  f filter  s sort  o Finder  T empty Trash  ? help"
            }
            T_CLEAN => {
                " Space select  a all SAFE  d clean  Enter open  <-/-> view  f filter  s sort  o Finder  T empty Trash  ? help"
            }
            T_PROC => {
                " c/m/p/n sort  / filter  u mine  x quit proc  K force kill  o reveal  ? help"
            }
            T_START => {
                " Space disable/enable  d remove (own agents)  f filter  o reveal  r rescan  ? help"
            }
            _ => " [ ] Health/Tasks  Enter fix/run  r recheck  ? help",
        };
        (
            hint.to_string(),
            Style::new().add_modifier(Modifier::REVERSED),
        )
    };
    f.render_widget(Paragraph::new(text).style(style), footer);

    draw_modal(f, app, area);
}

fn draw_modal(f: &mut Frame, app: &App, area: Rect) {
    let (title, lines, prompt, color) = match &app.modal {
        Modal::None => return,
        Modal::Confirm { title, lines, .. } => (
            title,
            lines,
            "[y] Proceed    any other key: Cancel",
            Color::Blue,
        ),
        Modal::Info { title, lines } => (title, lines, "Press any key", Color::DarkGray),
    };
    let w = (area.width.saturating_sub(4)).min(110);
    let maxl = area.height.saturating_sub(8) as usize;
    let shown: Vec<Line> = lines
        .iter()
        .take(maxl)
        .map(|l| Line::from(l.as_str()))
        .collect();
    let h = shown.len() as u16 + 4;
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    let mut text = shown;
    text.push(Line::from(""));
    text.push(Line::from(Span::styled(prompt, Style::new().bold())));
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(
                Block::bordered()
                    .title(format!(" {} ", title))
                    .title_style(Style::new().bold()),
            )
            .style(Style::new().bg(color).fg(Color::White)),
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
            Span::styled(format!("{:<9}", k), Style::new().fg(ACCENT)),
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
    f.render_widget(
        Paragraph::new(sys).block(Block::bordered().title(" System ")),
        sys_a,
    );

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
        Span::styled("checking...", Style::new().fg(Color::DarkGray))
    } else if fails + warns == 0 {
        Span::styled(format!("all {} checks OK", checks.len()), st_style(St::Ok))
    } else {
        Span::styled(
            format!("{} fail, {} warning  (press 5)", fails, warns),
            st_style(if fails > 0 { St::Fail } else { St::Warn }),
        )
    };
    pow.push(Line::from(vec![
        Span::styled(format!("{:<9}", "Health"), Style::new().fg(ACCENT)),
        health,
    ]));
    f.render_widget(
        Paragraph::new(pow).block(Block::bordered().title(" Power & health ")),
        pow_a,
    );

    // cpu + mem sparklines
    let [cpu_a, mem_a] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(graphs);
    let w = cpu_a.width.saturating_sub(2) as usize;
    f.render_widget(
        Sparkline::default()
            .block(Block::bordered().title(format!(" CPU {:.0}%  (load {:.2}) ", m.cpu, m.load[0])))
            .data(last_n(&m.cpu_hist, w))
            .max(100)
            .style(Style::new().fg(pct_color(m.cpu as f64 / 100.0))),
        cpu_a,
    );
    f.render_widget(
        Sparkline::default()
            .block(Block::bordered().title(format!(
                " Memory {} / {}  pressure {} ",
                hbytes(m.mem_used),
                hbytes(m.mem_total),
                m.pressure_str()
            )))
            .data(last_n(&m.mem_hist, w))
            .max(100)
            .style(Style::new().fg(match m.pressure {
                4 => Color::Red,
                2 => Color::Yellow,
                _ => Color::Magenta,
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
        Paragraph::new(lines).block(Block::bordered().title(" Cores ")),
        core_a,
    );

    let [rx_a, tx_a] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(net_a);
    let nw = net_a.width.saturating_sub(2) as usize;
    f.render_widget(
        Sparkline::default()
            .block(
                Block::new()
                    .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
                    .title(format!(" Net down {}/s ", hbytes(m.rx_rate))),
            )
            .data(last_n(&m.rx_hist, nw))
            .style(Style::new().fg(Color::Green)),
        rx_a,
    );
    f.render_widget(
        Sparkline::default()
            .block(
                Block::new()
                    .borders(Borders::BOTTOM | Borders::LEFT | Borders::RIGHT)
                    .title(format!(" up {}/s ", hbytes(m.tx_rate))),
            )
            .data(last_n(&m.tx_hist, nw))
            .style(Style::new().fg(Color::Blue)),
        tx_a,
    );

    let [d1, d2] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(disk_a);
    let du = m.disk_used_pct();
    f.render_widget(
        Gauge::default()
            .block(Block::bordered().title(" Disk (Data volume) "))
            .gauge_style(Style::new().fg(pct_color(du)))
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
            .block(Block::bordered().title(" Swap "))
            .gauge_style(Style::new().fg(pct_color(sw)))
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
        .header(Row::new(vec!["PID", "CPU%", "MEM", "NAME"]).style(Style::new().fg(ACCENT).bold()))
        .block(Block::bordered().title(" Top processes (3 for all) ")),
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
            .block(Block::bordered().title(" Attention (5 to fix) ")),
        warn_a,
    );
}

// ------------------------------------------------------------------ cleaner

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
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new().fg(Color::DarkGray)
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
        Style::new().fg(ACCENT),
    ));
    f.render_widget(Line::from(spans), subs_a);

    let vis = app.clean_visible();
    let keys: Vec<String> = vis.iter().map(|i| i.path.clone()).collect();
    let browse = app.cv.sub == BROWSE;
    let title = if browse {
        let b = app.cv.stack.last().unwrap();
        let tot: u64 = b
            .items
            .iter()
            .filter(|i| !i.gone())
            .map(|i| i.kb().unwrap_or(0))
            .sum();
        format!(" {}  ({}) ", app.ctx.tilde(&b.path), hsize_kb(Some(tot)))
    } else {
        format!(" {} ", SUBS[app.cv.sub])
    };
    let maxkb = vis
        .iter()
        .map(|i| i.kb().unwrap_or(0))
        .max()
        .unwrap_or(1)
        .max(1);
    let rows: Vec<Row> = vis
        .iter()
        .map(|it| {
            let mark = if it.mode == crate::cleaner::Mode::Manual {
                " - "
            } else if it.selected() {
                "[x]"
            } else {
                "[ ]"
            };
            let info = if browse {
                let n = (10 * it.kb().unwrap_or(0) / maxkb) as usize;
                format!("[{}{}]", "#".repeat(n), " ".repeat(10 - n))
            } else {
                it.get_extra()
            };
            let st = if it.selected() {
                Style::new().bold()
            } else {
                Style::new()
            };
            Row::new(vec![
                Span::raw(mark),
                Span::styled(it.level().as_str(), level_style(it.level())),
                Span::raw(format!("{:>10}", hsize_kb(it.kb()))),
                Span::raw(it.label.clone()),
                Span::styled(info, Style::new().fg(Color::DarkGray)),
            ])
            .style(st)
        })
        .collect();
    app.page = list_a.height.saturating_sub(3) as usize;
    let empty = vis.is_empty();
    let pos = app.clean_pos();
    let cur = pos.sync(&keys);
    let count = format!(" {}/{} ", cur.map(|c| c + 1).unwrap_or(0), keys.len());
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
    .header(
        Row::new(vec!["", "LEVEL", "      SIZE", "ITEM", ""]).style(Style::new().fg(ACCENT).bold()),
    )
    .block(
        Block::bordered()
            .title(title)
            .title_bottom(Line::from(count).alignment(Alignment::Right)),
    )
    .row_highlight_style(highlight());
    f.render_stateful_widget(table, list_a, &mut pos.state);
    if empty {
        let msg = if !app.scanner.is_done() {
            "(scanning...)"
        } else {
            "(nothing here - try f to change the filter)"
        };
        f.render_widget(
            Paragraph::new(msg).style(Style::new().fg(Color::DarkGray)),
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
            Style::new().fg(Color::DarkGray),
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
            Span::styled(sort, Style::new().fg(ACCENT).bold()),
            Span::raw("   filter: "),
            Span::styled(
                if filter.is_empty() {
                    "(none, press /)".to_string()
                } else {
                    filter
                },
                Style::new().fg(Color::Yellow),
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
                Style::new().fg(Color::Red)
            } else if p.cpu >= 25.0 {
                Style::new().fg(Color::Yellow)
            } else {
                Style::new()
            };
            let mem_style = if p.mem * 10 >= total_mem {
                Style::new().fg(Color::Red)
            } else if p.mem * 33 >= total_mem {
                Style::new().fg(Color::Yellow)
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
                Span::styled(p.cmd.clone(), Style::new().fg(Color::DarkGray)),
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
        .style(Style::new().fg(ACCENT).bold()),
    )
    .block(Block::bordered())
    .row_highlight_style(highlight());
    f.render_stateful_widget(table, list_a, &mut app.pv.pos.state);
    let det = cur
        .map(|i| {
            let p = &vis[i];
            vec![
                Line::from(Span::styled(
                    (if p.exe.is_empty() { &p.cmd } else { &p.exe }).to_string(),
                    Style::new().fg(Color::DarkGray),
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

fn draw_start(f: &mut Frame, app: &mut App, area: Rect) {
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
        Line::from(vec![
            Span::raw(format!(" {} launch agents/daemons   filter: ", all.len())),
            Span::styled(START_FILTERS[app.sv.filter], Style::new().fg(ACCENT).bold()),
            Span::raw(format!("   orphaned: {}", orphans)),
            Span::styled(
                if loading { "   scanning..." } else { "" },
                Style::new().fg(ACCENT),
            ),
        ]),
        bar_a,
    );
    let keys: Vec<String> = vis.iter().map(|i| i.plist.clone()).collect();
    let cur = app.sv.pos.sync(&keys);
    app.page = list_a.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = vis
        .iter()
        .map(|it| {
            let st = match it.status() {
                "running" => Style::new().fg(Color::Green),
                "disabled" => Style::new().fg(Color::DarkGray),
                _ => Style::new(),
            };
            let mut flags = Vec::new();
            if it.managed {
                flags.push(Span::styled(
                    "MANAGED ",
                    Style::new().fg(Color::Magenta).bold(),
                ));
            }
            if it.orphaned() {
                flags.push(Span::styled("ORPHAN ", Style::new().fg(Color::Red).bold()));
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
                    Style::new().fg(Color::DarkGray),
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
    .header(
        Row::new(vec!["STATUS", "SCOPE", "LABEL", "FLAGS", "PROGRAM"])
            .style(Style::new().fg(ACCENT).bold()),
    )
    .block(Block::bordered())
    .row_highlight_style(highlight());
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
                Line::from(Span::styled(format!("Plist: {}", app.ctx.tilde(&it.plist)), Style::new().fg(Color::DarkGray))),
                Line::from(format!("Program: {}", if it.program.is_empty() { "?" } else { &it.program })),
                Line::from(action),
            ]
        })
        .unwrap_or_else(|| vec![Line::from(if loading { "Scanning launchd..." } else { "" })]);
    f.render_widget(Paragraph::new(det), det_a);
}

// ------------------------------------------------------------------ maintenance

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
    for (i, s) in ["Health checks", "Tasks"].iter().enumerate() {
        let st = if i == app.mv.sub {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new().fg(Color::DarkGray)
        };
        spans.push(Span::styled(format!(" {} ", s), st));
        spans.push(Span::raw(" "));
    }
    if running {
        spans.push(Span::styled("  running checks...", Style::new().fg(ACCENT)));
    }
    f.render_widget(Line::from(spans), subs_a);
    app.page = list_a.height.saturating_sub(3) as usize;

    if app.mv.sub == 0 {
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
                    Span::styled(fix, Style::new().fg(ACCENT)),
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
        .header(Row::new(vec!["", "CHECK", "RESULT", ""]).style(Style::new().fg(ACCENT).bold()))
        .block(Block::bordered())
        .row_highlight_style(highlight());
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
                    Line::from(Span::styled(fix, Style::new().fg(ACCENT))),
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
                        Style::new().fg(Color::Yellow),
                    ),
                    Span::styled(
                        t.name,
                        if avail {
                            Style::new()
                        } else {
                            Style::new().fg(Color::DarkGray)
                        },
                    ),
                    Span::styled(
                        if avail {
                            t.desc.to_string()
                        } else {
                            "(not installed)".into()
                        },
                        Style::new().fg(Color::DarkGray),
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
        .header(Row::new(vec!["", "TASK", "WHAT IT DOES"]).style(Style::new().fg(ACCENT).bold()))
        .block(Block::bordered())
        .row_highlight_style(highlight());
        f.render_stateful_widget(table, list_a, &mut app.mv.pos_t.state);
        let det: Vec<Line> = cur
            .map(|i| {
                let t = &app.mv.tasks[i];
                let mut v = vec![Line::from(t.desc)];
                for c in t.cmds.iter().take(3) {
                    v.push(Line::from(Span::styled(
                        format!("  $ {}", c.display()),
                        Style::new().fg(Color::DarkGray),
                    )));
                }
                v
            })
            .unwrap_or_default();
        f.render_widget(Paragraph::new(det), det_a);
    }
}
