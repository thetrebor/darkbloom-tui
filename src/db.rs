//! Local ledger — SQLite history of Darkbloom earning events.
//!
//! The API serves only the newest page of jobs (limit caps at 1000, cursor
//! parameters are ignored), so windows like "today" are only correct if we
//! remember what we have seen. Every fetch is merged by job id, which makes the
//! merge idempotent and the totals stable across restarts.

use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags};

pub struct Ledger {
    conn: Connection,
}

#[derive(Debug, Clone, Default)]
pub struct ApiSummary {
    pub balance_usd: f64,
    pub total_usd: f64,
    pub lifetime_api_usd: f64,
    pub jobs_api: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Windows {
    pub today_usd: f64,
    pub week_usd: f64,
    pub month_usd: f64,
    pub lifetime_usd: f64,
    pub last_hour_usd: f64,
    pub jobs: u64,
    pub rows: u64,
    /// USD earned per bucket, oldest → newest, 24 buckets of 30 minutes.
    pub hourly_last_24h: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: i64,
    pub created_at: String,
    pub model: String,
    pub usd: f64,
    pub prompt: u64,
    pub completion: u64,
    pub kind: String,
}

impl Ledger {
    pub fn open(path: &Path) -> rusqlite::Result<Ledger> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Read-write, create if missing; a short busy timeout keeps us polite if
        // two terminals are open at once.
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_millis(2000))?;
        // WAL rewrites the journal per transaction, which is pointless for a
        // dashboard writing one page a minute — use the plain rollback journal
        // with NORMAL sync so a 1000-row merge costs a few hundred KB, not 4 MB.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS earning (
                 job_id      TEXT PRIMARY KEY,
                 event_id    INTEGER NOT NULL,
                 created_at  TEXT    NOT NULL,
                 model       TEXT    NOT NULL,
                 usd         REAL    NOT NULL,
                 prompt      INTEGER NOT NULL,
                 completion  INTEGER NOT NULL,
                 kind        TEXT    NOT NULL
             );
             CREATE INDEX IF NOT EXISTS earning_created ON earning(created_at);
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
        Ok(Ledger { conn })
    }

    /// Merge a page of jobs. Idempotent: re-fetching the same page is a no-op.
    pub fn merge(&self, jobs: &[JobRow]) -> rusqlite::Result<usize> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO earning (job_id, event_id, created_at, model, usd, prompt, completion, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(job_id) DO UPDATE SET
               model=excluded.model, usd=excluded.usd,
               prompt=excluded.prompt, completion=excluded.completion",
        )?;
        let mut n = 0;
        for j in jobs {
            stmt.execute(params![
                j.id.to_string(),
                j.id,
                j.created_at,
                j.model,
                j.usd,
                j.prompt as i64,
                j.completion as i64,
                j.kind
            ])?;
            n += 1;
        }
        drop(stmt);
        self.conn.execute_batch("COMMIT")?;
        Ok(n)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Aggregate the windows the dashboard shows.
    ///
    /// `today` is local-midnight based: SQLite's `localtime` modifier uses the
    /// host timezone, and the stored timestamps are UTC (`...Z`).
    pub fn windows(&self) -> rusqlite::Result<Windows> {
        let mut w = Windows::default();

        let row: (f64, f64, f64, f64, f64, i64) = self.conn.query_row(
            "SELECT
               COALESCE(SUM(CASE WHEN date(created_at,'localtime') = date('now','localtime')
                                 THEN usd END), 0.0)                       AS today,
               COALESCE(SUM(CASE WHEN julianday('now','localtime') - julianday(created_at,'localtime') <= 7
                                 THEN usd END), 0.0)                       AS week,
               COALESCE(SUM(CASE WHEN julianday('now','localtime') - julianday(created_at,'localtime') <= 30
                                 THEN usd END), 0.0)                       AS month,
               COALESCE(SUM(CASE WHEN julianday('now','localtime') - julianday(created_at,'localtime') <= 1.0/24.0
                                 THEN usd END), 0.0)                       AS last_hour,
               COALESCE(SUM(usd), 0.0)                                     AS lifetime,
               COUNT(*)                                                    AS n
             FROM earning",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )?;
        w.today_usd = row.0;
        w.week_usd = row.1;
        w.month_usd = row.2;
        w.last_hour_usd = row.3;
        w.lifetime_usd = row.4;
        w.rows = row.5.max(0) as u64;

        w.jobs = self
            .conn
            .query_row("SELECT COUNT(DISTINCT job_id) FROM earning", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as u64;

        // 24 buckets of 30 minutes ending with the current half-hour. Finer
        // than hourly because a single job can dominate an hour, which makes
        // the hourly graph read as one spike and nothing else.
        let mut buckets = vec![0.0f64; 24];
        let mut stmt = self.conn.prepare(
            "SELECT CAST((julianday('now','localtime') - julianday(created_at,'localtime')) * 48 AS INTEGER) AS b,
                    SUM(usd)
             FROM earning
             WHERE julianday('now','localtime') - julianday(created_at,'localtime') <= 0.5
             GROUP BY b",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
        for row in rows {
            let (h, usd) = row?;
            if (0..24).contains(&h) {
                // h=0 is the current hour, so it lives at the end of the vector
                let idx = 23usize.saturating_sub(h as usize);
                buckets[idx] += usd;
            }
        }
        w.hourly_last_24h = buckets;
        Ok(w)
    }

    /// Newest ledger rows, for the job feed when the API is throttled.
    pub fn recent(&self, limit: usize) -> rusqlite::Result<Vec<JobRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT event_id, created_at, model, usd, prompt, completion, kind
             FROM earning ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(JobRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                model: r.get(2)?,
                usd: r.get(3)?,
                prompt: r.get(4)?,
                completion: r.get(5)?,
                kind: r.get(6)?,
            })
        })?;
        rows.collect()
    }
}
