//! Local Antigravity transcript scanner for the hidden 5-hour Nano Banana image bucket.

use chrono::{DateTime, Duration, Utc};
use serde::de::{self, IgnoredAny, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::Ctx;
use crate::config::{CapSource, DEFAULT_ANTIGRAVITY_CAP};
use crate::ledger::State;
use crate::store::FileStamp;

/// Minimum images in a 429 window before tender will learn a cap from it.
pub const MIN_LEARNABLE_CAP: u32 = 5;
/// First image must fall this close to `reset_at - window_hours` to treat the 429 window as complete.
const COMPLETE_WINDOW_LEAD_MINS: i64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedCap {
    pub cap: u32,
    /// True when set from a complete 429 window; false when only raised as a lower bound
    /// after usage exceeded the prior cap without hitting 429 yet.
    #[serde(default)]
    pub confirmed: bool,
    /// `reset_at` of the newest complete 429 window already incorporated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_429_reset_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
}

impl LearnedCap {
    pub fn same_cap(&self, other: &Self) -> bool {
        self.cap == other.cap
            && self.confirmed == other.confirmed
            && self.last_429_reset_at == other.last_429_reset_at
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageEvent {
    Generated {
        at: DateTime<Utc>,
    },
    QuotaExhausted {
        at: DateTime<Utc>,
        reset_at: DateTime<Utc>,
        model: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityStatus {
    pub used: u32,
    pub estimated_cap: u32,
    pub cap_source: CapSource,
    pub cap_confirmed: bool,
    /// True when usage reached or passed the base cap in the active window with no 429 yet.
    pub exceeded_estimate: bool,
    pub remaining: u32,
    pub window_start: Option<DateTime<Utc>>,
    pub reset_at: Option<DateTime<Utc>>,
    pub on_cooldown: bool,
    pub cooldown_model: Option<String>,
    pub last_429_at: Option<DateTime<Utc>>,
    pub scanned_files: usize,
}

impl AntigravityStatus {
    pub fn is_low(&self, threshold_pct: u8) -> bool {
        if self.exceeded_estimate {
            return false;
        }
        self.on_cooldown
            || u64::from(self.remaining) * 100
                < u64::from(self.estimated_cap) * u64::from(threshold_pct)
    }
}

const HEAD_BYTES: usize = 64;
const TRANSCRIPT_REL: &str = ".system_generated/logs/transcript.jsonl";

#[derive(Debug, Clone, Copy)]
struct OpenCall {
    at: DateTime<Utc>,
    left: usize,
    mixed: bool,
}

#[derive(Debug, Clone)]
struct CachedTranscript {
    stamp: FileStamp,
    offset: u64,
    head: Vec<u8>,
    open: Option<OpenCall>,
    events: Vec<ImageEvent>,
}

#[derive(Debug, Default)]
pub struct TranscriptScanner {
    cache: HashMap<PathBuf, CachedTranscript>,
    pending_sessions: HashMap<PathBuf, Instant>,
    sweep_interval: Option<std::time::Duration>,
    last_full_sweep: Option<Instant>,
    last_brains: Option<Vec<PathBuf>>,
}

impl TranscriptScanner {
    /// When set, `scan_events` only re-stats cached active transcripts and newly noted
    /// session directories between full `brain/` directory sweeps.
    pub fn set_sweep_interval(&mut self, interval: Option<std::time::Duration>) {
        self.sweep_interval = interval;
    }

    pub fn note_session_dir(&mut self, session_dir: PathBuf) {
        self.pending_sessions.insert(session_dir, Instant::now());
    }

    pub fn force_full_sweep(&mut self) {
        self.last_full_sweep = None;
    }

    /// Parent `.system_generated/logs` directories of the most recently modified cached
    /// transcripts, sorted by path.
    pub fn active_log_dirs(&self, max: usize) -> Vec<PathBuf> {
        let mut items: Vec<(SystemTime, &Path)> = self
            .cache
            .iter()
            .map(|(p, c)| (c.stamp.mtime, p.as_path()))
            .collect();
        items.sort_unstable_by_key(|(mt, _)| std::cmp::Reverse(*mt));
        let mut dirs: Vec<PathBuf> = items
            .into_iter()
            .filter_map(|(_, p)| p.parent().map(Path::to_path_buf))
            .take(max)
            .collect();
        // Ordered by name, so two busy sessions trading places are still the same list.
        dirs.sort_unstable();
        dirs
    }

    fn refresh_transcript(&mut self, path: &Path, stamp: FileStamp) {
        if self.cache.get(path).is_some_and(|c| c.stamp == stamp) {
            return;
        }
        let mut entry = self.cache.remove(path);
        if let Some(updated) = parse_transcript_incremental(path, entry.take()) {
            self.cache.insert(path.to_path_buf(), updated);
        }
    }

    pub fn scan_events(
        &mut self,
        brain_dirs: &[PathBuf],
        now: DateTime<Utc>,
        window_hours: u64,
    ) -> (Vec<ImageEvent>, usize) {
        // Windows are chained from the first image seen, so look back over several of them.
        let lookback = Duration::hours((window_hours.saturating_mul(4)).max(48) as i64);
        let cutoff = now - lookback;
        let mut all_events = Vec::new();
        let mut scanned_files = 0usize;

        let full_sweep_due = match self.sweep_interval {
            None => true,
            Some(interval) => {
                self.last_full_sweep.is_none_or(|t| t.elapsed() >= interval)
                    || self.last_brains.as_deref() != Some(brain_dirs)
            }
        };

        if full_sweep_due {
            let mut seen_paths = HashSet::new();
            for brain in brain_dirs {
                let Ok(entries) = std::fs::read_dir(brain) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let transcript = entry.path().join(TRANSCRIPT_REL);
                    let Ok(meta) = std::fs::metadata(&transcript) else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let Some(stamp) = FileStamp::from_meta(&meta) else {
                        continue;
                    };
                    let mtime_utc: DateTime<Utc> = stamp.mtime.into();
                    if mtime_utc < cutoff {
                        continue;
                    }
                    scanned_files += 1;
                    seen_paths.insert(transcript.clone());
                    self.pending_sessions.remove(&entry.path());
                    self.refresh_transcript(&transcript, stamp);
                    if let Some(cached) = self.cache.get(&transcript) {
                        all_events.extend(cached.events.iter().cloned());
                    }
                }
            }
            self.cache.retain(|k, _| seen_paths.contains(k));
            if let Some(interval) = self.sweep_interval {
                self.pending_sessions
                    .retain(|_, added| added.elapsed() < interval);
            } else {
                self.pending_sessions.clear();
            }
            self.last_full_sweep = Some(Instant::now());
            self.last_brains = Some(brain_dirs.to_vec());
        } else {
            let interval = self.sweep_interval.unwrap_or_default();
            let cached_paths: Vec<PathBuf> = self.cache.keys().cloned().collect();
            let mut seen_paths = HashSet::with_capacity(cached_paths.len());
            for transcript in cached_paths {
                let Ok(meta) = std::fs::metadata(&transcript) else {
                    self.cache.remove(&transcript);
                    continue;
                };
                if !meta.is_file() {
                    self.cache.remove(&transcript);
                    continue;
                }
                let Some(stamp) = FileStamp::from_meta(&meta) else {
                    self.cache.remove(&transcript);
                    continue;
                };
                let mtime_utc: DateTime<Utc> = stamp.mtime.into();
                if mtime_utc < cutoff {
                    self.cache.remove(&transcript);
                    continue;
                }
                scanned_files += 1;
                seen_paths.insert(transcript.clone());
                self.refresh_transcript(&transcript, stamp);
                if let Some(cached) = self.cache.get(&transcript) {
                    all_events.extend(cached.events.iter().cloned());
                }
            }
            let pending: Vec<(PathBuf, Instant)> = self
                .pending_sessions
                .iter()
                .map(|(p, t)| (p.clone(), *t))
                .collect();
            for (session_dir, added) in pending {
                let transcript = session_dir.join(TRANSCRIPT_REL);
                if let Ok(meta) = std::fs::metadata(&transcript)
                    && meta.is_file()
                    && let Some(stamp) = FileStamp::from_meta(&meta)
                {
                    let mtime_utc: DateTime<Utc> = stamp.mtime.into();
                    if mtime_utc >= cutoff {
                        self.pending_sessions.remove(&session_dir);
                        if seen_paths.insert(transcript.clone()) {
                            scanned_files += 1;
                            self.refresh_transcript(&transcript, stamp);
                            if let Some(cached) = self.cache.get(&transcript) {
                                all_events.extend(cached.events.iter().cloned());
                            }
                        }
                        continue;
                    }
                }
                if added.elapsed() >= interval {
                    self.pending_sessions.remove(&session_dir);
                }
            }
        }

        (all_events, scanned_files)
    }

    pub fn scan(
        &mut self,
        brain_dirs: &[PathBuf],
        now: DateTime<Utc>,
        window_hours: u64,
        estimated_cap: u32,
    ) -> AntigravityStatus {
        let (all_events, scanned_files) = self.scan_events(brain_dirs, now, window_hours);
        evaluate_window(&all_events, now, window_hours, estimated_cap, scanned_files)
    }
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Extract a quoted string field value from a potentially escaped JSON snippet inside an error string.
fn extract_embedded_json_string(haystack: &str, key: &str) -> Option<String> {
    for needle in [format!("\"{key}\""), format!("\\\"{key}\\\"")] {
        let mut search_from = 0;
        while let Some(pos) = haystack[search_from..].find(&needle) {
            let after_key = &haystack[search_from + pos + needle.len()..];
            if let Some(colon) = after_key.find(':') {
                let rest = after_key[colon + 1..].trim_start();
                let unescaped = rest.strip_prefix("\\\"").or_else(|| rest.strip_prefix('"'));
                if let Some(body) = unescaped {
                    let end = body.find("\\\"").or_else(|| body.find('"'));
                    if let Some(e) = end {
                        let candidate = &body[..e];
                        if !candidate.is_empty() {
                            return Some(candidate.to_string());
                        }
                    }
                }
            }
            search_from += pos + needle.len();
        }
    }
    None
}

/// Deserialize an optional JSON string, skipping non-string values instead of failing the line.
fn opt_str<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptStr;

    impl<'de> Visitor<'de> for OptStr {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string or ignored JSON value")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    de.deserialize_any(OptStr)
}

#[derive(Deserialize)]
struct ToolCall {
    #[serde(default, deserialize_with = "opt_str")]
    name: Option<String>,
}

fn opt_tool_calls<'de, D>(de: D) -> Result<Option<Vec<ToolCall>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptCalls;

    impl<'de> Visitor<'de> for OptCalls {
        type Value = Option<Vec<ToolCall>>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a tool_calls array or ignored JSON value")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<ToolCall>()? {
                out.push(item);
            }
            Ok(Some(out))
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    de.deserialize_any(OptCalls)
}

#[derive(Deserialize)]
struct TranscriptLine {
    #[serde(rename = "type", default, deserialize_with = "opt_str")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "opt_str")]
    status: Option<String>,
    #[serde(default, deserialize_with = "opt_str")]
    created_at: Option<String>,
    #[serde(default, deserialize_with = "opt_tool_calls")]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, deserialize_with = "opt_str")]
    content: Option<String>,
    #[serde(default, deserialize_with = "opt_str")]
    error: Option<String>,
}

/// How many `generate_image` calls a line makes, and whether it makes any other call.
fn image_calls(line: &str, entry: &TranscriptLine) -> (usize, bool) {
    if let Some(arr) = &entry.tool_calls {
        let n = arr
            .iter()
            .filter(|tc| tc.name.as_deref() == Some("generate_image"))
            .count();
        return (n, n < arr.len());
    }
    (usize::from(line.contains("\"generate_image\"")), false)
}

fn quota_event(at: DateTime<Utc>, line: &str, entry: &TranscriptLine) -> Option<ImageEvent> {
    let blob = entry
        .error
        .as_deref()
        .or(entry.content.as_deref())
        .unwrap_or(line);
    if !blob.contains("QUOTA_EXHAUSTED") {
        return None;
    }
    let reset_at = extract_embedded_json_string(blob, "quotaResetTimeStamp")
        .as_deref()
        .and_then(parse_rfc3339_utc)?;
    Some(ImageEvent::QuotaExhausted {
        at,
        reset_at,
        model: extract_embedded_json_string(blob, "model")
            .unwrap_or_else(|| "gemini-3.1-flash-image".to_string()),
    })
}

fn parse_transcript_line(line: &str, open: &mut Option<OpenCall>, events: &mut Vec<ImageEvent>) {
    if open.is_none() && !line.contains("\"generate_image\"") {
        return;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(entry) = serde_json::from_str::<TranscriptLine>(trimmed) else {
        return;
    };
    if entry.kind.as_deref() == Some("PLANNER_RESPONSE") {
        let (calls, mixed) = image_calls(trimmed, &entry);
        *open = entry
            .created_at
            .as_deref()
            .and_then(parse_rfc3339_utc)
            .filter(|_| calls > 0)
            .map(|at| OpenCall {
                at,
                left: calls,
                mixed,
            });
        return;
    }
    let Some(call) = open.as_mut() else {
        return;
    };
    match entry.status.as_deref() {
        Some("ERROR") => {
            call.left -= 1;
            events.extend(quota_event(call.at, trimmed, &entry));
        }
        Some("DONE") => {
            let image = !call.mixed
                || entry
                    .content
                    .as_deref()
                    .is_some_and(|c| c.contains("Generated image"));
            if image {
                call.left -= 1;
                events.push(ImageEvent::Generated { at: call.at });
            }
        }
        Some("INVALID") => call.left -= 1,
        _ => {}
    }
    if call.left == 0 {
        *open = None;
    }
}

/// A planner line makes one or more calls; their results follow it, one `GENERIC` line each,
/// up to the next planner line. Only a result that is `DONE` used quota.
pub fn parse_transcript_str(raw: &str) -> Vec<ImageEvent> {
    let mut events = Vec::new();
    let mut open = None;
    for line in raw.lines() {
        parse_transcript_line(line, &mut open, &mut events);
    }
    events
}

fn parse_transcript_incremental(
    path: &Path,
    prior: Option<CachedTranscript>,
) -> Option<CachedTranscript> {
    let mut file = File::open(path).ok()?;
    let stamp = FileStamp::from_meta(&file.metadata().ok()?)?;
    let mut state = match prior {
        Some(prev)
            if prev.stamp.same_file(&stamp)
                && stamp.len >= prev.offset
                && stamp.len >= prev.head.len() as u64 =>
        {
            let head_ok = if prev.head.is_empty() {
                true
            } else {
                let mut prefix = [0u8; HEAD_BYTES];
                let n = prev.head.len();
                file.seek(SeekFrom::Start(0)).is_ok()
                    && file.read_exact(&mut prefix[..n]).is_ok()
                    && prefix[..n] == prev.head[..]
            };
            if head_ok {
                CachedTranscript { stamp, ..prev }
            } else {
                CachedTranscript {
                    stamp,
                    offset: 0,
                    head: Vec::new(),
                    open: None,
                    events: Vec::new(),
                }
            }
        }
        _ => CachedTranscript {
            stamp,
            offset: 0,
            head: Vec::new(),
            open: None,
            events: Vec::new(),
        },
    };

    if file.seek(SeekFrom::Start(state.offset)).is_err() {
        return None;
    }
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                // Do not advance past an incomplete trailing line without a newline.
                if !line.ends_with('\n') {
                    break;
                }
                if state.offset == state.head.len() as u64 && state.head.len() < HEAD_BYTES {
                    let take = (HEAD_BYTES - state.head.len()).min(line.len());
                    state.head.extend_from_slice(&line.as_bytes()[..take]);
                }
                state.offset += n as u64;
                parse_transcript_line(&line, &mut state.open, &mut state.events);
            }
            Err(_) => break,
        }
    }
    Some(state)
}

fn chain_windows(
    generated_ts: &[DateTime<Utc>],
    resets: &[DateTime<Utc>],
    window: Duration,
) -> Vec<(DateTime<Utc>, DateTime<Utc>, u32)> {
    let mut windows: Vec<(DateTime<Utc>, DateTime<Utc>, u32)> = Vec::new();
    for &ts in generated_ts {
        if let Some((_, w_end, count)) = windows.last_mut()
            && ts < *w_end
        {
            *count += 1;
            continue;
        }
        let chained = ts + window;
        let end = resets
            .iter()
            .find(|r| **r > ts)
            .map_or(chained, |r| chained.min(*r));
        windows.push((ts, end, 1));
    }
    windows
}

/// Update the learned 5-hour cap from complete 429 windows and non-429 usage above the prior cap.
pub fn learn_cap(
    events: &[ImageEvent],
    window_hours: u64,
    default_cap: u32,
    prior: Option<LearnedCap>,
    now: DateTime<Utc>,
) -> Option<LearnedCap> {
    let window = Duration::hours(window_hours as i64);
    let mut generated_ts: Vec<DateTime<Utc>> = events
        .iter()
        .filter_map(|e| match e {
            ImageEvent::Generated { at } => Some(*at),
            _ => None,
        })
        .collect();
    generated_ts.sort();

    let mut resets: Vec<DateTime<Utc>> = events
        .iter()
        .filter_map(|e| match e {
            ImageEvent::QuotaExhausted { reset_at, .. } => Some(*reset_at),
            _ => None,
        })
        .collect();
    resets.sort();
    resets.dedup();

    let lead = Duration::minutes(COMPLETE_WINDOW_LEAD_MINS);
    let mut best: Option<(DateTime<Utc>, u32)> = None;
    for &reset_at in &resets {
        let window_start = reset_at - window;
        let count_from = window_start - Duration::minutes(2);
        let in_win: Vec<DateTime<Utc>> = generated_ts
            .iter()
            .copied()
            .filter(|ts| *ts >= count_from && *ts <= reset_at)
            .collect();
        if in_win.len() >= MIN_LEARNABLE_CAP as usize && in_win[0] <= window_start + lead {
            best = Some((reset_at, in_win.len() as u32));
        }
    }

    let mut candidate = match best {
        Some((best_reset_at, best_used))
            if prior
                .and_then(|p| p.last_429_reset_at)
                .is_none_or(|prev| best_reset_at > prev) =>
        {
            Some(LearnedCap {
                cap: best_used,
                confirmed: true,
                last_429_reset_at: Some(best_reset_at),
                observed_at: now,
            })
        }
        _ => prior,
    };

    let waterline = candidate.and_then(|c| c.last_429_reset_at);
    let max_used = chain_windows(&generated_ts, &resets, window)
        .into_iter()
        .filter(|(w_start, _, _)| waterline.is_none_or(|wl| *w_start >= wl))
        .map(|(_, _, used)| used)
        .max()
        .unwrap_or(0);

    let baseline = candidate.map(|c| c.cap).unwrap_or(default_cap);
    if max_used > baseline {
        candidate = Some(LearnedCap {
            cap: max_used,
            confirmed: false,
            last_429_reset_at: candidate.and_then(|c| c.last_429_reset_at),
            observed_at: now,
        });
    }

    candidate
}

pub fn evaluate_window_with_source(
    events: &[ImageEvent],
    now: DateTime<Utc>,
    window_hours: u64,
    default_cap: u32,
    cap_source: CapSource,
    cap_confirmed: bool,
    scanned_files: usize,
) -> AntigravityStatus {
    let window = Duration::hours(window_hours as i64);

    let active_429 = events
        .iter()
        .filter_map(|e| match e {
            ImageEvent::QuotaExhausted {
                at,
                reset_at,
                model,
            } if *reset_at > now => Some((*at, *reset_at, model.clone())),
            _ => None,
        })
        .max_by_key(|(_, reset_at, _)| *reset_at);

    let mut generated_ts: Vec<DateTime<Utc>> = events
        .iter()
        .filter_map(|e| match e {
            ImageEvent::Generated { at } => Some(*at),
            _ => None,
        })
        .collect();
    generated_ts.sort();

    if let Some((last_429_at, reset_at, cooldown_model)) = active_429 {
        let window_start = reset_at - window;
        let count_from = window_start - Duration::minutes(2);
        let used = generated_ts
            .iter()
            .filter(|ts| **ts >= count_from && **ts <= reset_at)
            .count() as u32;
        let cap = default_cap.max(used);
        return AntigravityStatus {
            used,
            estimated_cap: cap,
            cap_source,
            cap_confirmed,
            exceeded_estimate: false,
            remaining: 0,
            window_start: Some(window_start),
            reset_at: Some(reset_at),
            on_cooldown: true,
            cooldown_model: Some(cooldown_model),
            last_429_at: Some(last_429_at),
            scanned_files,
        };
    }

    // A reset the API announced ends the window it falls in, whatever the chain of guesses says.
    let mut resets: Vec<DateTime<Utc>> = events
        .iter()
        .filter_map(|e| match e {
            ImageEvent::QuotaExhausted { reset_at, .. } => Some(*reset_at),
            _ => None,
        })
        .collect();
    resets.sort();

    if let Some((w_start, w_end, used)) = chain_windows(&generated_ts, &resets, window)
        .into_iter()
        .last()
        && now >= w_start
        && now < w_end
    {
        let cap = default_cap.max(used);
        let exceeded_estimate = used >= default_cap && used > 0;
        return AntigravityStatus {
            used,
            estimated_cap: cap,
            cap_source,
            cap_confirmed,
            exceeded_estimate,
            remaining: cap.saturating_sub(used),
            window_start: Some(w_start),
            reset_at: Some(w_end),
            on_cooldown: false,
            cooldown_model: None,
            last_429_at: None,
            scanned_files,
        };
    }

    AntigravityStatus {
        used: 0,
        estimated_cap: default_cap,
        cap_source,
        cap_confirmed,
        exceeded_estimate: false,
        remaining: default_cap,
        window_start: None,
        reset_at: None,
        on_cooldown: false,
        cooldown_model: None,
        last_429_at: None,
        scanned_files,
    }
}

pub fn evaluate_window(
    events: &[ImageEvent],
    now: DateTime<Utc>,
    window_hours: u64,
    default_cap: u32,
    scanned_files: usize,
) -> AntigravityStatus {
    evaluate_window_with_source(
        events,
        now,
        window_hours,
        default_cap,
        CapSource::Default,
        false,
        scanned_files,
    )
}

/// Scan local transcripts, persist any newly learned 5-hour cap to `state.json` (best-effort,
/// never failing read-only callers), and evaluate the current window.
pub fn scan_and_sync(
    ctx: &Ctx,
    scanner: &mut TranscriptScanner,
    state: &mut State,
    now: DateTime<Utc>,
) -> AntigravityStatus {
    let brain_dirs = ctx.paths.brain_dirs(&ctx.cfg.antigravity_brain_dirs);
    scan_and_sync_dirs(ctx, &brain_dirs, scanner, state, now)
}

/// Same as [`scan_and_sync`], using caller-supplied (e.g. cached) Antigravity brain directories.
pub fn scan_and_sync_dirs(
    ctx: &Ctx,
    brain_dirs: &[PathBuf],
    scanner: &mut TranscriptScanner,
    state: &mut State,
    now: DateTime<Utc>,
) -> AntigravityStatus {
    let (events, scanned_files) =
        scanner.scan_events(brain_dirs, now, ctx.cfg.antigravity_window_hours);
    let new_learned = learn_cap(
        &events,
        ctx.cfg.antigravity_window_hours,
        DEFAULT_ANTIGRAVITY_CAP,
        state.antigravity_learned,
        now,
    );
    let changed = match (state.antigravity_learned, new_learned) {
        (Some(a), Some(b)) => !a.same_cap(&b),
        (None, None) => false,
        _ => true,
    };
    let effective_learned = if changed {
        match State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
            let fresh = learn_cap(
                &events,
                ctx.cfg.antigravity_window_hours,
                DEFAULT_ANTIGRAVITY_CAP,
                s.antigravity_learned,
                now,
            );
            s.antigravity_learned = fresh;
            fresh
        }) {
            Ok((_saved, fresh)) => {
                state.antigravity_learned = fresh;
                fresh
            }
            Err(_) => new_learned,
        }
    } else {
        state.antigravity_learned
    };
    let (base_cap, cap_source) = ctx.cfg.antigravity_cap(effective_learned.map(|l| l.cap));
    let cap_confirmed = matches!(cap_source, CapSource::Config)
        || (matches!(cap_source, CapSource::Learned)
            && effective_learned.is_some_and(|l| l.confirmed));
    evaluate_window_with_source(
        &events,
        now,
        ctx.cfg.antigravity_window_hours,
        base_cap,
        cap_source,
        cap_confirmed,
        scanned_files,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_429_and_success_transcripts() {
        let sample = r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","created_at":"2026-11-29T14:16:30Z"}
{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-29T14:16:38Z","tool_calls":[{"name":"generate_image","args":{}}]}
{"step_index":2,"type":"GENERIC","status":"DONE","created_at":"2026-11-29T14:16:45Z","content":"ok"}
{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-29T16:06:13Z","tool_calls":[{"name":"generate_image","args":{}}]}
{"step_index":4,"type":"GENERIC","status":"ERROR","created_at":"2026-11-29T16:06:21Z","error":"429 Too Many Requests, body: {\"error\":{\"details\":[{\"metadata\":{\"model\":\"gemini-3.1-flash-image\",\"quotaResetTimeStamp\":\"2026-11-29T19:16:42Z\"}}],\"reason\":\"QUOTA_EXHAUSTED\"}}"}
"#;
        let events = parse_transcript_str(sample);
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], ImageEvent::Generated { .. }));
        match &events[1] {
            ImageEvent::QuotaExhausted {
                reset_at, model, ..
            } => {
                assert_eq!(reset_at.to_rfc3339(), "2026-11-29T19:16:42+00:00");
                assert_eq!(model, "gemini-3.1-flash-image");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let during_cd = parse_rfc3339_utc("2026-11-29T17:00:00Z").unwrap();
        let st = evaluate_window(&events, during_cd, 5, 107, 1);
        assert!(st.on_cooldown);
        assert_eq!(st.used, 1);
        assert_eq!(st.remaining, 0);
        assert_eq!(
            st.reset_at.unwrap().to_rfc3339(),
            "2026-11-29T19:16:42+00:00"
        );

        let after_cd = parse_rfc3339_utc("2026-11-29T19:17:00Z").unwrap();
        let st2 = evaluate_window(&events, after_cd, 5, 107, 1);
        assert!(!st2.on_cooldown);
        assert_eq!(st2.used, 0);
        assert_eq!(st2.remaining, 107);
        assert!(st2.reset_at.is_none());
    }

    #[test]
    fn active_5h_window_tracks_remaining_until_rollover() {
        let t0 = parse_rfc3339_utc("2026-11-29T14:00:00Z").unwrap();
        let events = vec![
            ImageEvent::Generated { at: t0 },
            ImageEvent::Generated {
                at: t0 + Duration::minutes(20),
            },
            ImageEvent::Generated {
                at: t0 + Duration::minutes(40),
            },
        ];
        let st = evaluate_window(&events, t0 + Duration::hours(2), 5, 107, 1);
        assert!(!st.on_cooldown);
        assert_eq!(st.used, 3);
        assert_eq!(st.remaining, 104);
        assert_eq!(st.reset_at, Some(t0 + Duration::hours(5)));

        let rolled = evaluate_window(&events, t0 + Duration::hours(5), 5, 107, 1);
        assert_eq!(rolled.used, 0);
        assert_eq!(rolled.remaining, 107);
        assert!(rolled.reset_at.is_none());
    }

    #[test]
    fn every_parallel_call_counts_and_rejected_ones_do_not() {
        let call = |n: usize| {
            let calls = vec![r#"{"name":"generate_image","args":{}}"#; n].join(",");
            format!(
                r#"{{"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T02:55:51Z","tool_calls":[{calls}]}}"#
            )
        };
        let result = |status: &str| {
            format!(
                r#"{{"type":"GENERIC","status":"{status}","content":"Generated image is saved at x"}}"#
            )
        };
        let count = |lines: &[String]| parse_transcript_str(&lines.join("\n")).len();

        assert_eq!(
            count(&[call(3), result("DONE"), result("DONE"), result("DONE")]),
            3
        );
        assert_eq!(count(&[call(1), result("INVALID")]), 0);
        assert_eq!(count(&[call(1)]), 0, "still running");
        // Later results belong to other calls.
        assert_eq!(count(&[call(1), result("DONE"), result("DONE")]), 1);
        assert_eq!(count(&[call(0), result("DONE")]), 0);
        // With another tool called alongside, only image results count.
        let mixed = r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-30T02:55:51Z","tool_calls":[{"name":"view"},{"name":"generate_image"}]}"#.to_string();
        let other = r#"{"type":"GENERIC","status":"DONE","content":"file text"}"#.to_string();
        assert_eq!(count(&[mixed, other, result("DONE")]), 1);
    }

    #[test]
    fn an_announced_reset_ends_the_window() {
        let t0 = parse_rfc3339_utc("2026-11-29T14:00:00Z").unwrap();
        let reset = t0 + Duration::hours(4);
        // The true window began an hour before the first image this scan can see.
        let mut events: Vec<ImageEvent> = (0..100)
            .map(|i| ImageEvent::Generated {
                at: t0 + Duration::minutes(i),
            })
            .collect();
        events.push(ImageEvent::QuotaExhausted {
            at: t0 + Duration::hours(2),
            reset_at: reset,
            model: "m".into(),
        });
        for i in 1..8 {
            events.push(ImageEvent::Generated {
                at: reset + Duration::minutes(i),
            });
        }
        let st = evaluate_window(&events, reset + Duration::minutes(20), 5, 107, 1);
        assert_eq!((st.used, st.remaining), (7, 100));
    }

    #[test]
    fn scanning_rereads_changed_transcripts_and_skips_old_ones() {
        let dir = crate::testing::TempDir::new("scan");
        let write = |session: &str, n: usize| {
            let logs = dir.path().join(session).join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            let now = Utc::now().to_rfc3339();
            let one = format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{now}\",\"tool_calls\":[{{\"name\":\"generate_image\"}}]}}\n{{\"type\":\"GENERIC\",\"status\":\"DONE\"}}\n"
            );
            let p = logs.join("transcript.jsonl");
            std::fs::write(&p, one.repeat(n)).unwrap();
            p
        };
        let mut scanner = TranscriptScanner::default();
        let mut used = || {
            scanner
                .scan(&[dir.path().to_path_buf()], Utc::now(), 5, 107)
                .used
        };
        write("a", 2);
        assert_eq!(used(), 2);
        assert_eq!(used(), 2);
        write("a", 5);
        assert_eq!(used(), 5);
        let old = write("b", 9);
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(90 * 3600))
            .unwrap();
        assert_eq!(used(), 5);
    }

    fn complete_429(start: DateTime<Utc>, count: usize, reset: DateTime<Utc>) -> Vec<ImageEvent> {
        let mut events: Vec<ImageEvent> = (0..count)
            .map(|i| ImageEvent::Generated {
                at: start + Duration::seconds(i as i64 * 10),
            })
            .collect();
        events.push(ImageEvent::QuotaExhausted {
            at: start + Duration::seconds(count as i64 * 10),
            reset_at: reset,
            model: "gemini-3.1-flash-image".into(),
        });
        events
    }

    #[test]
    fn learns_higher_and_lower_caps_from_complete_429_windows_idempotently() {
        let t0 = parse_rfc3339_utc("2026-12-01T10:00:00Z").unwrap();
        let reset1 = t0 + Duration::hours(5);
        let events1 = complete_429(t0, 408, reset1);
        let l1 = learn_cap(&events1, 5, 107, None, reset1 + Duration::minutes(1)).unwrap();
        assert_eq!(l1.cap, 408);
        assert!(l1.confirmed);
        assert_eq!(l1.last_429_reset_at, Some(reset1));

        // Re-running on the same 429 window produces the same cap.
        let l1_again =
            learn_cap(&events1, 5, 107, Some(l1), reset1 + Duration::minutes(5)).unwrap();
        assert!(l1.same_cap(&l1_again));

        // A newer complete 429 window after a downgrade lowers the cap.
        let t1 = reset1 + Duration::hours(1);
        let reset2 = t1 + Duration::hours(5);
        let events2 = complete_429(t1, 102, reset2);
        let l2 = learn_cap(&events2, 5, 107, Some(l1), reset2 + Duration::minutes(1)).unwrap();
        assert_eq!(l2.cap, 102);
        assert!(l2.confirmed);
        assert_eq!(l2.last_429_reset_at, Some(reset2));
    }

    #[test]
    fn ignores_incomplete_429_windows() {
        let t0 = parse_rfc3339_utc("2026-12-01T10:00:00Z").unwrap();
        let reset = t0 + Duration::hours(5);
        let prior = LearnedCap {
            cap: 200,
            confirmed: true,
            last_429_reset_at: Some(t0 - Duration::hours(1)),
            observed_at: t0 - Duration::hours(1),
        };
        // Too few images.
        let few = complete_429(t0, 3, reset);
        assert_eq!(learn_cap(&few, 5, 107, Some(prior), reset), Some(prior));
        // Started two hours into the 5-hour window (partial / cross-device).
        let late = complete_429(t0 + Duration::hours(2), 30, reset);
        assert_eq!(learn_cap(&late, 5, 107, Some(prior), reset), Some(prior));
        // Cooldown itself still triggers even for an incomplete 429 window.
        let st = evaluate_window(&late, t0 + Duration::hours(3), 5, 200, 1);
        assert!(st.on_cooldown);
        assert_eq!(st.remaining, 0);
    }

    #[test]
    fn non_429_usage_raises_floor_and_exceeded_estimate_is_not_low() {
        let t0 = parse_rfc3339_utc("2026-12-01T10:00:00Z").unwrap();
        let events: Vec<ImageEvent> = (0..150)
            .map(|i| ImageEvent::Generated {
                at: t0 + Duration::seconds(i * 10),
            })
            .collect();
        let l1 = learn_cap(&events, 5, 107, None, t0 + Duration::hours(1)).unwrap();
        assert_eq!(l1.cap, 150);
        assert!(!l1.confirmed);
        assert_eq!(l1.last_429_reset_at, None);

        // Against a 107 base cap, 150 used without a 429 marks exceeded_estimate and is not low.
        let st = evaluate_window(&events, t0 + Duration::hours(1), 5, 107, 1);
        assert!(st.exceeded_estimate);
        assert_eq!(st.remaining, 0);
        assert!(!st.is_low(20));

        // A later complete 429 confirms the higher cap.
        let reset = t0 + Duration::hours(5);
        let mut confirmed_events = events;
        for i in 150..210 {
            confirmed_events.push(ImageEvent::Generated {
                at: t0 + Duration::seconds(i * 10),
            });
        }
        confirmed_events.push(ImageEvent::QuotaExhausted {
            at: t0 + Duration::hours(2),
            reset_at: reset,
            model: "gemini-3.1-flash-image".into(),
        });
        let l2 = learn_cap(
            &confirmed_events,
            5,
            107,
            Some(l1),
            reset + Duration::minutes(1),
        )
        .unwrap();
        assert_eq!(l2.cap, 210);
        assert!(l2.confirmed);
        assert_eq!(l2.last_429_reset_at, Some(reset));
    }

    #[test]
    fn incremental_scanner_handles_append_partial_lines_truncation_and_fast_skip() {
        let dir = crate::testing::TempDir::new("scan-inc");
        let logs = dir.path().join("s1/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let p = logs.join("transcript.jsonl");
        let t0 = "2026-12-26T12:00:00Z";
        let now = parse_rfc3339_utc("2026-12-26T12:10:00Z").unwrap();
        let call = format!(
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{t0}\",\"tool_calls\":[{{\"name\":\"generate_image\"}}]}}\n"
        );
        let done = "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"ok\"}\n";
        let noise = "not valid json and no tool call\n";
        let other_planner = "{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-26T12:01:00Z\",\"tool_calls\":[{\"name\":\"read_file\"}]}\n";

        // Start with noise, one complete call+done, and a partial trailing line without newline.
        let mut raw = format!("{noise}{call}{done}{call}");
        raw.push_str("{\"type\":\"GENERIC\",\"status\":\"DO");
        std::fs::write(&p, &raw).unwrap();

        let mut scanner = TranscriptScanner::default();
        let st = scanner.scan(&[dir.path().to_path_buf()], now, 5, 107);
        assert_eq!(st.used, 1, "incomplete trailing line must not be parsed");
        let first_offset = scanner.cache.get(&p).unwrap().offset;
        assert_eq!(
            first_offset,
            (noise.len() + call.len() + done.len() + call.len()) as u64
        );

        // Complete the trailing line and verify the open call carried across the incremental read.
        raw.push_str("NE\",\"content\":\"ok\"}\n");
        std::fs::write(&p, &raw).unwrap();
        let st = scanner.scan(&[dir.path().to_path_buf()], now, 5, 107);
        assert_eq!(st.used, 2);

        // A non-generate_image PLANNER_RESPONSE closes an open image call, and a later DONE is ignored.
        raw.push_str(&call);
        raw.push_str(other_planner);
        raw.push_str(done);
        std::fs::write(&p, &raw).unwrap();
        let st = scanner.scan(&[dir.path().to_path_buf()], now, 5, 107);
        assert_eq!(st.used, 2);

        // Truncating the file resets incremental state instead of keeping stale events.
        let shorter = format!("{call}{done}");
        std::fs::write(&p, &shorter).unwrap();
        let st = scanner.scan(&[dir.path().to_path_buf()], now, 5, 107);
        assert_eq!(st.used, 1);

        // Non-string content/error fields do not abort parsing of a valid GENERIC result.
        let non_str = format!(
            "{call}{{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":{{\"ok\":true}}}}\n"
        );
        assert_eq!(parse_transcript_str(&non_str).len(), 1);
    }

    #[test]
    fn fast_sweep_tracks_noted_session_dirs_between_full_sweeps() {
        let dir = crate::testing::TempDir::new("scan-fast");
        let now = Utc::now();
        let ts = now.to_rfc3339();
        let write_session = |name: &str| {
            let session = dir.path().join(name);
            let logs = session.join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            let line = format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{ts}\",\"tool_calls\":[{{\"name\":\"generate_image\"}}]}}\n{{\"type\":\"GENERIC\",\"status\":\"DONE\"}}\n"
            );
            std::fs::write(logs.join("transcript.jsonl"), line).unwrap();
            session
        };
        write_session("a");
        let mut scanner = TranscriptScanner::default();
        scanner.set_sweep_interval(Some(std::time::Duration::from_secs(300)));
        assert_eq!(
            scanner.scan(&[dir.path().to_path_buf()], now, 5, 107).used,
            1
        );

        let b = write_session("b");
        // Without notification or sweep, the fast path does not discover `b`.
        assert_eq!(
            scanner.scan(&[dir.path().to_path_buf()], now, 5, 107).used,
            1
        );
        // Once notified, `b` is picked up immediately without a full sweep.
        scanner.note_session_dir(b);
        assert_eq!(
            scanner.scan(&[dir.path().to_path_buf()], now, 5, 107).used,
            2
        );
    }
}
