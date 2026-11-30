//! btop-style renderer. Layout: a header strip, then a grid of bordered tiles
//! (machine · load · earnings · rate graph), then the job feed.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Sparkline, Table};
use ratatui::Frame;
use ratatui::Terminal;

use crate::db::Ledger;
use crate::{now_hms, App};

// btop-ish palette
const ACCENT: Color = Color::Rgb(0x5f, 0xd7, 0xaf);
const ACCENT2: Color = Color::Rgb(0x8f, 0xbf, 0xff);
const DIM: Color = Color::Rgb(0x6c, 0x7a, 0x88);
const WARN: Color = Color::Rgb(0xff, 0xc1, 0x66);
const HOT: Color = Color::Rgb(0xff, 0x6b, 0x6b);
const OK: Color = Color::Rgb(0x7e, 0xe7, 0x8b);

pub fn run(
    mut app: App,
    rx: Receiver<crate::Msg>,
    ledger: Option<Ledger>,
    db_path: PathBuf,
) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let res = loop_ui(&mut terminal, &mut app, &rx, &ledger);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    if res.is_err() {
        eprintln!("dashboard error: {:?} (ledger: {})", res, db_path.display());
    }
    res
}

fn loop_ui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: &Receiver<crate::Msg>,
    ledger: &Option<Ledger>,
) -> io::Result<()> {
    let mut last_draw = Instant::now();
    let mut flash_until: Option<Instant> = None;
    let mut prev_today = app.today_usd;
    let mut show_help = false;
    let mut last_api_set: Option<Instant> = None;

    loop {
        // Fold worker messages in; drain() merges any earnings page into the
        // ledger and recomputes the windows.
        let changed = crate::drain(app, rx, ledger);
        if changed {
            if app.today_usd > prev_today + 1e-9 {
                flash_until = Some(Instant::now() + Duration::from_millis(900));
            }
            prev_today = app.today_usd.max(prev_today);
            last_api_set = Some(Instant::now());
        }

        let flash = flash_until.is_some_and(|t| Instant::now() < t);

        if last_draw.elapsed() >= Duration::from_millis(250) {
            terminal.draw(|f| draw(f, app, flash, show_help))?;
            last_draw = Instant::now();
        }

        if event::poll(Duration::from_millis(120))? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                match (k.code, k.modifiers) {
                    (KeyCode::Char('q'), _) | (KeyCode::Esc, _) => return Ok(()),
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => return Ok(()),
                    (KeyCode::Char('r'), _) => {
                        // force an API refresh on the next worker tick
                        let _ = last_api_set.take();
                    }
                    (KeyCode::Char('?'), _) | (KeyCode::Char('h'), _) => show_help = !show_help,
                    _ => {}
                }
            }
        }
    }
}

fn draw(f: &mut Frame, app: &App, flash: bool, show_help: bool) {
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header strip
            Constraint::Length(9), // top tiles
            Constraint::Length(7), // rate graph
            Constraint::Min(6),    // job feed
            Constraint::Length(1), // footer
        ])
        .split(area);

    draw_header(f, rows[0], app, flash);
    draw_tiles(f, rows[1], app);
    draw_graph(f, rows[2], app);
    draw_feed(f, rows[3], app, flash);
    draw_footer(f, rows[4], app, show_help);
}

fn draw_header(f: &mut Frame, area: Rect, app: &App, flash: bool) {
    if area.height == 0 {
        return;
    }
    let width = area.width as usize;
    let dot = if app.coordinator_online { "●" } else { "○" };
    let dot_style = if app.coordinator_online {
        Style::default().fg(OK)
    } else {
        Style::default().fg(HOT)
    };
    let earn_style = if flash {
        Style::default()
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    };

    // Build from highest to lowest priority so a narrow terminal drops the last
    // items instead of clipping the money in half.
    let mut spans = vec![
        Span::styled(
            " darkbloom ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT2)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(dot, dot_style),
        Span::styled(
            format!(
                " {} ",
                if app.coordinator_online {
                    "online"
                } else {
                    "offline"
                }
            ),
            Style::default().fg(DIM),
        ),
        Span::styled("│ ", Style::default().fg(DIM)),
        if app.inference_active {
            Span::styled(
                "▸ serving",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("▸ idle", Style::default().fg(DIM))
        },
    ];

    if width >= 92 {
        spans.push(Span::styled(" │ ", Style::default().fg(DIM)));
        spans.push(Span::styled(
            shorten(&app.current_model, 30),
            Style::default().fg(Color::White),
        ));
    }
    if let Some(t) = app.temps.iter().cloned().reduce(f64::max) {
        let style = if t >= 85.0 {
            Style::default().fg(HOT).add_modifier(Modifier::BOLD)
        } else if t >= 75.0 {
            Style::default().fg(WARN)
        } else {
            Style::default().fg(OK)
        };
        spans.push(Span::styled("  gpu ", Style::default().fg(DIM)));
        spans.push(Span::styled(format!("{t:.0}°C"), style));
    }
    spans.push(Span::styled(
        format!("  bal ${:.2}", app.balance_usd),
        Style::default().fg(Color::Gray),
    ));
    spans.push(Span::styled(
        format!("  today ${:.4}", app.today_usd),
        earn_style,
    ));
    if width >= 140 {
        spans.push(Span::styled("   up ", Style::default().fg(DIM)));
        spans.push(Span::styled(
            &app.daemon_up,
            Style::default().fg(Color::Gray),
        ));
        spans.push(Span::styled("  v", Style::default().fg(DIM)));
        spans.push(Span::styled(&app.version, Style::default().fg(DIM)));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn tile(title: &str, extra: Option<String>) -> Block<'_> {
    let mut b = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(ACCENT2).add_modifier(Modifier::BOLD),
        ));
    if let Some(e) = extra {
        b = b.title_top(
            Line::from(Span::styled(format!(" {e} "), Style::default().fg(DIM))).right_aligned(),
        );
    }
    b
}

fn draw_tiles(f: &mut Frame, area: Rect, app: &App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(26),
            Constraint::Percentage(26),
            Constraint::Percentage(24),
            Constraint::Percentage(24),
        ])
        .split(area);

    // ── machine ──
    let chip = parse_chip(&app.hardware);
    let mut machine = vec![
        kv("chip", &chip),
        kv("memory", &format!("{:.0} GB", app.total_memory_gb)),
        kv("warm", &format!("{} models", app.warm_models.len())),
    ];
    if !app.warm_models.is_empty() {
        machine.push(Line::from(Span::styled(
            format!("  {}", shorten_list(&app.warm_models, 44)),
            Style::default().fg(DIM),
        )));
    }
    f.render_widget(
        Paragraph::new(machine).block(tile("MACHINE", None)),
        cols[0],
    );

    // ── memory load ──
    let frac = if app.total_memory_gb > 0.0 {
        (app.active_gb + app.cache_gb) / app.total_memory_gb
    } else {
        0.0
    };
    let bar = gauge(frac, cols[1].width.saturating_sub(4) as usize);
    let bar_style = if frac > 0.85 {
        Style::default().fg(HOT)
    } else if frac > 0.65 {
        Style::default().fg(WARN)
    } else {
        Style::default().fg(ACCENT)
    };
    let load = vec![
        Line::from(vec![
            Span::styled("load  ", Style::default().fg(DIM)),
            Span::styled(
                format!("{:.1}", app.load_usable_gb),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" GB usable", Style::default().fg(DIM)),
        ]),
        Line::from(Span::styled(bar, bar_style)),
        kv("active", &format!("{:.1} GB", app.active_gb)),
        kv("cache", &format!("{:.1} GB", app.cache_gb)),
        kv("headroom", &format!("{:.1} GB", app.load_headroom_gb)),
        kv("free", &format!("{:.1} GB", app.free_for_load_gb)),
    ];
    f.render_widget(Paragraph::new(load).block(tile("MEMORY", None)), cols[1]);

    // ── traffic ──
    let traffic = vec![
        kv("requests", &fmt_u(app.requests_served)),
        kv("out tok", &fmt_u(app.tokens_generated)),
        kv("in tok", &fmt_u(app.tokens_processed)),
        kv("cached", &fmt_u(app.cached_input_tokens)),
        kv("reasoning", &fmt_u(app.reasoning_tokens)),
    ];
    f.render_widget(
        Paragraph::new(traffic).block(tile(
            "TRAFFIC",
            if cols[2].width > 30 {
                Some("since start".into())
            } else {
                None
            },
        )),
        cols[2],
    );

    // ── earnings ──
    let earn = vec![
        Line::from(vec![
            Span::styled("today ", Style::default().fg(DIM)),
            Span::styled(
                format!("${:.4}", app.today_usd),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
        ]),
        kv("7 days", &format!("${:.3}", app.week_usd)),
        kv("30 days", &format!("${:.3}", app.month_usd)),
        kv(
            "ledger",
            &format!(
                "${:.3} / {} jobs",
                app.lifetime_local_usd,
                fmt_u(app.jobs_local)
            ),
        ),
        kv("all-time", &format!("${:.2}", app.total_usd)),
        kv("balance", &format!("${:.2}", app.balance_usd)),
    ];
    f.render_widget(
        Paragraph::new(earn).block(tile(
            "EARNINGS",
            if cols[3].width > 34 {
                Some(format!("{} rows", fmt_u(app.ledger_rows)))
            } else {
                None
            },
        )),
        cols[3],
    );
}

fn draw_graph(f: &mut Frame, area: Rect, app: &App) {
    let data: Vec<u64> = app
        .rate_history
        .iter()
        .map(|v| (v * 1_000_000.0) as u64) // micro-usd; keeps cents visible
        .collect();
    let peak = data.iter().copied().max().unwrap_or(0) as f64 / 1_000_000.0;
    let title = format!(
        " RATE — usd/hour · 30 min buckets · last 12h ( peak ${peak:.3}/h · now ${:.3}/h ) ",
        app.rate_per_hour
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .title(Span::styled(
            title,
            Style::default().fg(ACCENT2).add_modifier(Modifier::BOLD),
        ));
    let spark = Sparkline::default()
        .block(block)
        .data(&data)
        .style(Style::default().fg(ACCENT));
    f.render_widget(spark, area);
}

fn draw_feed(f: &mut Frame, area: Rect, app: &App, flash: bool) {
    let header = Row::new(vec![
        Cell::from("time"),
        Cell::from("model"),
        Cell::from("tok in"),
        Cell::from("tok out"),
        Cell::from("usd"),
        Cell::from("kind"),
    ])
    .style(Style::default().fg(ACCENT2).add_modifier(Modifier::BOLD));

    let rows: Vec<Row> = app
        .jobs
        .iter()
        .take(area.height.saturating_sub(3) as usize)
        .enumerate()
        .map(|(i, j)| {
            let t = local_hms(&j.created);
            let style = if i == 0 && flash {
                Style::default().fg(Color::Black).bg(ACCENT)
            } else if i % 2 == 0 {
                Style::default().fg(Color::Gray)
            } else {
                Style::default().fg(DIM)
            };
            Row::new(vec![
                Cell::from(t),
                Cell::from(shorten(&j.model, 26)),
                Cell::from(fmt_u(j.prompt)),
                Cell::from(fmt_u(j.completion)),
                Cell::from(if j.usd > 0.0 {
                    format!("{:.5}", j.usd)
                } else {
                    "—".into()
                }),
                Cell::from(j.kind.clone()),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(9),
            Constraint::Min(20),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(11),
            Constraint::Length(10),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(DIM))
            .title(Span::styled(
                " JOB FEED ",
                Style::default().fg(ACCENT2).add_modifier(Modifier::BOLD),
            ))
            .title_top(
                Line::from(Span::styled(
                    format!(" {} jobs  ", fmt_u(app.jobs_local)),
                    Style::default().fg(DIM),
                ))
                .right_aligned(),
            ),
    );
    f.render_widget(table, area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App, show_help: bool) {
    if area.height == 0 {
        return;
    }
    let msg = if let Some(e) = &app.last_error {
        Line::from(vec![
            Span::styled(" api: ", Style::default().fg(HOT)),
            Span::styled(shorten(e, 40), Style::default().fg(HOT)),
        ])
    } else if show_help {
        Line::from(Span::styled(
            " q quit   ? help ",
            Style::default().fg(ACCENT),
        ))
    } else {
        let stale = app.last_refresh.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        let mut spans = vec![
            Span::styled(" updated ", Style::default().fg(DIM)),
            Span::styled(now_hms(), Style::default().fg(Color::Gray)),
            Span::styled(format!(" ({stale}s) "), Style::default().fg(DIM)),
            Span::styled("│ ", Style::default().fg(DIM)),
        ];
        // Posture prose from `darkbloom status`, budgeted to whatever fits.
        let room = area.width as usize;
        let mut used = 34usize;
        for line in app.status_hint.iter() {
            let piece = format!("{line}  ");
            if used + piece.chars().count() > room {
                break;
            }
            used += piece.chars().count();
            spans.push(Span::styled(piece, Style::default().fg(DIM)));
        }
        if room > used + 22 {
            spans.push(Span::styled("│ q quit  ? help ", Style::default().fg(DIM)));
        }
        Line::from(spans)
    };
    f.render_widget(Paragraph::new(msg), area);
}

// ───────────────────────── helpers ─────────────────────────

/// The API and provider log both stamp UTC (`...Z`); the operator reads a
/// local clock, so convert rather than leaving a 5-hour discrepancy in the feed.
fn local_hms(utc: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(utc) {
        Ok(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%H:%M:%S")
            .to_string(),
        Err(_) => utc
            .split('T')
            .nth(1)
            .map(|s| s.chars().take(8).collect())
            .unwrap_or_else(|| utc.chars().take(8).collect()),
    }
}

/// `darkbloom status` prints e.g. "Apple M2 Ultra, 192 GB RAM, 60 GPU cores";
/// the tile only has room for the chip name.
fn parse_chip(hardware: &str) -> String {
    if hardware.is_empty() {
        return "—".into();
    }
    hardware
        .split(',')
        .next()
        .unwrap_or(hardware)
        .trim()
        .to_string()
}

fn kv(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{:>9} ", k), Style::default().fg(DIM)),
        Span::styled(v.to_string(), Style::default().fg(Color::Gray)),
    ])
}

fn gauge(frac: f64, width: usize) -> String {
    let width = width.max(4);
    let filled = ((frac.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    let mut s = String::new();
    for i in 0..width {
        s.push(if i < filled { '█' } else { '·' });
    }
    s
}

fn fmt_u(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn shorten_list(items: &[String], max: usize) -> String {
    shorten(&items.join(", "), max)
}
