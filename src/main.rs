//! darkbloom-tui — a btop-style terminal dashboard for a Darkbloom inference provider.
//!
//! Data sources (all local, no browser):
//!   * `~/.darkbloom/daemon-state.json`  — live capacity, models, request counters
//!   * `~/.darkbloom/provider.log`       — provider log tail (job feed)
//!   * `GET 127.0.0.1:8000/metrics`      — Prometheus counters (local API key)
//!   * `darkbloom fan status`            — GPU temperatures (experimental fan control)
//!   * `darkbloom status`                — parsed on a slow cadence for posture text
//!   * `GET api.darkbloom.dev/v1/provider/account-earnings` — earnings history
//!
//! The earnings endpoint accepts `limit` up to 1000 and ignores cursor
//! parameters (offset / before_id / page all return the same newest page), so
//! the newest 1000 jobs are re-fetched on an interval and merged into SQLite by
//! job id. The ledger keeps everything ever seen, which is what makes local
//! windows (today / 7d / 30d) accurate even though the API only serves recent
//! history.

mod db;
mod sources;
mod ui;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;

/// Everything the renderer needs. Replaced field-by-field on each update.
pub struct App {
    // machine / daemon
    pub version: String,
    pub serving: String,
    pub coordinator_online: bool,
    pub inference_active: bool,
    pub daemon_up: String,
    pub current_model: String,
    pub warm_models: Vec<String>,
    /// "Apple M2 Ultra, 192 GB RAM, 60 GPU cores" — from `darkbloom status`,
    /// so the dashboard is correct on any Mac rather than assuming one.
    pub hardware: String,
    // capacity
    pub load_usable_gb: f64,
    pub load_headroom_gb: f64,
    pub free_for_load_gb: f64,
    pub total_memory_gb: f64,
    pub active_gb: f64,
    pub cache_gb: f64,
    // traffic
    pub requests_served: u64,
    pub tokens_generated: u64,
    pub tokens_processed: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
    // thermo
    pub temps: Vec<f64>,
    pub fans: Vec<(f64, f64)>,
    // earnings
    pub balance_usd: f64,
    pub total_usd: f64,
    pub today_usd: f64,
    pub week_usd: f64,
    pub month_usd: f64,
    pub lifetime_local_usd: f64,
    pub jobs_local: u64,
    pub rate_per_hour: f64,
    pub rate_history: Vec<f64>,
    // job feed
    pub jobs: Vec<sources::Job>,
    // bookkeeping
    pub api_age: Option<u64>,
    pub ledger_rows: u64,
    pub last_error: Option<String>,
    pub last_refresh: Option<Instant>,
    pub status_hint: Vec<String>,
}

impl Default for App {
    fn default() -> Self {
        App {
            version: String::new(),
            serving: "—".into(),
            coordinator_online: false,
            inference_active: false,
            daemon_up: "—".into(),
            current_model: "—".into(),
            warm_models: vec![],
            hardware: String::new(),
            load_usable_gb: 0.0,
            load_headroom_gb: 0.0,
            free_for_load_gb: 0.0,
            total_memory_gb: 0.0,
            active_gb: 0.0,
            cache_gb: 0.0,
            requests_served: 0,
            tokens_generated: 0,
            tokens_processed: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            temps: vec![],
            fans: vec![],
            balance_usd: 0.0,
            total_usd: 0.0,
            today_usd: 0.0,
            week_usd: 0.0,
            month_usd: 0.0,
            lifetime_local_usd: 0.0,
            jobs_local: 0,
            rate_per_hour: 0.0,
            rate_history: vec![],
            jobs: vec![],
            api_age: None,
            ledger_rows: 0,
            last_error: None,
            last_refresh: None,
            status_hint: vec![],
        }
    }
}

pub enum Msg {
    State(Box<sources::Snapshot>),
    Api(Result<db::ApiSummary, String>),
    StatusLines(Vec<String>),
}

fn main() -> std::io::Result<()> {
    let db_path = ledger_path();
    let ledger = match db::Ledger::open(&db_path) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("darkbloom-tui: ledger unavailable ({e}); running without history");
            None
        }
    };

    let (tx, rx) = mpsc::channel::<Msg>();
    {
        let tx = tx.clone();
        thread::spawn(move || worker(tx));
    }

    ui::run(App::default(), rx, ledger, db_path)
}

fn worker(tx: Sender<Msg>) {
    let mut last_api: Option<Instant> = None;
    let mut last_status: Option<Instant> = None;
    let mut api_every = Duration::from_secs(45);
    loop {
        // fast sources — every second
        let _ = tx.send(Msg::State(Box::new(sources::snapshot())));

        // earnings API — backs off if the endpoint throttles us
        if last_api.map_or(true, |t| t.elapsed() >= api_every) {
            last_api = Some(Instant::now());
            match sources::fetch_earnings() {
                Ok(summary) => {
                    api_every = Duration::from_secs(45);
                    let _ = tx.send(Msg::Api(Ok(summary)));
                }
                Err(e) => {
                    api_every = (api_every * 2).min(Duration::from_secs(600));
                    let _ = tx.send(Msg::Api(Err(e)));
                }
            }
        }

        // posture text — the CLI takes ~2s, so only every couple of minutes
        if last_status.map_or(true, |t| t.elapsed() >= Duration::from_secs(120)) {
            last_status = Some(Instant::now());
            if let Some(lines) = sources::status_lines() {
                let _ = tx.send(Msg::StatusLines(lines));
            }
        }

        thread::sleep(Duration::from_millis(1000));
    }
}

pub fn ledger_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/share/darkbloom-tui/ledger.sqlite")
}

/// Apply a fresh snapshot to the app state.
pub fn apply_state(app: &mut App, s: sources::Snapshot) {
    app.version = s.version;
    app.serving = s.serving;
    app.coordinator_online = s.coordinator_online;
    app.inference_active = s.inference_active;
    app.daemon_up = s.daemon_up;
    app.current_model = s.current_model;
    app.warm_models = s.warm_models;
    app.load_usable_gb = s.load_usable_gb;
    app.load_headroom_gb = s.load_headroom_gb;
    app.free_for_load_gb = s.free_for_load_gb;
    app.total_memory_gb = s.total_memory_gb;
    app.active_gb = s.active_gb;
    app.cache_gb = s.cache_gb;
    app.requests_served = s.requests_served;
    app.tokens_generated = s.tokens_generated;
    app.tokens_processed = s.tokens_processed;
    app.cached_input_tokens = s.cached_input_tokens;
    app.reasoning_tokens = s.reasoning_tokens;
    app.temps = s.temps;
    app.fans = s.fans;
    app.jobs = s.recent_jobs;
    app.last_refresh = Some(Instant::now());
}

/// Drain the worker channel into app state. Returns true when anything
/// changed. Any earnings page is merged into the ledger right here, so a single
/// connection owns every write and the windows recompute against fresh data.
pub fn drain(app: &mut App, rx: &Receiver<Msg>, ledger: &Option<db::Ledger>) -> bool {
    let mut changed = false;
    while let Ok(msg) = rx.try_recv() {
        changed = true;
        match msg {
            Msg::State(s) => apply_state(app, *s),
            Msg::Api(Ok(sum)) => {
                if let Some(l) = ledger {
                    let page = sources::page();
                    if !page.is_empty() {
                        let _ = l.merge(&page);
                        // Paid rows outrank the log fallback for the feed.
                        if let Ok(rows) = l.recent(12) {
                            app.jobs = sources::jobs_from_rows(&rows);
                        }
                    }
                }
                apply_api_ok(app, sum, ledger);
            }
            Msg::Api(Err(e)) => app.last_error = Some(e),
            Msg::StatusLines(lines) => {
                let mut rest = Vec::with_capacity(lines.len());
                for l in lines {
                    match l.strip_prefix("Hardware: ") {
                        Some(hw) => app.hardware = hw.to_string(),
                        None => rest.push(l),
                    }
                }
                app.status_hint = rest;
            }
        }
    }
    changed
}

fn apply_api_ok(app: &mut App, sum: db::ApiSummary, ledger: &Option<db::Ledger>) {
    app.api_age = Some(0);
    app.balance_usd = sum.balance_usd;
    app.total_usd = sum.total_usd;
    app.last_error = None;
    if let Some(l) = ledger {
        if let Ok(w) = l.windows() {
            app.today_usd = w.today_usd;
            app.week_usd = w.week_usd;
            app.month_usd = w.month_usd;
            app.lifetime_local_usd = w.lifetime_usd;
            app.jobs_local = w.jobs;
            app.ledger_rows = w.rows;
            app.rate_per_hour = w.last_hour_usd;
            app.rate_history = w.hourly_last_24h;
        }
    }
}

pub fn now_hms() -> String {
    Local::now().format("%H:%M:%S").to_string()
}
