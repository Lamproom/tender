//! One reading of everything the CLI, the Waybar lamp and the drawer show, so they cannot
//! disagree and none of them can mistake a damaged file for a healthy wallet.

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::Ctx;
use crate::antigravity::{AntigravityStatus, TranscriptScanner, scan_and_sync, scan_and_sync_dirs};
use crate::batch::job::{BatchCache, count_batches};
use crate::config::Config;
use crate::credits::{self, CreditsState, ServiceView, Spend, load_spends, views};
use crate::ledger::{
    Activity, Ledger, LedgerCache, State, WalletSummary, live_markers, summarize_wallet,
    sync_cloud_credits, sync_cloud_credits_in_state,
};
use crate::paths::Paths;
use crate::spend::{SpendState, SpendSummary, summarize as summarize_spend};
use crate::store::FileStamp;

const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub agy: AntigravityStatus,
    pub state: State,
    pub wallet: WalletSummary,
    /// Things the owner should fix. Paid calls are refused while any is present.
    pub problems: Vec<String>,
    /// Monthly credit services from `[credits.*]`, in drawer order.
    pub credits: Vec<ServiceView>,
    /// Credits reported spent at those services (`tender credits spend`), oldest first.
    pub spends: Vec<Spend>,
    /// Damaged credit files. Shown, but they never stop a paid image call.
    pub credit_problems: Vec<String>,
    /// Recurring subscriptions, metered spend, 12-month forecast, and alerts.
    pub spend: SpendSummary,
    /// Damaged spend state file. Shown, never blocks paid image calls.
    pub spend_problems: Vec<String>,
}

fn build_credit_views(
    paths: &Paths,
    cfg: &Config,
    state: &CreditsState,
    spends: &[Spend],
    bad: usize,
    mut problems: Vec<String>,
    now: DateTime<Utc>,
) -> (Vec<ServiceView>, Vec<String>) {
    if bad > 0 {
        problems.push(format!("credits-ledger.jsonl has {bad} unreadable line(s)"));
    }
    let mut views = views(cfg, state, spends, now);
    for v in &mut views {
        v.signed_out = credits::access(&v.reader) == Some(credits::Access::Login)
            && !crate::suno::signed_in(paths);
        if v.signed_out {
            v.login_until = crate::suno::pending_login(paths).map(|w| w.until);
            v.login_pending = v.login_until.is_some();
        }
    }
    (views, problems)
}

fn collect_problems(bad_lines: &[usize], batches_unreadable: usize) -> Vec<String> {
    let mut problems = Vec::new();
    if !bad_lines.is_empty() {
        problems.push(format!(
            "ledger.jsonl has {} unreadable line(s); run `tender ledger --repair`",
            bad_lines.len()
        ));
    }
    if batches_unreadable > 0 {
        problems.push(format!(
            "{batches_unreadable} batch record(s) are unreadable; run `tender doctor`"
        ));
    }
    problems
}

/// Credit services as of `now`. A damaged file is reported, not fatal.
pub fn load_credits(ctx: &Ctx, now: DateTime<Utc>) -> (Vec<ServiceView>, Vec<Spend>, Vec<String>) {
    let mut problems = Vec::new();
    let state = CreditsState::load(&ctx.paths.credits_file()).unwrap_or_else(|e| {
        problems.push(format!("{e:#}"));
        CreditsState::default()
    });
    let (spends, bad) = load_spends(&ctx.paths.credits_ledger_file()).unwrap_or_else(|e| {
        problems.push(format!("{e:#}"));
        (Vec::new(), 0)
    });
    let (views, problems) =
        build_credit_views(&ctx.paths, &ctx.cfg, &state, &spends, bad, problems, now);
    (views, spends, problems)
}

/// Recurring spend summary as of `now`. A damaged `spend.json` is reported, not fatal.
pub fn load_spend(
    ctx: &Ctx,
    wallet: &WalletSummary,
    now: DateTime<Utc>,
) -> (SpendSummary, Vec<String>) {
    let mut problems = Vec::new();
    let state = SpendState::load(&ctx.paths.spend_file()).unwrap_or_else(|e| {
        problems.push(format!("{e:#}"));
        SpendState::default()
    });
    (summarize_spend(&ctx.cfg, &state, wallet, now), problems)
}

pub fn activity(paths: &Paths, now: DateTime<Utc>) -> Activity {
    let (in_flight, marker_usd) = live_markers(&paths.active_dir(), &paths.ledger_file());
    let mut act = count_batches(&paths.batches_dir(), now);
    act.in_flight = in_flight;
    act.reserved_usd += marker_usd;
    act
}

pub fn load_wallet(
    ctx: &Ctx,
    state: &State,
    act: Activity,
    now: DateTime<Utc>,
) -> Result<(WalletSummary, Vec<usize>)> {
    let led = Ledger::load(&ctx.paths.ledger_file())?;
    Ok((
        summarize_wallet(state, &led.entries, &ctx.cfg, now, act),
        led.bad_lines,
    ))
}

impl Snapshot {
    /// Fails when state or the ledger cannot be read at all.
    pub fn load(ctx: &Ctx, scanner: &mut TranscriptScanner, now: DateTime<Utc>) -> Result<Self> {
        let cfg = &ctx.cfg;
        let mut state = State::load(&ctx.paths.state_file(), cfg)?;
        if sync_cloud_credits(ctx, &mut state, now).is_err() {
            sync_cloud_credits_in_state(&mut state, &cfg.cloud_credit, now);
        }
        let agy = scan_and_sync(ctx, scanner, &mut state, now);
        let act = activity(&ctx.paths, now);
        let (wallet, bad_lines) = load_wallet(ctx, &state, act, now)?;
        let problems = collect_problems(&bad_lines, act.batches_unreadable);
        let (credits, spends, credit_problems) = load_credits(ctx, now);
        let (spend, spend_problems) = load_spend(ctx, &wallet, now);
        Ok(Self {
            agy,
            state,
            wallet,
            problems,
            credits,
            spends,
            credit_problems,
            spend,
            spend_problems,
        })
    }
}

#[derive(Debug)]
struct Stamped<T> {
    stamp: Option<FileStamp>,
    value: Result<T, String>,
}

#[derive(Debug)]
struct CachedState {
    stamp: Option<FileStamp>,
    default_deposit_bits: Option<u64>,
    value: Result<State, String>,
}

/// Reusable cache over config, state, incremental ledger tail, batch records, credits,
/// and Antigravity transcripts for long-lived surfaces (`tender bar`, `tender-board`).
#[derive(Debug)]
pub struct SnapshotCache {
    config: Option<Stamped<Config>>,
    state: Option<CachedState>,
    ledger: LedgerCache,
    batches: BatchCache,
    credits: Option<Stamped<CreditsState>>,
    spends: Option<Stamped<(Vec<Spend>, usize)>>,
    spend: Option<Stamped<SpendState>>,
    scanner: TranscriptScanner,
    brain_dirs_cache: Option<(Vec<String>, Instant, Vec<PathBuf>)>,
}

impl Default for SnapshotCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotCache {
    pub fn new() -> Self {
        let mut scanner = TranscriptScanner::default();
        scanner.set_sweep_interval(Some(DEFAULT_SWEEP_INTERVAL));
        Self {
            config: None,
            state: None,
            ledger: LedgerCache::default(),
            batches: BatchCache::default(),
            credits: None,
            spends: None,
            spend: None,
            scanner,
            brain_dirs_cache: None,
        }
    }

    pub fn note_session_dir(&mut self, session_dir: PathBuf) {
        self.scanner.note_session_dir(session_dir);
    }

    pub fn force_transcript_sweep(&mut self) {
        self.scanner.force_full_sweep();
        self.brain_dirs_cache = None;
    }

    pub fn active_transcript_log_dirs(&self, max: usize) -> Vec<PathBuf> {
        self.scanner.active_log_dirs(max)
    }

    pub fn brain_dirs(&mut self, paths: &Paths, extra: &[String]) -> Vec<PathBuf> {
        let fresh = self.brain_dirs_cache.as_ref().is_some_and(|(k, at, _)| {
            k.as_slice() == extra && at.elapsed() < DEFAULT_SWEEP_INTERVAL
        });
        if !fresh {
            let dirs = paths.brain_dirs(extra);
            self.brain_dirs_cache = Some((extra.to_vec(), Instant::now(), dirs));
        }
        self.brain_dirs_cache
            .as_ref()
            .map(|(_, _, d)| d.clone())
            .unwrap_or_default()
    }

    fn load_stamped<T: Clone>(
        slot: &mut Option<Stamped<T>>,
        path: &Path,
        loader: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        let stamp = match std::fs::metadata(path) {
            Ok(meta) => FileStamp::from_meta(&meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let hit = match (slot.as_ref(), stamp) {
            (Some(c), Some(s)) => c.stamp == Some(s),
            (Some(c), None) => c.stamp.is_none() && path_is_missing(path),
            _ => false,
        };
        if !hit {
            let value = loader(path).map_err(|e| format!("{e:#}"));
            *slot = Some(Stamped { stamp, value });
        }
        match slot.as_ref().expect("just filled").value.as_ref() {
            Ok(v) => Ok(v.clone()),
            Err(msg) => Err(anyhow!("{msg}")),
        }
    }

    pub fn cached_config(&mut self, path: &Path) -> Result<Config> {
        Self::load_stamped(&mut self.config, path, Config::load)
    }

    fn load_state(&mut self, path: &Path, cfg: &Config) -> Result<State> {
        let stamp = match std::fs::metadata(path) {
            Ok(meta) => FileStamp::from_meta(&meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let deposit_bits = stamp.is_none().then(|| cfg.default_deposit_usd.to_bits());
        let hit = self.state.as_ref().is_some_and(|c| match (stamp, c.stamp) {
            (Some(cur), Some(prev)) => cur == prev,
            (None, None) => c.default_deposit_bits == deposit_bits,
            _ => false,
        });
        if !hit {
            let value = State::load(path, cfg).map_err(|e| format!("{e:#}"));
            self.state = Some(CachedState {
                stamp,
                default_deposit_bits: deposit_bits,
                value,
            });
        }
        match self.state.as_ref().expect("just filled").value.as_ref() {
            Ok(v) => Ok(v.clone()),
            Err(msg) => Err(anyhow!("{msg}")),
        }
    }

    pub fn load(&mut self, paths: &Paths, now: DateTime<Utc>) -> Result<(Config, Snapshot)> {
        let cfg = self.cached_config(&paths.config_file())?;
        let ctx = Ctx {
            paths: paths.clone(),
            cfg,
        };
        let mut state = self.load_state(&paths.state_file(), &ctx.cfg)?;
        if ctx.cfg.cloud_credit.enabled() {
            match sync_cloud_credits(&ctx, &mut state, now) {
                Ok(true) => self.state = None,
                Ok(false) => {}
                Err(_) => {
                    sync_cloud_credits_in_state(&mut state, &ctx.cfg.cloud_credit, now);
                }
            }
        }
        let prior_learned = state.antigravity_learned;
        let brain_dirs = self.brain_dirs(paths, &ctx.cfg.antigravity_brain_dirs);
        let agy = scan_and_sync_dirs(&ctx, &brain_dirs, &mut self.scanner, &mut state, now);
        if state.antigravity_learned != prior_learned {
            self.state = None;
        }

        let (in_flight, marker_usd) = live_markers(&paths.active_dir(), &paths.ledger_file());
        let mut act = self.batches.count(&paths.batches_dir(), now);
        act.in_flight = in_flight;
        act.reserved_usd += marker_usd;

        let bad_lines = self.ledger.load(&paths.ledger_file())?.bad_lines.clone();
        let wallet = self.ledger.summarize(&state, &ctx.cfg, now, act);
        let problems = collect_problems(&bad_lines, act.batches_unreadable);

        let mut credit_problems = Vec::new();
        let credits_state =
            Self::load_stamped(&mut self.credits, &paths.credits_file(), CreditsState::load)
                .unwrap_or_else(|e| {
                    credit_problems.push(format!("{e:#}"));
                    CreditsState::default()
                });
        let (spends, bad) =
            Self::load_stamped(&mut self.spends, &paths.credits_ledger_file(), load_spends)
                .unwrap_or_else(|e| {
                    credit_problems.push(format!("{e:#}"));
                    (Vec::new(), 0)
                });
        let (credits, credit_problems) = build_credit_views(
            paths,
            &ctx.cfg,
            &credits_state,
            &spends,
            bad,
            credit_problems,
            now,
        );
        let mut spend_problems = Vec::new();
        let spend_state =
            Self::load_stamped(&mut self.spend, &paths.spend_file(), SpendState::load)
                .unwrap_or_else(|e| {
                    spend_problems.push(format!("{e:#}"));
                    SpendState::default()
                });
        let spend = summarize_spend(&ctx.cfg, &spend_state, &wallet, now);

        let snap = Snapshot {
            agy,
            state,
            wallet,
            problems,
            credits,
            spends,
            credit_problems,
            spend,
            spend_problems,
        };
        Ok((ctx.cfg, snap))
    }
}

fn path_is_missing(path: &Path) -> bool {
    matches!(std::fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn damage_is_an_error_or_a_problem_never_a_healthy_default() {
        let dir = TempDir::new("snap");
        let ctx = Ctx {
            paths: Paths::rooted(dir.path()),
            cfg: Default::default(),
        };
        let load = || Snapshot::load(&ctx, &mut TranscriptScanner::default(), Utc::now());
        assert!(load().unwrap().problems.is_empty());

        std::fs::create_dir_all(ctx.paths.batches_dir()).unwrap();
        std::fs::write(ctx.paths.ledger_file(), "{\"ts\":\n").unwrap();
        std::fs::write(ctx.paths.batches_dir().join("x.json"), "{").unwrap();
        assert_eq!(load().unwrap().problems.len(), 2);

        std::fs::write(ctx.paths.state_file(), "{\"api_locked\":true,").unwrap();
        assert!(load().is_err());
    }
}
