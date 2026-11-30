//! Data collection. Every function here is best-effort: a provider that is
//! stopped, a macOS that hides a sensor, or a throttled API degrades one tile
//! rather than the dashboard.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::db::{ApiSummary, JobRow};

#[derive(Clone, Debug)]
pub struct Job {
    pub created: String,
    pub model: String,
    pub usd: f64,
    pub prompt: u64,
    pub completion: u64,
    pub kind: String,
}

pub struct Snapshot {
    pub version: String,
    pub serving: String,
    pub coordinator_online: bool,
    pub inference_active: bool,
    pub daemon_up: String,
    pub current_model: String,
    pub warm_models: Vec<String>,
    pub load_usable_gb: f64,
    pub load_headroom_gb: f64,
    pub free_for_load_gb: f64,
    pub total_memory_gb: f64,
    pub active_gb: f64,
    pub cache_gb: f64,
    pub requests_served: u64,
    pub tokens_generated: u64,
    pub tokens_processed: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
    pub temps: Vec<f64>,
    pub fans: Vec<(f64, f64)>,
    pub recent_jobs: Vec<Job>,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

// ───────────────────────── provider state ─────────────────────────

#[derive(Deserialize, Default)]
struct StateFile {
    #[serde(default)]
    version: String,
    #[serde(default)]
    inference_active: bool,
    #[serde(default)]
    current_model: String,
    #[serde(default)]
    started_at: f64,
    #[serde(default)]
    trust: Trust,
    #[serde(default)]
    capacity: Capacity,
    #[serde(default)]
    stats: Stats,
    #[serde(default)]
    warm_models: Vec<String>,
    #[serde(default)]
    lifecycle: Lifecycle,
}

#[derive(Deserialize, Default)]
struct Trust {
    #[serde(default)]
    status: String,
}

#[derive(Deserialize, Default)]
struct Capacity {
    #[serde(default)]
    load_usable_gb: f64,
    #[serde(default)]
    load_headroom_gb: f64,
    #[serde(default)]
    free_for_load_gb: f64,
    #[serde(default)]
    total_memory_gb: f64,
    #[serde(default)]
    gpu_memory_active_gb: f64,
    #[serde(default)]
    gpu_memory_cache_gb: f64,
}

#[derive(Deserialize, Default)]
struct Stats {
    #[serde(default)]
    requests_served: u64,
    #[serde(default)]
    tokens_generated: u64,
    #[serde(default)]
    prompt_tokens_processed: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Deserialize, Default)]
struct Lifecycle {
    #[serde(default)]
    outcome: String,
}

fn read_state() -> StateFile {
    let p = home().join(".darkbloom/daemon-state.json");
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<StateFile>(&s).ok())
        .unwrap_or_default()
}

fn daemon_up(started_at: f64) -> String {
    if started_at <= 0.0 {
        return "—".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let secs = (now - started_at).max(0.0) as u64;
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{d}d {h:02}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

// ───────────────────────── temperatures ─────────────────────────

/// `darkbloom fan status` is a ~60 ms exec and prints the only temperature
/// telemetry the provider exposes (`GPU sensors: Tg0f=69.3 C, ...`). It is run
/// on a slower cadence than the 1 s tick to keep the dashboard quiet.
/// (sampled_at, gpu temps, (actual, target) fan rpm)
type FanSample = (Instant, Vec<f64>, Vec<(f64, f64)>);
static TEMP_CACHE: Mutex<Option<FanSample>> = Mutex::new(None);

fn temps_and_fans() -> (Vec<f64>, Vec<(f64, f64)>) {
    if let Ok(mut guard) = TEMP_CACHE.lock() {
        if let Some((at, temps, fans)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(15) {
                return (temps.clone(), fans.clone());
            }
        }
        let (temps, fans) = read_fan_status();
        *guard = Some((Instant::now(), temps.clone(), fans.clone()));
        return (temps, fans);
    }
    (vec![], vec![])
}

fn read_fan_status() -> (Vec<f64>, Vec<(f64, f64)>) {
    let bin = home().join(".darkbloom/bin/darkbloom");
    let out = Command::new(bin)
        .arg("fan")
        .arg("status")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok());
    let mut temps = Vec::new();
    let mut fans = Vec::new();
    let Some(text) = out else {
        return (temps, fans);
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(sensors) = line.strip_prefix("GPU sensors:") {
            for chunk in sensors.split(',') {
                if let Some((_, v)) = chunk.trim().split_once('=') {
                    let v = v.trim().trim_end_matches(" C").trim_end_matches('C');
                    if let Ok(f) = v.trim().trim_end_matches('C').parse::<f64>() {
                        temps.push(f);
                    }
                }
            }
        } else if line.starts_with("Fan ") {
            // "Fan 0: actual 1684, target 1695, range 1000-3500, auto"
            let (actual, target) = (parse_after(line, "actual "), parse_after(line, "target "));
            if let (Some(a), Some(t)) = (actual, target) {
                fans.push((a, t));
            }
        }
    }
    (temps, fans)
}

fn parse_after(line: &str, key: &str) -> Option<f64> {
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

// ───────────────────────── earnings API ─────────────────────────

#[derive(Deserialize)]
struct RawEarning {
    #[serde(default)]
    id: i64,
    /// Present on the wire; the ledger keys on `id`, so this is display-only.
    #[serde(default, rename = "job_id")]
    #[allow(dead_code)]
    job_id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    amount_micro_usd: i64,
    #[serde(default)]
    prompt_tokens: i64,
    #[serde(default)]
    completion_tokens: i64,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    kind: String,
}

#[derive(Deserialize)]
struct RawEarnings {
    #[serde(default)]
    available_balance_micro_usd: i64,
    #[serde(default)]
    total_micro_usd: i64,
    #[serde(default)]
    count: i64,
    #[serde(default)]
    earnings: Vec<RawEarning>,
}

/// Fetch the newest page and normalise it. The ledger merge happens in the UI
/// thread so a single connection owns all writes.
pub fn fetch_earnings() -> Result<ApiSummary, String> {
    let token = std::fs::read_to_string(home().join(".darkbloom/auth_token"))
        .map_err(|e| format!("auth_token: {e}"))?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err("auth_token empty".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(8))
        .build();
    let resp = agent
        .get("https://api.darkbloom.dev/v1/provider/account-earnings?limit=1000")
        .set("Authorization", &format!("Bearer {token}"))
        .call();
    let body = match resp {
        Ok(r) => r.into_string().map_err(|e| format!("read: {e}"))?,
        Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP {code}")),
        Err(e) => return Err(format!("net: {e}")),
    };
    let raw: RawEarnings = serde_json::from_str(&body).map_err(|e| format!("json: {e}"))?;
    let _ = LAST_PAGE.lock().map(|mut g| {
        *g = Some(
            raw.earnings
                .iter()
                .map(|e| JobRow {
                    id: e.id,
                    created_at: e.created_at.clone(),
                    model: e.model.clone(),
                    usd: e.amount_micro_usd as f64 / 1_000_000.0,
                    prompt: e.prompt_tokens.max(0) as u64,
                    completion: e.completion_tokens.max(0) as u64,
                    kind: e.kind.clone(),
                })
                .collect(),
        )
    });
    Ok(ApiSummary {
        balance_usd: raw.available_balance_micro_usd as f64 / 1_000_000.0,
        total_usd: raw.total_micro_usd as f64 / 1_000_000.0,
        lifetime_api_usd: raw.total_micro_usd as f64 / 1_000_000.0,
        jobs_api: raw.count.max(0) as u64,
    })
}

static LAST_PAGE: Mutex<Option<Vec<JobRow>>> = Mutex::new(None);

/// The last fetched page. Not consumed: merges are idempotent (keyed by job
/// id), so re-merging on each refresh is free and the feed never loses the
/// newest rows to a race with the ledger writer.
pub fn page() -> Vec<JobRow> {
    LAST_PAGE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default()
}

/// Convert ledger rows into feed entries.
pub fn jobs_from_rows(rows: &[JobRow]) -> Vec<Job> {
    rows.iter()
        .map(|r| Job {
            created: r.created_at.clone(),
            model: r.model.clone(),
            usd: r.usd,
            prompt: r.prompt,
            completion: r.completion,
            kind: r.kind.clone(),
        })
        .collect()
}

// ───────────────────────── provider log ─────────────────────────

/// Tail the provider log without re-reading it. Tracks (path, inode-ish size,
/// offset) and yields complete lines only, so a partially written final line is
/// picked up on the next tick instead of being rendered truncated.
struct LogTail {
    offset: u64,
    buf: String,
}

static TAIL: Mutex<Option<LogTail>> = Mutex::new(None);

fn log_tail(max_lines: usize) -> Vec<String> {
    let path = home().join(".darkbloom/provider.log");
    let mut guard = match TAIL.lock() {
        Ok(g) => g,
        Err(_) => return vec![],
    };
    let state = guard.get_or_insert(LogTail {
        offset: 0,
        buf: String::new(),
    });

    let Ok(meta) = std::fs::metadata(&path) else {
        return vec![];
    };
    let len = meta.len();
    if len < state.offset {
        // log rotated or truncated
        state.offset = 0;
        state.buf.clear();
    }
    if len == state.offset {
        return vec![];
    }
    let Ok(mut f) = std::fs::File::open(&path) else {
        return vec![];
    };
    if f.seek(SeekFrom::Start(state.offset)).is_err() {
        return vec![];
    }
    // Cap a single read so a burst cannot stall the 1 s tick.
    let want = (len - state.offset).min(256 * 1024) as usize;
    let mut chunk = vec![0u8; want];
    let read = f.read(&mut chunk).unwrap_or(0);
    if read == 0 {
        return vec![];
    }
    state.offset += read as u64;
    state.buf.push_str(&String::from_utf8_lossy(&chunk[..read]));

    let mut lines: Vec<String> = state.buf.split('\n').map(|s| s.to_string()).collect();
    // Last element is either empty (line ended with \n) or a partial line.
    let tail = lines.pop().unwrap_or_default();
    state.buf = tail;
    if lines.len() > max_lines {
        lines.drain(0..lines.len() - max_lines);
    }
    lines
}

// ───────────────────────── `darkbloom status` ─────────────────────────

/// The CLI's `status` is the only source for a few prose posture facts (serving
/// mode, autopilot, slot posture). It costs ~2 s, so it runs every couple of
/// minutes and only its informative lines are kept.
pub fn status_lines() -> Option<Vec<String>> {
    let bin = home().join(".darkbloom/bin/darkbloom");
    let out = Command::new(bin).arg("status").output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let keep: Vec<String> = text
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("Hardware:")
                || t.starts_with("Serving:")
                || t.starts_with("Autopilot")
                || t.starts_with("Schedule:")
                || t.starts_with("Traffic:")
                || t.starts_with("Memory when idle")
                || t.starts_with("Your requests:")
                || t.starts_with("Startup preload")
                || t.starts_with("Beta features")
                || t.starts_with("Auto-restart")
                || t.starts_with("Serving concurrency")
        })
        .map(|l| l.trim().to_string())
        .collect();
    Some(keep)
}

// ───────────────────────── a b t r a c t i o n ─────────────────────────

pub fn snapshot() -> Snapshot {
    let st = read_state();
    let (temps, fans) = temps_and_fans();

    // Job feed: newest earnings from the last API page, else the log.
    let page = page();
    let recent_jobs = if page.is_empty() {
        // No API yet (first 45 s, or throttled): show provider-log activity so
        // the pane is never blank, flagged as unpriced by the "prep" kind.
        let lines = log_tail(400);
        let mut jobs = parse_log_jobs(&lines);
        for j in &mut jobs {
            j.model = st.current_model.clone();
        }
        jobs
    } else {
        jobs_from_rows(&page[..page.len().min(12)])
    };

    // Keep the tail advancing even when the API feed is used, so switching
    // sources does not replay a backlog.
    let _ = log_tail(400);

    Snapshot {
        version: st.version,
        serving: if st.lifecycle.outcome.is_empty() {
            "—".into()
        } else {
            st.lifecycle.outcome
        },
        coordinator_online: st.trust.status == "online",
        inference_active: st.inference_active,
        daemon_up: daemon_up(st.started_at),
        current_model: st.current_model,
        warm_models: st.warm_models,
        load_usable_gb: st.capacity.load_usable_gb,
        load_headroom_gb: st.capacity.load_headroom_gb,
        free_for_load_gb: st.capacity.free_for_load_gb,
        total_memory_gb: st.capacity.total_memory_gb,
        active_gb: st.capacity.gpu_memory_active_gb,
        cache_gb: st.capacity.gpu_memory_cache_gb,
        requests_served: st.stats.requests_served,
        tokens_generated: st.stats.tokens_generated,
        tokens_processed: st.stats.prompt_tokens_processed,
        cached_input_tokens: st.stats.cached_input_tokens,
        reasoning_tokens: st.stats.reasoning_tokens,
        temps,
        fans,
        recent_jobs,
    }
}

/// Provider log fallback feed: request-preparation lines carry the token counts
/// per request. Only the last few dozen are useful.
fn parse_log_jobs(lines: &[String]) -> Vec<Job> {
    let mut out = Vec::new();
    for line in lines.iter().rev() {
        if !line.contains("darkbloom.request.prep") {
            continue;
        }
        let ts = line.split(' ').next().unwrap_or("").to_string();
        let prompt = field(line, "prompt_tokens=");
        let model = String::new();
        out.push(Job {
            created: ts,
            model,
            usd: 0.0,
            prompt,
            completion: 0,
            kind: "prep".into(),
        });
        if out.len() >= 12 {
            break;
        }
    }
    out
}

fn field(line: &str, key: &str) -> u64 {
    match line.find(key) {
        Some(i) => {
            let rest = &line[i + key.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..end].parse().unwrap_or(0)
        }
        None => 0,
    }
}
