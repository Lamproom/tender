//! Persistent Prepay wallet state, append-only API spend ledger, and active call guards.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Local, Utc};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::Ctx;
use crate::antigravity::LearnedCap;
use crate::config::{CloudCreditConfig, Config, MAX_DEPOSIT_USD};
use crate::credits::{add_months, around_at, date_in, occurrence_at, shift_month};
use crate::store::{FileLock, FileStamp, unique_suffix, write_atomic};

/// One Google Cloud / Developer Program credit grant that burns ahead of Prepay cash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreditGrant {
    pub amount_usd: f64,
    pub granted_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// `"monthly"` for scheduled `[cloud_credit]` grants, `"manual"` for `tender cloud-credit`.
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub api_locked: bool,
    pub deposit_usd: f64,
    pub cycle_since: Option<DateTime<Utc>>,
    pub last_api_call_at: Option<DateTime<Utc>>,
    pub exhausted_402_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_learned: Option<LearnedCap>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_credits: Vec<CreditGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_credit_synced_through: Option<DateTime<Utc>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            api_locked: false,
            deposit_usd: 100.0,
            cycle_since: None,
            last_api_call_at: None,
            exhausted_402_at: None,
            last_error: None,
            antigravity_learned: None,
            cloud_credits: Vec::new(),
            cloud_credit_synced_through: None,
        }
    }
}

impl State {
    pub fn load(path: &Path, cfg: &Config) -> Result<Self> {
        let state: Self = match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).with_context(|| {
                format!(
                    "{} is unreadable, so paid calls are refused (fix it, or move it away to start over)",
                    path.display()
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self {
                deposit_usd: cfg.default_deposit_usd,
                ..Self::default()
            },
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        state
            .validate()
            .with_context(|| format!("{} is not usable", path.display()))?;
        Ok(state)
    }

    fn validate(&self) -> Result<()> {
        if !(0.0..=MAX_DEPOSIT_USD).contains(&self.deposit_usd) {
            bail!("the deposit must be between $0 and ${MAX_DEPOSIT_USD}");
        }
        if self.antigravity_learned.is_some_and(|l| l.cap == 0) {
            bail!("antigravity_learned.cap must be at least 1");
        }
        for g in &self.cloud_credits {
            if !(0.0..=MAX_DEPOSIT_USD).contains(&g.amount_usd) {
                bail!("cloud credit amount must be between $0 and ${MAX_DEPOSIT_USD}");
            }
        }
        Ok(())
    }

    /// Lock serializing every change to `state.json` and every spend reservation.
    pub fn lock(path: &Path) -> Result<FileLock> {
        FileLock::exclusive(&path.with_extension("lock"))
    }

    /// Change state against the latest version on disk. A caller that loaded a copy before a
    /// long request must not save that copy: it would undo a lock or top-up made meanwhile.
    pub fn update<R>(
        path: &Path,
        cfg: &Config,
        change: impl FnOnce(&mut Self) -> R,
    ) -> Result<(Self, R)> {
        let _lock = Self::lock(path)?;
        let mut state = Self::load(path, cfg)?;
        let out = change(&mut state);
        state.validate()?;
        let raw = serde_json::to_string_pretty(&state)?;
        write_atomic(path, format!("{raw}\n").as_bytes())?;
        Ok((state, out))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub ts: DateTime<Utc>,
    pub model: String,
    pub service_tier: String,
    pub aspect_ratio: String,
    pub image_size: String,
    pub input_tokens: u64,
    pub image_output_tokens: u64,
    pub text_thought_tokens: u64,
    pub cost_usd: f64,
    /// The API gave no usage, so `cost_usd` is tender's estimate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_path: Option<String>,
    /// Batch id and item key. Together they identify one billed item, so it is never logged twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub http_status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LedgerEntry {
    pub fn new(ts: DateTime<Utc>, model: &str, service_tier: &str) -> Self {
        Self {
            ts,
            model: model.to_string(),
            service_tier: service_tier.to_string(),
            aspect_ratio: "1:1".to_string(),
            image_size: "1K".to_string(),
            input_tokens: 0,
            image_output_tokens: 0,
            text_thought_tokens: 0,
            cost_usd: 0.0,
            estimated: false,
            tag: None,
            out_path: None,
            batch: None,
            item: None,
            http_status: 200,
            error: None,
        }
    }
}

/// Append one row: one write under the file's lock, on its own line even after a torn one.
pub fn append_ledger_entry(path: &Path, entry: &LedgerEntry) -> Result<()> {
    if !entry.cost_usd.is_finite() || entry.cost_usd < 0.0 {
        bail!("refusing to log a cost of {}", entry.cost_usd);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');
    (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        f.lock()?;
        if f.metadata()?.len() > 0 {
            let mut last = [0u8];
            f.seek(SeekFrom::End(-1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.insert(0, '\n');
            }
        }
        f.write_all(line.as_bytes())?;
        f.sync_data()
    })()
    .with_context(|| format!("writing {}", path.display()))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ledger {
    pub entries: Vec<LedgerEntry>,
    /// 1-based numbers of lines holding something unreadable. Spend may be missing.
    pub bad_lines: Vec<usize>,
}

/// Rows in one line. Interleaved writes from old versions left several rows on one line, or a
/// torn row in front of a whole one; both are read. `false` when anything was unreadable.
fn parse_ledger_line(line: &str, out: &mut Vec<LedgerEntry>) -> bool {
    let mut rows = serde_json::Deserializer::from_str(line).into_iter::<LedgerEntry>();
    while let Some(row) = rows.next() {
        match row {
            Ok(e) => out.push(e),
            Err(_) => {
                let from = rows.byte_offset().max(1).min(line.len());
                if let Some(tail) = line.get(from..)
                    && let Some(i) = tail.find("{\"ts\":")
                {
                    parse_ledger_line(&tail[i..], out);
                }
                return false;
            }
        }
    }
    true
}

impl Ledger {
    fn parse(raw: &str) -> Self {
        let mut led = Self::default();
        for (i, line) in raw.lines().enumerate() {
            if !line.trim().is_empty() && !parse_ledger_line(line.trim(), &mut led.entries) {
                led.bad_lines.push(i + 1);
            }
        }
        led
    }

    pub fn load(path: &Path) -> Result<Self> {
        let read = || -> std::io::Result<String> {
            let mut f = std::fs::File::open(path)?;
            f.lock_shared()?;
            let mut raw = Vec::new();
            f.read_to_end(&mut raw)?;
            Ok(String::from_utf8_lossy(&raw).into_owned())
        };
        match read() {
            Ok(raw) => Ok(Self::parse(&raw)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Rewrite the file with only its readable rows, keeping the original beside it.
    /// Returns the copy's path and how many lines were unreadable.
    pub fn repair(path: &Path) -> Result<Option<(PathBuf, usize)>> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        f.lock()?;
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)?;
        let led = Self::parse(&String::from_utf8_lossy(&raw));
        if led.bad_lines.is_empty() {
            return Ok(None);
        }
        let kept = path.with_file_name(format!("ledger.bad-{}.jsonl", unique_suffix()));
        write_atomic(&kept, &raw)?;
        let mut clean = String::new();
        for e in &led.entries {
            clean.push_str(&serde_json::to_string(e)?);
            clean.push('\n');
        }
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(clean.as_bytes())?;
        f.sync_data()?;
        Ok(Some((kept, led.bad_lines.len())))
    }
}

const LEDGER_HEAD_BYTES: usize = 64;

/// Incremental tail cache for `ledger.jsonl`. Only advances its committed offset past
/// complete newline-terminated lines, while still surfacing an unterminated trailing line.
#[derive(Debug, Default)]
pub struct LedgerCache {
    stamp: Option<FileStamp>,
    offset: u64,
    line_no: usize,
    committed_entries: usize,
    committed_bad: usize,
    head: Vec<u8>,
    ledger: Ledger,
}

impl LedgerCache {
    fn reset(&mut self) {
        self.stamp = None;
        self.offset = 0;
        self.line_no = 0;
        self.committed_entries = 0;
        self.committed_bad = 0;
        self.head.clear();
        self.ledger.entries.clear();
        self.ledger.bad_lines.clear();
    }

    pub fn load(&mut self, path: &Path) -> Result<&Ledger> {
        let disk_stamp = match std::fs::metadata(path) {
            Ok(meta) => FileStamp::from_meta(&meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.reset();
                return Ok(&self.ledger);
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if let Some(st) = disk_stamp
            && self.stamp == Some(st)
        {
            return Ok(&self.ledger);
        }

        let mut f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.reset();
                return Ok(&self.ledger);
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        f.lock_shared()
            .with_context(|| format!("reading {}", path.display()))?;
        let stamp = f.metadata().ok().as_ref().and_then(FileStamp::from_meta);
        if let Some(st) = stamp
            && self.stamp == Some(st)
        {
            return Ok(&self.ledger);
        }

        let mut can_tail = matches!(
            (self.stamp, stamp),
            (Some(prev), Some(cur))
                if prev.same_file(&cur)
                    && cur.len >= self.offset
                    && cur.len >= self.head.len() as u64
        );
        if can_tail && !self.head.is_empty() {
            let mut prefix = [0u8; LEDGER_HEAD_BYTES];
            let n = self.head.len();
            if f.seek(SeekFrom::Start(0)).is_err()
                || f.read_exact(&mut prefix[..n]).is_err()
                || prefix[..n] != self.head[..]
            {
                can_tail = false;
            }
        }
        if !can_tail {
            self.reset();
        } else {
            self.ledger.entries.truncate(self.committed_entries);
            self.ledger.bad_lines.truncate(self.committed_bad);
        }

        f.seek(SeekFrom::Start(self.offset))
            .with_context(|| format!("reading {}", path.display()))?;
        let mut reader = BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .with_context(|| format!("reading {}", path.display()))?;
            if n == 0 {
                break;
            }
            let complete = buf.last() == Some(&b'\n');
            let text = String::from_utf8_lossy(&buf);
            let trimmed = text.trim();
            if complete {
                if self.offset == self.head.len() as u64 && self.head.len() < LEDGER_HEAD_BYTES {
                    let take = (LEDGER_HEAD_BYTES - self.head.len()).min(buf.len());
                    self.head.extend_from_slice(&buf[..take]);
                }
                self.offset += n as u64;
                self.line_no += 1;
                if !trimmed.is_empty() && !parse_ledger_line(trimmed, &mut self.ledger.entries) {
                    self.ledger.bad_lines.push(self.line_no);
                }
                self.committed_entries = self.ledger.entries.len();
                self.committed_bad = self.ledger.bad_lines.len();
            } else {
                if !trimmed.is_empty() && !parse_ledger_line(trimmed, &mut self.ledger.entries) {
                    self.ledger.bad_lines.push(self.line_no + 1);
                }
                break;
            }
        }
        self.stamp = stamp;
        Ok(&self.ledger)
    }
}

/// What is bought but not yet in the ledger.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Activity {
    /// Calls waiting on a response right now.
    pub in_flight: usize,
    /// Batches still being worked on.
    pub batches_running: usize,
    /// Finished batches whose images have not been collected.
    pub batches_ready: usize,
    /// Submits whose outcome is unknown.
    pub batches_unresolved: usize,
    /// Batches far past the deadline that nothing has polled.
    pub batches_stale: usize,
    /// Batch records that could not be read.
    pub batches_unreadable: usize,
    /// Estimated cost of all of the above.
    pub reserved_usd: f64,
}

impl Activity {
    pub fn pending_batches(&self) -> usize {
        self.batches_running + self.batches_ready + self.batches_unresolved + self.batches_stale
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WalletSummary {
    pub deposit_usd: f64,
    pub spent_usd: f64,
    pub remaining_usd: f64,
    pub saturation_pct: f64,
    pub prepay_spent_usd: f64,
    pub prepay_remaining_usd: f64,
    pub cloud_credit_spent_usd: f64,
    pub cloud_credit_remaining_usd: f64,
    pub total_budget_usd: f64,
    pub next_cloud_credit_at: Option<DateTime<Utc>>,
    pub next_cloud_credit_usd: Option<f64>,
    pub calls_in_cycle: u32,
    pub today_spent_usd: f64,
    pub today_calls: u32,
    pub activity: Activity,
    pub api_active: bool,
    pub exhausted_402: bool,
    pub api_locked: bool,
    pub recent: Vec<LedgerEntry>,
}

impl WalletSummary {
    /// At or near the cap, or the API said the balance is gone.
    pub fn is_critical(&self, cfg: &Config) -> bool {
        self.exhausted_402 || self.saturation_pct >= f64::from(cfg.api_warn_pct)
    }
}

/// Expiry timestamp for a grant issued at `granted_at` (`0` months means no expiration).
pub fn credit_expiry(granted_at: DateTime<Utc>, valid_months: u16) -> Option<DateTime<Utc>> {
    if valid_months == 0 {
        None
    } else {
        Some(shift_month(granted_at, i32::from(valid_months)))
    }
}

/// Materialize any due monthly `[cloud_credit]` grants into `state`. Returns true if changed.
pub fn sync_cloud_credits_in_state(
    state: &mut State,
    cfg: &CloudCreditConfig,
    now: DateTime<Utc>,
) -> bool {
    if !cfg.enabled() {
        return false;
    }
    let Some(reset_day) = cfg.reset_day else {
        return false;
    };
    let day = u32::from(reset_day);
    let hm = cfg.reset_hm();
    let utc = cfg.is_utc();

    let push_monthly = |state: &mut State, occ: DateTime<Utc>| {
        if !state
            .cloud_credits
            .iter()
            .any(|g| g.source == "monthly" && g.granted_at == occ)
        {
            state.cloud_credits.push(CreditGrant {
                amount_usd: cfg.monthly_usd,
                granted_at: occ,
                expires_at: credit_expiry(occ, cfg.valid_months),
                source: "monthly".to_string(),
                note: None,
            });
        }
    };

    match state.cloud_credit_synced_through {
        None => {
            if let Some(since) = cfg.since {
                let today = date_in(now, utc);
                if since > today {
                    return false;
                }
                let start_idx = since.year() * 12 + since.month() as i32 - 1;
                let end_idx = today.year() * 12 + today.month() as i32 - 1;
                let from_idx = start_idx.max(end_idx - 23);
                let mut last: Option<DateTime<Utc>> = None;
                for idx in from_idx..=end_idx {
                    let y = idx.div_euclid(12);
                    let m = idx.rem_euclid(12) as u32 + 1;
                    if let Some(occ) = occurrence_at(day, hm, utc, y, m)
                        && date_in(occ, utc) >= since
                        && occ <= now
                    {
                        push_monthly(state, occ);
                        last = Some(occ);
                    }
                }
                state.cloud_credit_synced_through = Some(last.unwrap_or(now));
                true
            } else {
                let Some((prev, _next)) = around_at(day, hm, utc, now) else {
                    return false;
                };
                let today = date_in(now, utc);
                if date_in(prev, utc) == today
                    && !state
                        .cloud_credits
                        .iter()
                        .any(|g| date_in(g.granted_at, utc) == today)
                {
                    push_monthly(state, prev);
                    state.cloud_credit_synced_through = Some(prev);
                } else {
                    state.cloud_credit_synced_through = Some(now);
                }
                true
            }
        }
        Some(last) => {
            let today = date_in(now, utc);
            let last_d = date_in(last, utc);
            let start_idx = last_d.year() * 12 + last_d.month() as i32 - 1;
            let end_idx = today.year() * 12 + today.month() as i32 - 1;
            let from_idx = start_idx.max(end_idx - 23);
            let mut newest: Option<DateTime<Utc>> = None;
            for idx in from_idx..=end_idx {
                let y = idx.div_euclid(12);
                let m = idx.rem_euclid(12) as u32 + 1;
                if let Some(occ) = occurrence_at(day, hm, utc, y, m)
                    && occ > last
                    && occ <= now
                {
                    push_monthly(state, occ);
                    newest = Some(occ);
                }
            }
            if let Some(t) = newest {
                state.cloud_credit_synced_through = Some(t);
                true
            } else {
                false
            }
        }
    }
}

/// Sync due monthly `[cloud_credit]` grants into `state.json`, skipping the lock when nothing changed.
pub fn sync_cloud_credits(ctx: &Ctx, state: &mut State, now: DateTime<Utc>) -> Result<bool> {
    let mut probe = state.clone();
    if !sync_cloud_credits_in_state(&mut probe, &ctx.cfg.cloud_credit, now) {
        return Ok(false);
    }
    let (updated, changed) = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
        sync_cloud_credits_in_state(s, &ctx.cfg.cloud_credit, now)
    })?;
    *state = updated;
    Ok(changed)
}

/// Next scheduled `[cloud_credit]` grant after `now` (and after `cloud_credit_synced_through`).
pub fn next_cloud_credit(
    state: &State,
    cfg: &CloudCreditConfig,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, f64)> {
    if !cfg.enabled() {
        return None;
    }
    let day = u32::from(cfg.reset_day?);
    let hm = cfg.reset_hm();
    let utc = cfg.is_utc();
    let (_, mut next) = around_at(day, hm, utc, now)?;
    if let Some(synced) = state.cloud_credit_synced_through {
        while next <= synced || next <= now {
            let d = date_in(next, utc);
            let (ny, nm) = add_months(d.year(), d.month(), 1);
            next = occurrence_at(day, hm, utc, ny, nm)?;
        }
    }
    Some((next, cfg.monthly_usd))
}

struct CreditBucket {
    orig_idx: usize,
    rem: f64,
    granted_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
}

/// Replay `entries` in chronological order against `grants` in FEFO order (earliest expiry first).
/// Returns `(per_entry_credit_and_prepay, remaining_per_grant_index)`.
fn replay_cloud_credits(
    grants: &[CreditGrant],
    entries: &[LedgerEntry],
) -> (Vec<(f64, f64)>, Vec<f64>) {
    let mut buckets: Vec<CreditBucket> = grants
        .iter()
        .enumerate()
        .map(|(orig_idx, g)| CreditBucket {
            orig_idx,
            rem: g.amount_usd.max(0.0),
            granted_at: g.granted_at,
            expires_at: g.expires_at,
        })
        .collect();
    buckets.sort_by_key(|b| {
        (
            b.expires_at.is_none(),
            b.expires_at,
            b.granted_at,
            b.orig_idx,
        )
    });

    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| entries[i].ts);

    let mut split = vec![(0.0f64, 0.0f64); entries.len()];
    for ei in order {
        let e = &entries[ei];
        let mut cost = e.cost_usd.max(0.0);
        let mut credit_part = 0.0f64;
        for b in &mut buckets {
            if cost <= 0.0 {
                break;
            }
            if b.granted_at <= e.ts && b.expires_at.is_none_or(|x| e.ts < x) && b.rem > 0.0 {
                let take = cost.min(b.rem);
                b.rem -= take;
                cost -= take;
                credit_part += take;
            }
        }
        split[ei] = (credit_part, cost);
    }

    let mut rem_per_grant = vec![0.0f64; grants.len()];
    for b in buckets {
        rem_per_grant[b.orig_idx] = b.rem;
    }
    (split, rem_per_grant)
}

/// Active grants at `now` paired with their remaining unspent USD after FEFO replay.
pub fn active_grant_balances(
    state: &State,
    entries: &[LedgerEntry],
    now: DateTime<Utc>,
) -> Vec<(CreditGrant, f64)> {
    let past: Vec<LedgerEntry> = entries.iter().filter(|e| e.ts <= now).cloned().collect();
    let (_, rem) = replay_cloud_credits(&state.cloud_credits, &past);
    state
        .cloud_credits
        .iter()
        .zip(rem)
        .filter(|(g, _)| g.granted_at <= now && g.expires_at.is_none_or(|x| now < x))
        .map(|(g, r)| (g.clone(), r))
        .collect()
}

/// Record a manual Cloud credit grant. If `[cloud_credit]` is enabled, uninitialized, and today
/// is its configured `reset_day`, mark today synced so auto-sync does not grant a duplicate.
pub fn add_manual_cloud_credit(
    state: &mut State,
    cfg: &CloudCreditConfig,
    amount_usd: f64,
    valid_months: u16,
    note: Option<String>,
    now: DateTime<Utc>,
) {
    state.cloud_credits.push(CreditGrant {
        amount_usd,
        granted_at: now,
        expires_at: credit_expiry(now, valid_months),
        source: "manual".to_string(),
        note,
    });
    if state.cloud_credit_synced_through.is_none()
        && cfg.enabled()
        && let Some(day) = cfg.reset_day
        && let Some((prev, _)) = around_at(u32::from(day), cfg.reset_hm(), cfg.is_utc(), now)
        && date_in(prev, cfg.is_utc()) == date_in(now, cfg.is_utc())
    {
        state.cloud_credit_synced_through = Some(now);
    }
}

/// Set active Cloud credit balance to `target_usd` at `now` without shifting historical spend
/// onto Prepay: partially consumed grants are capped at their used amount and expired at `now`.
pub fn settle_cloud_credits_to(
    state: &mut State,
    entries: &[LedgerEntry],
    target_usd: f64,
    expires_at: Option<DateTime<Utc>>,
    note: Option<String>,
    now: DateTime<Utc>,
) {
    let past: Vec<LedgerEntry> = entries.iter().filter(|e| e.ts <= now).cloned().collect();
    let (_, rem) = replay_cloud_credits(&state.cloud_credits, &past);
    let mut kept = Vec::with_capacity(state.cloud_credits.len() + 1);
    for (mut g, r) in state.cloud_credits.drain(..).zip(rem) {
        let active = g.granted_at <= now && g.expires_at.is_none_or(|x| now < x);
        if active {
            let used = (g.amount_usd - r).max(0.0);
            if used > 1e-9 {
                g.amount_usd = used;
                g.expires_at = Some(now);
                kept.push(g);
            }
        } else {
            kept.push(g);
        }
    }
    if target_usd > 0.0 {
        kept.push(CreditGrant {
            amount_usd: target_usd,
            granted_at: now,
            expires_at,
            source: "manual".to_string(),
            note,
        });
    }
    state.cloud_credits = kept;
    if state.cloud_credit_synced_through.is_none() {
        state.cloud_credit_synced_through = Some(now);
    }
}

pub fn summarize_wallet(
    state: &State,
    entries: &[LedgerEntry],
    cfg: &Config,
    now: DateTime<Utc>,
    activity: Activity,
) -> WalletSummary {
    let today_local = now.with_timezone(&Local).date_naive();
    let (split, rem_per_grant) = replay_cloud_credits(&state.cloud_credits, entries);
    let mut cloud_credit_spent_usd = 0.0f64;
    let mut prepay_spent_usd = 0.0f64;
    let mut calls_in_cycle = 0u32;
    let mut today_spent_usd = 0.0f64;
    let mut today_calls = 0u32;
    let mut cycle_entries = Vec::new();

    for (e, (credit_part, prepay_part)) in entries.iter().zip(split) {
        let is_call = e.http_status == 200 || e.cost_usd > 0.0;
        // Today is a calendar day: starting a new cycle does not change what it cost.
        if e.ts.with_timezone(&Local).date_naive() == today_local {
            today_spent_usd += e.cost_usd.max(0.0);
            today_calls += u32::from(is_call);
        }
        if state.cycle_since.is_some_and(|since| e.ts < since) {
            continue;
        }
        cloud_credit_spent_usd += credit_part;
        prepay_spent_usd += prepay_part;
        calls_in_cycle += u32::from(is_call);
        cycle_entries.push(e);
    }

    let spent_usd = cloud_credit_spent_usd + prepay_spent_usd;
    let recent = cycle_entries.into_iter().rev().take(30).cloned().collect();

    let deposit = state.deposit_usd.max(0.0);
    let cloud_credit_remaining_usd = if state.exhausted_402_at.is_some() {
        0.0
    } else {
        state
            .cloud_credits
            .iter()
            .zip(rem_per_grant)
            .filter(|(g, _)| g.granted_at <= now && g.expires_at.is_none_or(|x| now < x))
            .map(|(_, r)| r)
            .fold(0.0, |a, b| a + b)
    };
    let prepay_remaining_usd = if state.exhausted_402_at.is_some() {
        0.0
    } else {
        (deposit - prepay_spent_usd).max(0.0)
    };
    let remaining_usd = cloud_credit_remaining_usd + prepay_remaining_usd;
    let total_budget_usd = deposit + cloud_credit_spent_usd + cloud_credit_remaining_usd;
    let saturation_pct = if state.exhausted_402_at.is_some() || total_budget_usd <= 0.0 {
        100.0
    } else {
        ((total_budget_usd - remaining_usd) / total_budget_usd * 100.0).clamp(0.0, 100.0)
    };
    let (next_cloud_credit_at, next_cloud_credit_usd) =
        next_cloud_credit(state, &cfg.cloud_credit, now)
            .map_or((None, None), |(at, usd)| (Some(at), Some(usd)));

    let within_hold = state.last_api_call_at.is_some_and(|last| {
        let elapsed = (now - last).num_seconds();
        elapsed >= 0 && elapsed < cfg.api_active_hold_secs as i64
    });

    WalletSummary {
        deposit_usd: deposit,
        spent_usd,
        remaining_usd,
        saturation_pct,
        prepay_spent_usd,
        prepay_remaining_usd,
        cloud_credit_spent_usd,
        cloud_credit_remaining_usd,
        total_budget_usd,
        next_cloud_credit_at,
        next_cloud_credit_usd,
        calls_in_cycle,
        today_spent_usd,
        today_calls,
        activity,
        api_active: activity.in_flight > 0 || activity.batches_running > 0 || within_hold,
        exhausted_402: state.exhausted_402_at.is_some(),
        api_locked: state.api_locked,
        recent,
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct Marker {
    /// Estimated cost, counted against the deposit until the real cost is logged.
    est_usd: f64,
    /// The owner's start time, so a reused pid does not keep a dead marker alive.
    started: u64,
}

#[cfg(target_os = "linux")]
fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses; fields resume after the last one.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
fn process_start_ticks(_pid: u32) -> Option<u64> {
    None
}

/// Marker file kept on disk while a paid Gemini API call is in flight.
pub struct ActiveGuard {
    path: PathBuf,
}

impl ActiveGuard {
    pub fn acquire(dir: &Path, est_usd: f64) -> Result<Self> {
        let pid = std::process::id();
        let suffix = unique_suffix();
        let path = dir.join(&suffix);
        let guard = Self { path };
        guard.write(Marker {
            est_usd,
            started: process_start_ticks(pid).unwrap_or(0),
        })?;
        Ok(guard)
    }

    fn write(&self, marker: Marker) -> Result<()> {
        write_atomic(&self.path, serde_json::to_string(&marker)?.as_bytes())
    }

    /// Stop counting the estimate: something else on disk now accounts for it.
    pub fn release_estimate(&self) -> Result<()> {
        self.write(Marker {
            est_usd: 0.0,
            started: process_start_ticks(std::process::id()).unwrap_or(0),
        })
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn marker_is_alive(path: &Path, marker: &Marker) -> bool {
    let Some(pid) = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|n| n.split_once('-'))
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
    else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        match process_start_ticks(pid) {
            Some(t) => marker.started == 0 || marker.started == t,
            None => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, marker);
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|mt| mt.elapsed().is_ok_and(|d| d.as_secs() < 900))
    }
}

/// How many calls are in flight and their estimated cost. Clears markers of dead processes.
pub fn live_markers(dir: &Path) -> (usize, f64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0.0);
    };
    let mut alive = 0usize;
    let mut est = 0.0f64;
    for entry in entries.flatten() {
        let p = entry.path();
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if hidden || !p.is_file() {
            continue;
        }
        let marker: Marker = std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        if marker_is_alive(&p, &marker) {
            alive += 1;
            est += marker.est_usd.max(0.0);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    (alive, est)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use chrono::Duration;

    fn row(cost: f64) -> LedgerEntry {
        LedgerEntry {
            cost_usd: cost,
            ..LedgerEntry::new(Utc::now(), "gemini-nano-banana-2.1", "standard")
        }
    }

    #[test]
    fn cycle_since_filters_prior_entries_but_not_today() {
        let now = Utc::now();
        let old = LedgerEntry {
            ts: now - Duration::days(3),
            ..row(40.0)
        };
        let before_reset = LedgerEntry {
            ts: now,
            ..row(2.0)
        };
        let cur = LedgerEntry {
            ts: now + Duration::milliseconds(2),
            ..row(12.5)
        };
        let state = State {
            cycle_since: Some(now + Duration::milliseconds(1)),
            last_api_call_at: Some(now),
            ..State::default()
        };
        let wallet = summarize_wallet(
            &state,
            &[old, before_reset, cur],
            &Config::default(),
            now,
            Activity::default(),
        );
        assert!((wallet.spent_usd - 12.5).abs() < 1e-9);
        assert!((wallet.remaining_usd - 87.5).abs() < 1e-9);
        assert!((wallet.today_spent_usd - 14.5).abs() < 1e-9);
        assert_eq!(wallet.calls_in_cycle, 1);
        assert!(wallet.api_active);
    }

    #[test]
    fn exhausted_402_forces_full_saturation() {
        let now = Utc::now();
        let state = State {
            exhausted_402_at: Some(now),
            ..State::default()
        };
        let wallet = summarize_wallet(&state, &[], &Config::default(), now, Activity::default());
        assert!(wallet.exhausted_402);
        assert!((wallet.remaining_usd - 0.0).abs() < 1e-9);
        assert!((wallet.saturation_pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn a_finished_batch_waiting_to_be_collected_is_not_active_spending() {
        let act = Activity {
            batches_ready: 1,
            batches_stale: 1,
            ..Activity::default()
        };
        let w = summarize_wallet(&State::default(), &[], &Config::default(), Utc::now(), act);
        assert!(!w.api_active);
        assert_eq!(w.activity.pending_batches(), 2);
    }

    #[test]
    fn concurrent_state_updates_all_land() {
        let dir = TempDir::new("state");
        let path = dir.path().join("state.json");
        let cfg = Config::default();
        std::thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    for _ in 0..10 {
                        State::update(&path, &cfg, |st| st.deposit_usd += 1.0).unwrap();
                    }
                });
            }
        });
        let st = State::load(&path, &cfg).unwrap();
        assert!((st.deposit_usd - 260.0).abs() < 1e-9, "{}", st.deposit_usd);
    }

    #[test]
    fn an_unusable_deposit_is_never_saved_and_never_loaded() {
        let dir = TempDir::new("state-bad");
        let path = dir.path().join("state.json");
        let cfg = Config::default();
        assert!(State::update(&path, &cfg, |s| s.deposit_usd = f64::INFINITY).is_err());
        assert!(!path.exists());
        std::fs::write(&path, "{\"api_locked\": true, \"depo").unwrap();
        assert!(State::load(&path, &cfg).is_err());
        assert!(State::update(&path, &cfg, |s| s.api_locked = false).is_err());
        std::fs::write(&path, "{\"deposit_usd\": -4}").unwrap();
        assert!(State::load(&path, &cfg).is_err());
    }

    #[test]
    fn concurrent_appends_all_land() {
        let dir = TempDir::new("ledger");
        let path = dir.path().join("ledger.jsonl");
        std::thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    for _ in 0..10 {
                        append_ledger_entry(&path, &row(0.10)).unwrap();
                    }
                });
            }
        });
        let led = Ledger::load(&path).unwrap();
        assert_eq!(led.entries.len(), 160);
        assert!(led.bad_lines.is_empty());
    }

    #[test]
    fn a_torn_line_is_reported_and_never_swallows_the_next_row() {
        let dir = TempDir::new("ledger-torn");
        let path = dir.path().join("ledger.jsonl");
        append_ledger_entry(&path, &row(5.0)).unwrap();
        let mut raw = std::fs::read_to_string(&path).unwrap();
        raw.push_str("{\"ts\":\"2026-11-29T14:1");
        std::fs::write(&path, &raw).unwrap();
        append_ledger_entry(&path, &row(50.0)).unwrap();

        let led = Ledger::load(&path).unwrap();
        assert_eq!(led.entries.len(), 2);
        assert!((led.entries[1].cost_usd - 50.0).abs() < 1e-9);
        assert_eq!(led.bad_lines, vec![2]);

        let (kept, n) = Ledger::repair(&path).unwrap().unwrap();
        assert_eq!(n, 1);
        assert!(std::fs::read_to_string(kept).unwrap().contains("14:1"));
        let led = Ledger::load(&path).unwrap();
        assert_eq!(led.entries.len(), 2);
        assert!(led.bad_lines.is_empty());
        assert!(Ledger::repair(&path).unwrap().is_none());
    }

    #[test]
    fn rows_an_old_version_merged_onto_one_line_are_all_read() {
        let a = serde_json::to_string(&row(1.0)).unwrap();
        let b = serde_json::to_string(&row(2.0)).unwrap();
        let merged = Ledger::parse(&format!("{a}{b}\n"));
        assert_eq!(merged.entries.len(), 2);
        assert!(merged.bad_lines.is_empty());
        let torn = Ledger::parse(&format!("{}{b}\n", &a[..40]));
        assert_eq!(torn.entries.len(), 1);
        assert_eq!(torn.bad_lines, vec![1]);
    }

    #[test]
    fn nonsense_costs_are_not_logged() {
        let dir = TempDir::new("ledger-nan");
        let path = dir.path().join("ledger.jsonl");
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            assert!(append_ledger_entry(&path, &row(bad)).is_err());
        }
    }

    #[test]
    fn markers_count_while_held_and_dead_ones_are_cleared() {
        let dir = TempDir::new("markers");
        let a = ActiveGuard::acquire(dir.path(), 0.25).unwrap();
        let b = ActiveGuard::acquire(dir.path(), 0.50).unwrap();
        assert_eq!(live_markers(dir.path()).0, 2);
        assert!((live_markers(dir.path()).1 - 0.75).abs() < 1e-9);
        a.release_estimate().unwrap();
        assert!((live_markers(dir.path()).1 - 0.50).abs() < 1e-9);
        drop((a, b));
        assert_eq!(live_markers(dir.path()).0, 0);

        let dead = dir.path().join("4194305-dead");
        std::fs::write(&dead, "{\"est_usd\":9.0,\"started\":1}").unwrap();
        assert_eq!(live_markers(dir.path()), (0, 0.0));
        assert!(!dead.exists());

        #[cfg(target_os = "linux")]
        {
            // This pid is alive, but the marker's owner started at another time.
            let reused = dir.path().join(format!("{}-reused", std::process::id()));
            std::fs::write(&reused, "{\"est_usd\":9.0,\"started\":1}").unwrap();
            assert_eq!(live_markers(dir.path()), (0, 0.0));
        }
    }

    fn ts(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn row_at(at: DateTime<Utc>, cost: f64) -> LedgerEntry {
        LedgerEntry {
            cost_usd: cost,
            ..LedgerEntry::new(at, "gemini-nano-banana-2.1", "standard")
        }
    }

    #[test]
    fn cloud_credit_burns_before_prepay_and_pre_grant_spend_stays_prepay() {
        let t_pre = ts("2026-12-01T12:00:00Z");
        let t_grant = ts("2026-12-10T12:00:00Z");
        let t_post1 = ts("2026-12-11T12:00:00Z");
        let t_post2 = ts("2026-12-12T12:00:00Z");
        let now = ts("2026-12-13T12:00:00Z");

        let state = State {
            deposit_usd: 100.0,
            cloud_credits: vec![CreditGrant {
                amount_usd: 40.0,
                granted_at: t_grant,
                expires_at: credit_expiry(t_grant, 12),
                source: "manual".into(),
                note: None,
            }],
            ..State::default()
        };
        let entries = vec![
            row_at(t_pre, 25.0),
            row_at(t_post1, 30.0),
            row_at(t_post2, 20.0),
        ];
        let w = summarize_wallet(
            &state,
            &entries,
            &Config::default(),
            now,
            Activity::default(),
        );
        assert!((w.cloud_credit_spent_usd - 40.0).abs() < 1e-9);
        assert!((w.cloud_credit_remaining_usd - 0.0).abs() < 1e-9);
        assert!((w.prepay_spent_usd - 35.0).abs() < 1e-9);
        assert!((w.prepay_remaining_usd - 65.0).abs() < 1e-9);
        assert!((w.spent_usd - 75.0).abs() < 1e-9);
        assert!((w.remaining_usd - 65.0).abs() < 1e-9);
        assert!((w.total_budget_usd - 140.0).abs() < 1e-9);
    }

    #[test]
    fn fefo_drains_earliest_expiring_grant_and_drops_expired_remainder() {
        let g1_at = ts("2026-01-01T00:00:00Z");
        let g2_at = ts("2026-02-01T00:00:00Z");
        let state = State {
            deposit_usd: 100.0,
            cloud_credits: vec![
                CreditGrant {
                    amount_usd: 50.0,
                    granted_at: g2_at,
                    expires_at: Some(ts("2026-06-01T00:00:00Z")),
                    source: "monthly".into(),
                    note: None,
                },
                CreditGrant {
                    amount_usd: 40.0,
                    granted_at: g1_at,
                    expires_at: Some(ts("2026-04-01T00:00:00Z")),
                    source: "monthly".into(),
                    note: None,
                },
            ],
            ..State::default()
        };
        let entries = vec![row_at(ts("2026-02-15T00:00:00Z"), 25.0)];
        // Before first expiry: 25 burned from g1 (15 left), g2 still full (50 left).
        let before = summarize_wallet(
            &state,
            &entries,
            &Config::default(),
            ts("2026-03-01T00:00:00Z"),
            Activity::default(),
        );
        assert!((before.cloud_credit_remaining_usd - 65.0).abs() < 1e-9);
        assert!((before.prepay_spent_usd - 0.0).abs() < 1e-9);

        // After first expiry: unspent 15 of g1 vanishes; only g2's 50 remains.
        let after = summarize_wallet(
            &state,
            &entries,
            &Config::default(),
            ts("2026-04-02T00:00:00Z"),
            Activity::default(),
        );
        assert!((after.cloud_credit_remaining_usd - 50.0).abs() < 1e-9);
        assert!((after.prepay_spent_usd - 0.0).abs() < 1e-9);
    }

    #[test]
    fn cycle_since_does_not_resurrect_spent_cloud_credit() {
        let t_grant = ts("2026-12-01T00:00:00Z");
        let t_spend = ts("2026-12-02T00:00:00Z");
        let t_reset = ts("2026-12-03T00:00:00Z");
        let state = State {
            deposit_usd: 100.0,
            cycle_since: Some(t_reset),
            cloud_credits: vec![CreditGrant {
                amount_usd: 40.0,
                granted_at: t_grant,
                expires_at: credit_expiry(t_grant, 12),
                source: "manual".into(),
                note: None,
            }],
            ..State::default()
        };
        let entries = vec![row_at(t_spend, 25.0)];
        let w = summarize_wallet(
            &state,
            &entries,
            &Config::default(),
            ts("2026-12-04T00:00:00Z"),
            Activity::default(),
        );
        assert!((w.cloud_credit_remaining_usd - 15.0).abs() < 1e-9);
        assert!((w.cloud_credit_spent_usd - 0.0).abs() < 1e-9);
        assert!((w.prepay_remaining_usd - 100.0).abs() < 1e-9);
    }

    #[test]
    fn settle_cloud_credits_preserves_historical_prepay_attribution() {
        let t_grant = ts("2026-12-01T00:00:00Z");
        let t_spend = ts("2026-12-02T00:00:00Z");
        let t_settle = ts("2026-12-05T00:00:00Z");
        let mut state = State {
            deposit_usd: 100.0,
            cloud_credits: vec![CreditGrant {
                amount_usd: 40.0,
                granted_at: t_grant,
                expires_at: credit_expiry(t_grant, 12),
                source: "manual".into(),
                note: None,
            }],
            ..State::default()
        };
        let entries = vec![row_at(t_spend, 30.0)];
        settle_cloud_credits_to(
            &mut state,
            &entries,
            50.0,
            credit_expiry(t_settle, 12),
            Some("synced".into()),
            t_settle,
        );
        let w = summarize_wallet(
            &state,
            &entries,
            &Config::default(),
            t_settle + Duration::hours(1),
            Activity::default(),
        );
        assert!((w.prepay_spent_usd - 0.0).abs() < 1e-9);
        assert!((w.cloud_credit_spent_usd - 30.0).abs() < 1e-9);
        assert!((w.cloud_credit_remaining_usd - 50.0).abs() < 1e-9);
        assert!((w.prepay_remaining_usd - 100.0).abs() < 1e-9);
    }

    #[test]
    fn sync_cloud_credits_handles_first_run_backfill_and_catchup() {
        let cfg = CloudCreditConfig {
            monthly_usd: 100.0,
            reset_day: Some(15),
            reset_time: "00:00".into(),
            reset_tz: "utc".into(),
            valid_months: 12,
            since: None,
        };
        // First run mid-cycle does not fabricate a past grant.
        let mut s = State::default();
        assert!(sync_cloud_credits_in_state(
            &mut s,
            &cfg,
            ts("2026-12-20T12:00:00Z")
        ));
        assert!(s.cloud_credits.is_empty());
        assert!(!sync_cloud_credits_in_state(
            &mut s,
            &cfg,
            ts("2026-12-21T12:00:00Z")
        ));
        // Catch up 2 missed months (Jan 15 and Feb 15).
        assert!(sync_cloud_credits_in_state(
            &mut s,
            &cfg,
            ts("2027-02-20T12:00:00Z")
        ));
        assert_eq!(s.cloud_credits.len(), 2);
        assert!(!sync_cloud_credits_in_state(
            &mut s,
            &cfg,
            ts("2027-02-20T13:00:00Z")
        ));

        // First run on reset day grants today's drop.
        let mut s_today = State::default();
        assert!(sync_cloud_credits_in_state(
            &mut s_today,
            &cfg,
            ts("2026-12-15T10:00:00Z")
        ));
        assert_eq!(s_today.cloud_credits.len(), 1);
        assert!((s_today.cloud_credits[0].amount_usd - 100.0).abs() < 1e-9);
        assert!(!sync_cloud_credits_in_state(
            &mut s_today,
            &cfg,
            ts("2026-12-15T11:00:00Z")
        ));

        // Explicit `since` backfills from `since` through `now`.
        let cfg_since = CloudCreditConfig {
            since: chrono::NaiveDate::from_ymd_opt(2026, 10, 1),
            ..cfg
        };
        let mut s_since = State::default();
        assert!(sync_cloud_credits_in_state(
            &mut s_since,
            &cfg_since,
            ts("2026-12-20T12:00:00Z")
        ));
        assert_eq!(s_since.cloud_credits.len(), 3);
    }

    #[test]
    fn ledger_cache_tails_appends_handles_partial_line_and_resets_on_truncate_or_replace() {
        let dir = TempDir::new("ledger-cache");
        let path = dir.path().join("ledger.jsonl");
        let mut cache = LedgerCache::default();

        assert!(cache.load(&path).unwrap().entries.is_empty());

        append_ledger_entry(&path, &row(1.0)).unwrap();
        assert_eq!(cache.load(&path).unwrap().entries.len(), 1);
        let off1 = cache.offset;
        assert!(off1 > 0);

        // Append second row: committed offset advances without losing first row.
        append_ledger_entry(&path, &row(2.0)).unwrap();
        let led = cache.load(&path).unwrap();
        assert_eq!(led.entries.len(), 2);
        assert!(cache.offset > off1);

        // Append an unterminated torn line: surfaced as bad_lines without advancing offset.
        let committed = cache.offset;
        let mut raw = std::fs::read_to_string(&path).unwrap();
        raw.push_str("{\"ts\":\"2026-12-26");
        std::fs::write(&path, &raw).unwrap();
        let led = cache.load(&path).unwrap();
        assert_eq!(led.entries.len(), 2);
        assert_eq!(led.bad_lines, vec![3]);
        assert_eq!(cache.offset, committed);

        // Appending via append_ledger_entry closes the torn line and logs row 3.
        append_ledger_entry(&path, &row(3.0)).unwrap();
        let led = cache.load(&path).unwrap();
        assert_eq!(led.entries.len(), 3);
        assert_eq!(led.bad_lines, vec![3]);
        assert!(cache.offset > committed);

        // Repair shrinks the file: cache resets and drops bad_lines.
        Ledger::repair(&path).unwrap().unwrap();
        let led = cache.load(&path).unwrap();
        assert_eq!(led.entries.len(), 3);
        assert!(led.bad_lines.is_empty());

        // Atomic replacement (new inode) resets cleanly.
        let replacement = format!("{}\n", serde_json::to_string(&row(9.0)).unwrap());
        write_atomic(&path, replacement.as_bytes()).unwrap();
        let led = cache.load(&path).unwrap();
        assert_eq!(led.entries.len(), 1);
        assert!((led.entries[0].cost_usd - 9.0).abs() < 1e-9);
    }
}
