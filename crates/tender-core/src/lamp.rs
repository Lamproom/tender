//! Waybar lamp builder (`one JSON object per line`).

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{ANTIGRAVITY, AlertOn, Config, NotifyMode};
use crate::credits::{
    Empty, Freshness, Outage, ServiceView, compact, format_wait, format_when, outages, thousands,
};
use crate::ledger::WalletSummary;
use crate::snapshot::Snapshot;
use crate::spend::AlertSeverity;

/// Monochrome spark glyph (Nerd Font `nf-md-star_four_points`, `U+F0AE2`) and reset loop (`nf-md-refresh`, `U+F0450`).
pub const SPARK: &str = "\u{f0ae2}";
pub const RESET_GLYPH: &str = "\u{f0450}";

/// One service as a fuel tank, for a bar that draws them (Gantry).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tank {
    pub label: String,
    /// 0 to 1, of the meter that decides when this service counts as empty.
    pub fill: f64,
    /// `ok`, `low`, `out`, `stale` (an old or assumed reading) or `unknown` (nothing to draw).
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Lamp {
    pub text: String,
    pub alt: String,
    pub class: String,
    pub tooltip: String,
    #[serde(default)]
    pub tanks: Vec<Tank>,
    /// The API kill switch, whatever else the lamp is saying.
    #[serde(default)]
    pub locked: bool,
}

/// Antigravity first, then every configured credit service in drawer order.
fn tanks(snap: &Snapshot, cfg: &Config) -> Vec<Tank> {
    let tank = |label: String, fill: f64, status: &str| Tank {
        label,
        fill: (fill.clamp(0.0, 1.0) * 1000.0).round() / 1000.0,
        status: status.into(),
    };
    let share = |left: Option<u64>, limit: Option<u64>| match (left, limit) {
        (Some(l), Some(m)) if m > 0 => Some(l as f64 / m as f64),
        _ => None,
    };
    let low = f64::from(cfg.low_threshold_pct) / 100.0;
    let agy = &snap.agy;
    let mut out = vec![if agy.on_cooldown {
        tank("AG".into(), 0.0, "out")
    } else if agy.exceeded_estimate {
        // Past the estimate and still going: nobody knows how much is left.
        tank("AG".into(), 0.0, "low")
    } else {
        let fill = f64::from(agy.remaining) / f64::from(agy.estimated_cap.max(1));
        let is_low = agy.used > 0 && agy.is_low(cfg.low_threshold_pct);
        tank("AG".into(), fill, if is_low { "low" } else { "ok" })
    }];
    for v in &snap.credits {
        let on = cfg
            .credits
            .get(&v.key)
            .map(|c| c.alert_on)
            .unwrap_or_default();
        let credits = share(v.left, v.limit).filter(|_| on.credits());
        let downloads = share(v.dl_left, v.dl_limit).filter(|_| on.downloads());
        let fill = match (credits, downloads) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        out.push(match fill {
            _ if v.freshness == Freshness::Unknown => tank(v.abbr(), 0.0, "unknown"),
            _ if v.empty.is_some() => tank(v.abbr(), 0.0, "out"),
            None => tank(v.abbr(), 0.0, "unknown"),
            Some(f) if f <= low => tank(v.abbr(), f, "low"),
            Some(f) if approx(v) => tank(v.abbr(), f, "stale"),
            Some(f) => tank(v.abbr(), f, "ok"),
        });
    }
    out
}

/// The balance is old, assumed after a reset, or can no longer be read.
fn approx(v: &ServiceView) -> bool {
    matches!(v.freshness, Freshness::Stale | Freshness::Assumed) || v.signed_out
}

pub fn format_local_hhmm(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Local).format("%H:%M").to_string()
}

pub fn format_duration_hm(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// What the lamp, the drawer's chip and its banner all say. One order, decided here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Error,
    ApiCritical,
    ApiActive,
    /// Monthly spend cap breach, per-service cap breach, overdue or imminent renewal (<= urgent_days).
    SpendCritical,
    /// Metered spend spike above baseline threshold.
    SpendWarn,
    /// A credit service is empty and its refill is more than `credit_long_wait_days` away.
    CreditsOut,
    Cooldown,
    Low,
    /// A credit service is empty and refills soon.
    CreditsWait,
    /// `notify_mode = "full"`: a watched service has something left to use.
    Ready,
    /// `notify_mode = "full"`: every watched service is spent until its reset.
    Spent,
    Ok,
    Locked,
    Idle,
}

impl Level {
    pub const ALL: [Level; 14] = [
        Level::Error,
        Level::ApiCritical,
        Level::ApiActive,
        Level::SpendCritical,
        Level::SpendWarn,
        Level::CreditsOut,
        Level::Cooldown,
        Level::Low,
        Level::CreditsWait,
        Level::Ready,
        Level::Spent,
        Level::Ok,
        Level::Locked,
        Level::Idle,
    ];

    pub fn of(snap: &Snapshot, cfg: &Config, now: DateTime<Utc>) -> Self {
        let (agy, wallet) = (&snap.agy, &snap.wallet);
        if !snap.problems.is_empty() {
            return Level::Error;
        } else if wallet.is_critical(cfg) {
            return Level::ApiCritical;
        } else if wallet.api_active {
            return Level::ApiActive;
        }
        let mut spend_warn = false;
        for alert in snap.spend.lamp_alerts() {
            match alert.severity {
                AlertSeverity::Critical => return Level::SpendCritical,
                AlertSeverity::Warn => spend_warn = true,
            }
        }
        if spend_warn {
            return Level::SpendWarn;
        }
        if cfg.notify_mode == NotifyMode::Full {
            let fuel = fuel(snap, cfg, now);
            return if fuel.iter().any(|f| f.ready) {
                Level::Ready
            } else if !fuel.is_empty() {
                Level::Spent
            } else if wallet.api_locked {
                Level::Locked
            } else {
                Level::Idle
            };
        }
        let out = outages(&snap.credits, cfg, now);
        let agy_watched = cfg.watches(ANTIGRAVITY);
        if out.first().is_some_and(|o| o.long) {
            Level::CreditsOut
        } else if agy_watched && agy.on_cooldown {
            Level::Cooldown
        } else if agy_watched && agy.used > 0 && agy.is_low(cfg.low_threshold_pct) {
            Level::Low
        } else if !out.is_empty() {
            Level::CreditsWait
        } else if agy_watched && agy.used > 0 {
            Level::Ok
        } else if wallet.api_locked {
            Level::Locked
        } else {
            Level::Idle
        }
    }

    pub fn class(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::ApiCritical => "api-critical",
            Level::ApiActive => "api-active",
            Level::SpendCritical => "critical",
            Level::SpendWarn => "warn",
            Level::CreditsOut => "credits-out",
            Level::Cooldown => "cooldown",
            Level::Low => "low",
            Level::CreditsWait => "credits-wait",
            Level::Ready => "credits-ready",
            Level::Spent => "credits-spent",
            Level::Ok => "ok",
            Level::Locked => "locked",
            Level::Idle => "idle",
        }
    }
}

/// One service `notify_mode = "full"` watches: ready to use, or spent until it comes back.
#[derive(Debug, Clone, PartialEq)]
pub struct Fuel {
    pub key: String,
    pub ready: bool,
    /// Until the credits reset (ready: use them before then) or come back (spent).
    pub wait_secs: Option<i64>,
    /// For the bar while ready: left out of the allowance, like the API's `$16/$100`
    /// (`SU 41/60`, `ME 2.1k/3k`, `AG ~98/107`).
    pub tag: Option<String>,
    /// For the tooltip and the drawer.
    pub line: String,
}

/// Every service the lamp watches in full mode: Antigravity 5h, then each credit service that
/// has been read. The ones whose reset comes soonest go first.
pub fn fuel(snap: &Snapshot, cfg: &Config, now: DateTime<Utc>) -> Vec<Fuel> {
    let mut out = Vec::new();
    let agy = &snap.agy;
    if cfg.watches(ANTIGRAVITY) {
        let wait = agy.reset_at.map(|r| (r - now).num_seconds().max(0));
        let at = agy
            .reset_at
            .map(|r| {
                format!(
                    "{} ({})",
                    format_local_hhmm(r),
                    format_duration_hm((r - now).num_seconds())
                )
            })
            .unwrap_or_else(|| "an unknown time".into());
        out.push(if agy.on_cooldown {
            Fuel {
                key: ANTIGRAVITY.into(),
                ready: false,
                wait_secs: wait,
                tag: None,
                line: format!("Antigravity 5h on reset until {at}"),
            }
        } else if agy.exceeded_estimate {
            Fuel {
                key: ANTIGRAVITY.into(),
                ready: true,
                wait_secs: wait,
                tag: Some(format!("AG {}+", agy.used)),
                line: format!("Antigravity 5h: {} used, no 429 yet", agy.used),
            }
        } else {
            Fuel {
                key: ANTIGRAVITY.into(),
                ready: true,
                wait_secs: wait,
                tag: Some(format!("AG ~{}/{}", agy.remaining, agy.estimated_cap)),
                line: format!("Antigravity 5h: ~{} images left", agy.remaining),
            }
        });
    }
    for v in &snap.credits {
        if !cfg.watches(&v.key) || v.freshness == Freshness::Unknown {
            continue;
        }
        let wait = v.secs_to_reset(now);
        let when = match (v.next_reset, wait) {
            (Some(t), Some(w)) => format!("{} ({})", format_when(t), format_wait(w)),
            _ => "an unknown day".into(),
        };
        let ready = v.empty.is_none();
        let about = if approx(v) { "~" } else { "" };
        let what = match v.empty {
            Some(Empty::Downloads) => format!("{} downloads", v.name),
            _ => v.name.clone(),
        };
        let wait_str = wait.map(format_wait).unwrap_or_else(|| "?".into());
        // What is left on the meter that counts: downloads for `alert_on = "downloads"`.
        let downloads = cfg
            .credits
            .get(&v.key)
            .is_some_and(|c| c.alert_on == AlertOn::Downloads);
        let (left, limit, unit) = if downloads {
            (v.dl_left, v.dl_limit, "downloads")
        } else {
            (v.left, v.limit, "credits")
        };
        out.push(if ready {
            Fuel {
                key: v.key.clone(),
                ready,
                wait_secs: wait,
                tag: Some(format!(
                    "{} {about}{}{}",
                    v.abbr(),
                    left.map(compact).unwrap_or_else(|| "?".into()),
                    limit
                        .map(|m| format!("/{}", compact(m)))
                        .unwrap_or_default()
                )),
                line: format!(
                    "{}: {about}{} {unit} left, refills in {wait_str}",
                    v.name,
                    left.map(thousands).unwrap_or_else(|| "?".into())
                ),
            }
        } else {
            Fuel {
                key: v.key.clone(),
                ready,
                wait_secs: wait,
                tag: None,
                line: format!("{what} empty until {when}"),
            }
        });
    }
    out.sort_by_key(|f| f.wait_secs.unwrap_or(i64::MAX));
    out
}

/// What is empty and until when: `Suno downloads empty until Dec 13 08:40 (5d)`.
pub fn outage_line(o: &Outage, snap: &Snapshot) -> String {
    let what = match o.empty {
        Empty::Credits => o.name.clone(),
        Empty::Downloads => format!("{} downloads", o.name),
    };
    let until = snap
        .credits
        .iter()
        .find(|v| v.name == o.name)
        .and_then(|v| v.next_reset);
    match (until, o.wait_secs) {
        (Some(t), Some(w)) => format!(
            "{what} empty until {} ({})",
            crate::credits::format_when(t),
            format_wait(w)
        ),
        _ => format!("{what} empty; its reset day is not set"),
    }
}

/// Batches that still need something, or `None`.
pub fn batch_line(wallet: &WalletSummary) -> Option<String> {
    let a = &wallet.activity;
    let parts: Vec<String> = [
        (a.batches_running, "running"),
        (a.batches_ready, "ready to collect"),
        (a.batches_unresolved, "with an unknown submit outcome"),
        (a.batches_stale, "past their deadline"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "Batches: {} (~${:.2} reserved)",
        parts.join(", "),
        a.reserved_usd
    ))
}

impl Lamp {
    pub fn build(snap: &Snapshot, cfg: &Config, now: DateTime<Utc>) -> Self {
        let (agy, wallet) = (&snap.agy, &snap.wallet);
        let reset_hhmm = agy.reset_at.map(format_local_hhmm);
        let agy_tip = if agy.on_cooldown {
            let r_str = agy
                .reset_at
                .map(|r| {
                    format!(
                        "{} ({})",
                        format_local_hhmm(r),
                        format_duration_hm((r - now).num_seconds())
                    )
                })
                .unwrap_or_else(|| "unknown".into());
            format!(
                "Antigravity 5h (NB2): 0 / ~{} left · ON RESET until {r_str}",
                agy.estimated_cap
            )
        } else if agy.exceeded_estimate {
            let r_str = agy
                .reset_at
                .map(|r| {
                    format!(
                        " · rolls {} ({})",
                        format_local_hhmm(r),
                        format_duration_hm((r - now).num_seconds())
                    )
                })
                .unwrap_or_default();
            format!(
                "Antigravity 5h (NB2): {} used (above ~{} est, no 429 yet){r_str}",
                agy.used, agy.estimated_cap
            )
        } else if agy.used > 0 {
            let r_str = agy
                .reset_at
                .map(|r| {
                    format!(
                        " · rolls {} ({})",
                        format_local_hhmm(r),
                        format_duration_hm((r - now).num_seconds())
                    )
                })
                .unwrap_or_default();
            format!(
                "Antigravity 5h (NB2): ~{} / ~{} left ({} used){r_str}",
                agy.remaining, agy.estimated_cap, agy.used
            )
        } else {
            format!(
                "Antigravity 5h (NB2): ~{} / ~{} left (idle)",
                agy.remaining, agy.estimated_cap
            )
        };

        let lock_word = if wallet.api_locked {
            "LOCKED"
        } else {
            "unlocked"
        };
        let has_cloud = wallet.cloud_credit_remaining_usd > 0.0
            || wallet.cloud_credit_spent_usd > 0.0
            || wallet.next_cloud_credit_at.is_some();
        let held = if wallet.activity.reserved_usd > 0.0 {
            format!(", ${:.2} reserved", wallet.activity.reserved_usd)
        } else {
            String::new()
        };
        let api_tip = if wallet.exhausted_402 {
            format!(
                "Gemini API Prepay: EXHAUSTED · ${:.2} / ${:.2} · {lock_word}",
                wallet.spent_usd, wallet.total_budget_usd
            )
        } else if has_cloud {
            format!(
                "Gemini API ({}): ${:.2} left (${:.2} Cloud credit + ${:.2} Prepay{held}) · {lock_word}",
                cfg.default_model,
                wallet.remaining_usd,
                wallet.cloud_credit_remaining_usd,
                wallet.prepay_remaining_usd
            )
        } else {
            format!(
                "Gemini API Prepay ({}): ${:.2} / ${:.2} ({:.0}% used, ${:.2} left{held}) · {lock_word}",
                cfg.default_model,
                wallet.spent_usd,
                wallet.deposit_usd,
                wallet.saturation_pct,
                wallet.remaining_usd
            )
        };

        let hints = "L-click drawer · M-click lock/unlock API · R-click billing";
        let full = cfg.notify_mode == NotifyMode::Full;
        let out = if full {
            Vec::new()
        } else {
            outages(&snap.credits, cfg, now)
        };
        let fuel = if full {
            fuel(snap, cfg, now)
        } else {
            Vec::new()
        };
        let mut tip = vec!["Tender - generation fuel".to_string()];
        tip.extend(out.iter().map(|o| outage_line(o, snap)));
        // Ready ones first: they are what the green lamp is about.
        tip.extend(fuel.iter().filter(|f| f.ready).map(|f| f.line.clone()));
        tip.extend(fuel.iter().filter(|f| !f.ready).map(|f| f.line.clone()));
        tip.extend([agy_tip, api_tip]);
        tip.extend(snap.credits.iter().map(|v| v.summary(now)));
        tip.extend(batch_line(wallet));
        tip.extend(
            snap.spend
                .lamp_alerts()
                .map(|a| format!("{} - {}", a.title, a.body)),
        );
        tip.extend(snap.problems.iter().cloned());
        tip.extend(snap.credit_problems.iter().cloned());
        tip.extend(snap.spend_problems.iter().cloned());
        tip.push(hints.to_string());
        let tooltip = tip.join("\n");

        let api_amount = format!(
            "API ${:.0}/${:.0}",
            wallet.spent_usd, wallet.total_budget_usd
        );
        let level = Level::of(snap, cfg, now);
        // Every empty service, longest wait first: `EL 19d · SU 5d · ME 4d`.
        let empties = || {
            out.iter()
                .map(|o| {
                    let wait = o.wait_secs.map(format_wait).unwrap_or_else(|| "?".into());
                    format!("{} {wait}", o.abbr)
                })
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let text = match level {
            Level::Error => format!("{SPARK} !"),
            Level::ApiCritical if wallet.exhausted_402 => "API $0 LEFT".to_string(),
            Level::ApiCritical => api_amount,
            Level::ApiActive => match (agy.on_cooldown, reset_hhmm.as_deref()) {
                (true, Some(hhmm)) => format!("{api_amount} · {RESET_GLYPH}{hhmm}"),
                _ => api_amount,
            },
            Level::SpendCritical => {
                let tag = snap
                    .spend
                    .lamp_alerts()
                    .find(|a| a.severity == AlertSeverity::Critical)
                    .and_then(|a| a.lamp_tag.as_deref())
                    .unwrap_or("CAP");
                format!("{SPARK} {tag}")
            }
            Level::SpendWarn => {
                let tag = snap
                    .spend
                    .lamp_alerts()
                    .find(|a| a.severity == AlertSeverity::Warn)
                    .and_then(|a| a.lamp_tag.as_deref())
                    .unwrap_or("SPIKE");
                format!("{SPARK} {tag}")
            }
            Level::CreditsOut | Level::CreditsWait => format!("{SPARK} {}", empties()),
            // Like the paid API pill: what is left, no spark. Spent is the bare spark.
            Level::Ready => fuel
                .iter()
                .filter_map(|f| f.tag.as_deref())
                .collect::<Vec<_>>()
                .join(" · "),
            Level::Spent => SPARK.to_string(),
            Level::Cooldown => format!(
                "{SPARK} {RESET_GLYPH}{}",
                reset_hhmm.as_deref().unwrap_or("?")
            ),
            Level::Low => format!(
                "{SPARK} {} · {}",
                agy.remaining,
                reset_hhmm.as_deref().unwrap_or("?")
            ),
            Level::Ok if agy.exceeded_estimate => format!("{SPARK} {}+", agy.used),
            Level::Ok => format!("{SPARK} {}", agy.remaining),
            Level::Locked => format!("{SPARK} LOCK"),
            Level::Idle => SPARK.to_string(),
        };
        // The kill switch has to show whatever else is going on.
        let text = if wallet.api_locked && level != Level::Locked {
            format!("{text} · LOCK")
        } else {
            text
        };

        Self {
            text,
            alt: level.class().to_string(),
            class: level.class().to_string(),
            tooltip,
            tanks: tanks(snap, cfg),
            locked: wallet.api_locked,
        }
    }

    /// State could not be read: say so instead of showing a healthy default.
    pub fn error(err: &anyhow::Error) -> Self {
        Self {
            text: format!("{SPARK} !"),
            alt: Level::Error.class().to_string(),
            class: Level::Error.class().to_string(),
            tooltip: format!(
                "Tender - cannot read its state\n{err:#}\nPaid calls are refused until this is fixed (`tender doctor`)"
            ),
            // No tanks: there is nothing true to draw.
            tanks: Vec::new(),
            locked: false,
        }
    }

    /// Waybar reads custom tooltips as Pango markup: escape XML entities and bold the first line.
    pub fn with_pango_tooltip(mut self) -> Self {
        let esc = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let mut lines = self.tooltip.lines();
        let first = lines
            .next()
            .map(|l| format!("<b>{}</b>", esc(l)))
            .unwrap_or_default();
        let rest: Vec<String> = lines.map(esc).collect();
        self.tooltip = std::iter::once(first)
            .chain(rest)
            .collect::<Vec<_>>()
            .join("\n");
        self
    }

    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(r#"{{"text":"{SPARK}","alt":"error","class":"error","tooltip":"json error"}}"#)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::antigravity::AntigravityStatus;
    use crate::ledger::{Activity, State, summarize_wallet};

    fn base() -> Snapshot {
        let now = Utc::now();
        let state = State::default();
        Snapshot {
            agy: AntigravityStatus {
                used: 0,
                estimated_cap: 107,
                cap_source: crate::config::CapSource::Default,
                cap_confirmed: false,
                exceeded_estimate: false,
                remaining: 107,
                window_start: None,
                reset_at: None,
                on_cooldown: false,
                cooldown_model: None,
                last_429_at: None,
                scanned_files: 1,
            },
            wallet: summarize_wallet(&state, &[], &Config::default(), now, Activity::default()),
            state,
            problems: Vec::new(),
            credits: Vec::new(),
            spends: Vec::new(),
            credit_problems: Vec::new(),
            spend: crate::spend::SpendSummary::default(),
            spend_problems: Vec::new(),
        }
    }

    fn all_levels() -> Vec<(Level, Snapshot, &'static str)> {
        let reset = Some(Utc::now() + chrono::Duration::hours(2));
        let with = |f: &dyn Fn(&mut Snapshot)| {
            let mut s = base();
            f(&mut s);
            s
        };
        let used = |s: &mut Snapshot, n: u32| {
            s.agy.used = n;
            s.agy.remaining = 107 - n;
            s.agy.reset_at = reset;
        };
        let cooldown = |s: &mut Snapshot| {
            used(s, 107);
            s.agy.on_cooldown = true;
        };
        vec![
            (Level::Idle, base(), ""),
            (Level::Locked, with(&|s| s.wallet.api_locked = true), "LOCK"),
            (Level::Ok, with(&|s| used(s, 43)), "64"),
            (Level::Low, with(&|s| used(s, 93)), "14 · "),
            (Level::Cooldown, with(&cooldown), RESET_GLYPH),
            (
                Level::ApiActive,
                with(&|s| {
                    cooldown(s);
                    s.wallet.api_active = true;
                }),
                "API $0/$100 · ",
            ),
            (
                Level::ApiCritical,
                with(&|s| {
                    s.wallet.api_active = true;
                    s.wallet.saturation_pct = 92.0;
                    s.wallet.spent_usd = 92.0;
                }),
                "API $92/$100",
            ),
            (
                Level::ApiCritical,
                with(&|s| s.wallet.exhausted_402 = true),
                "API $0 LEFT",
            ),
            (
                Level::Error,
                with(&|s| {
                    s.problems.push("ledger <damaged>".into());
                    s.wallet.exhausted_402 = true;
                }),
                "!",
            ),
        ]
    }

    #[test]
    fn every_level_has_its_class_and_text() {
        let cfg = Config::default();
        for (level, snap, text) in all_levels() {
            let lamp = Lamp::build(&snap, &cfg, Utc::now());
            assert_eq!(lamp.class, level.class());
            assert!(lamp.text.contains(text), "{level:?}: {}", lamp.text);
        }
    }

    #[test]
    fn full_mode_is_green_while_anything_is_left_and_gray_once_all_is_spent() {
        let mut cfg = Config {
            notify_mode: NotifyMode::Full,
            notify_exclude: vec![ANTIGRAVITY.into()],
            ..Default::default()
        };
        let mut snap = base();
        snap.credits.push(empty_service("Meshy", 4));
        snap.credits.push(full_service("Suno", 5));
        snap.credits.push(full_service("ElevenLabs", 19));
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "credits-ready");
        assert_eq!(lamp.text, "SU 100/100 · EL 100/100");
        assert!(
            lamp.tooltip
                .contains("Suno: 100 credits left, refills in 5d"),
            "{}",
            lamp.tooltip
        );
        assert!(
            lamp.tooltip.contains("Meshy empty until"),
            "{}",
            lamp.tooltip
        );

        snap.credits.retain(|v| v.name == "Meshy");
        snap.credits.push(empty_service("Suno", 5));
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "credits-spent");
        assert_eq!(lamp.text, SPARK);

        // Antigravity counts unless excluded, and a cooldown makes it spent.
        cfg.notify_exclude.clear();
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "credits-ready");
        assert_eq!(lamp.text, "AG ~107/107");
        snap.agy.on_cooldown = true;
        snap.agy.reset_at = Some(Utc::now() + chrono::Duration::hours(3));
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "credits-spent");

        // Paid API trouble still wins.
        snap.wallet.api_active = true;
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "api-active");
    }

    #[test]
    fn an_excluded_service_never_lights_the_lamp() {
        let mut cfg = Config::default();
        let mut snap = base();
        snap.credits.push(empty_service("Suno", 6));
        snap.agy.used = 107;
        snap.agy.remaining = 0;
        snap.agy.on_cooldown = true;
        cfg.credits.insert("x".into(), Default::default());
        cfg.notify_exclude = vec![ANTIGRAVITY.into(), "x".into()];
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "idle");
    }

    #[test]
    fn a_lock_always_shows() {
        let cfg = Config::default();
        for (level, mut snap, _) in all_levels() {
            snap.wallet.api_locked = true;
            let lamp = Lamp::build(&snap, &cfg, Utc::now());
            assert!(lamp.text.contains("LOCK"), "{level:?}: {}", lamp.text);
        }
    }

    #[test]
    fn batches_waiting_to_be_collected_are_named_in_the_tooltip() {
        let mut snap = base();
        snap.wallet.activity.batches_ready = 2;
        let lamp = Lamp::build(&snap, &Config::default(), Utc::now());
        assert_eq!(lamp.class, "idle");
        assert!(lamp.tooltip.contains("2 ready to collect"));
    }

    #[test]
    fn tooltips_are_valid_markup() {
        let mut snap = base();
        snap.problems.push("a <b> & c".into());
        let lamp = Lamp::build(&snap, &Config::default(), Utc::now()).with_pango_tooltip();
        assert!(lamp.tooltip.contains("a &lt;b&gt; &amp; c"));
        assert!(lamp.tooltip.starts_with("<b>Tender"));
        let err = Lamp::error(&anyhow::anyhow!("bad <json>")).with_pango_tooltip();
        assert_eq!(err.class, "error");
        assert!(err.tooltip.contains("&lt;json&gt;"));
    }

    #[test]
    fn countdowns_never_go_negative() {
        assert_eq!(format_duration_hm(-90), "0m");
        assert_eq!(format_duration_hm(3661), "1h 1m");
    }

    fn empty_service(name: &str, wait_days: i64) -> crate::credits::ServiceView {
        service(name, wait_days, 0)
    }

    fn full_service(name: &str, wait_days: i64) -> crate::credits::ServiceView {
        service(name, wait_days, 100)
    }

    fn service(name: &str, wait_days: i64, left: u64) -> crate::credits::ServiceView {
        use crate::config::CreditConfig;
        use crate::credits::{CreditsState, Reading, Source, view};
        let now = Utc::now();
        let mut st = CreditsState::default();
        st.record(
            "x",
            Reading {
                at: now,
                source: Source::Live,
                left,
                limit: Some(100),
                dl_left: None,
                dl_limit: None,
                next_reset: Some(
                    now + chrono::Duration::days(wait_days) + chrono::Duration::hours(1),
                ),
                plan: None,
            },
            None,
        );
        let c = CreditConfig {
            name: Some(name.into()),
            ..Default::default()
        };
        view("x", &c, st.services.get("x"), &[], now)
    }

    #[test]
    fn empty_credits_light_the_lamp() {
        let cfg = Config::default();
        let mut snap = base();
        snap.credits.push(empty_service("Suno", 6));
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "credits-wait");
        assert!(lamp.text.ends_with("SU 6d"), "{}", lamp.text);
        assert!(
            lamp.tooltip.contains("Suno empty until"),
            "{}",
            lamp.tooltip
        );

        snap.credits.push(empty_service("ElevenLabs", 20));
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "credits-out");
        assert!(lamp.text.ends_with("EL 20d · SU 6d"), "{}", lamp.text);
        assert!(lamp.tooltip.contains("ElevenLabs empty until"));
        assert!(lamp.tooltip.contains("Suno empty until"));

        snap.wallet.api_active = true;
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "api-active");
    }

    #[test]
    fn exceeded_estimate_and_cloud_credits_display_cleanly() {
        let mut cfg = Config::default();
        let mut snap = base();
        snap.agy.used = 150;
        snap.agy.estimated_cap = 150;
        snap.agy.remaining = 0;
        snap.agy.exceeded_estimate = true;
        snap.agy.reset_at = Some(Utc::now() + chrono::Duration::hours(2));
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.class, "ok");
        assert!(lamp.text.contains("150+"), "{}", lamp.text);
        assert!(lamp.tooltip.contains("no 429 yet"), "{}", lamp.tooltip);

        cfg.notify_mode = NotifyMode::Full;
        let full_lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(full_lamp.text, "AG 150+");

        snap.wallet.cloud_credit_remaining_usd = 100.0;
        snap.wallet.prepay_remaining_usd = 75.0;
        snap.wallet.remaining_usd = 175.0;
        snap.wallet.total_budget_usd = 200.0;
        snap.wallet.spent_usd = 25.0;
        snap.wallet.api_active = true;
        let cloud_lamp = Lamp::build(&snap, &Config::default(), Utc::now());
        assert!(
            cloud_lamp.text.contains("API $25/$200"),
            "{}",
            cloud_lamp.text
        );
        assert!(
            cloud_lamp
                .tooltip
                .contains("$175.00 left ($100.00 Cloud credit + $75.00 Prepay)"),
            "{}",
            cloud_lamp.tooltip
        );
    }

    #[test]
    fn tanks_follow_the_meter_that_counts_and_the_lock_always_shows() {
        let mut cfg = Config::default();
        let mut snap = base();
        cfg.credits.insert(
            "x".into(),
            crate::config::CreditConfig {
                alert_on: AlertOn::Downloads,
                ..Default::default()
            },
        );
        let mut suno = full_service("Suno", 6);
        (suno.dl_left, suno.dl_limit) = (Some(30), Some(60));
        snap.credits.push(suno);
        snap.wallet.api_locked = true;
        snap.wallet.api_active = true;
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert!(lamp.locked);
        let su = &lamp.tanks[1];
        assert_eq!(
            (su.label.as_str(), su.fill, su.status.as_str()),
            ("SU", 0.5, "ok")
        );

        snap.credits[0].empty = Some(Empty::Downloads);
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).tanks[1].status, "out");
        snap.credits[0].empty = None;
        snap.credits[0].freshness = Freshness::Stale;
        cfg.notify_mode = NotifyMode::Full;
        let lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(lamp.tanks[1].status, "stale");
        let fuel = fuel(&snap, &cfg, Utc::now());
        assert!(
            fuel.iter().any(|f| f.tag.as_deref() == Some("SU ~30/60")),
            "{fuel:?}"
        );
        assert!(Lamp::error(&anyhow::anyhow!("x")).tanks.is_empty());
    }

    #[test]
    fn spend_alerts_surface_only_for_cap_spike_or_imminent_renewal() {
        use crate::spend::{AlertSeverity, SpendAlert};
        let cfg = Config::default();
        let mut snap = base();
        // 30-day renewal alert stays off the lamp.
        snap.spend.alerts.push(SpendAlert {
            id: "renewal:suno:2027-01-14:soon".into(),
            severity: AlertSeverity::Warn,
            title: "Suno renews in 30d".into(),
            body: "$288 due".into(),
            surfaces_on_lamp: false,
            lamp_tag: None,
        });
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "idle");

        // Spike turns the lamp yellow.
        snap.spend.alerts.push(SpendAlert {
            id: "spike:linode:2026-12".into(),
            severity: AlertSeverity::Warn,
            title: "Linode spend spike".into(),
            body: "200% of baseline".into(),
            surfaces_on_lamp: true,
            lamp_tag: Some("SPIKE".into()),
        });
        let warn_lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(warn_lamp.class, "warn");
        assert!(warn_lamp.text.contains("SPIKE"), "{}", warn_lamp.text);

        // Imminent renewal or cap breach turns the lamp red.
        snap.spend.alerts.push(SpendAlert {
            id: "renewal:suno:2026-12-20:urgent".into(),
            severity: AlertSeverity::Critical,
            title: "Suno renews in 5d".into(),
            body: "$288 due".into(),
            surfaces_on_lamp: true,
            lamp_tag: Some("REN 5d".into()),
        });
        let crit_lamp = Lamp::build(&snap, &cfg, Utc::now());
        assert_eq!(crit_lamp.class, "critical");
        assert!(crit_lamp.text.contains("REN 5d"), "{}", crit_lamp.text);
        assert_eq!(crit_lamp.tanks.len(), 1, "tanks stay AI-only");

        // Paid API activity still outranks spend alerts.
        snap.wallet.api_active = true;
        assert_eq!(Lamp::build(&snap, &cfg, Utc::now()).class, "api-active");
    }
}
