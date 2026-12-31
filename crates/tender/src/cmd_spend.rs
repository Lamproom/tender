//! `tender spend`: recurring subscriptions, annual renewals, metered cloud pollers, and Telegraph
//! alert checks for Tender's Tier 5 Spend & Renewal Ledger.

use anyhow::Result;
use chrono::Utc;
use serde_json::json;
use tender_core::Ctx;
use tender_core::antigravity::TranscriptScanner;
use tender_core::api::notify_board_refresh;
use tender_core::config::{Cadence, SubscriptionConfig};
use tender_core::snapshot::Snapshot;
use tender_core::spend::{
    SpendSource, SpendState, dispatch_alerts, month_key, poll_live, poller_keys,
};

use crate::args::{Spec, usage};
use crate::broker;
use crate::out::{note, say, say_json};

pub fn run(rest: &[String]) -> Result<i32> {
    let (sub, args) = match rest.first() {
        Some(s) if !s.starts_with('-') => (s.as_str(), &rest[1..]),
        _ => ("summary", rest),
    };
    match sub {
        "summary" | "list" => summary(args),
        "read" => read(args),
        "set" => set(args),
        "check" => check(args),
        other => Err(usage(format!(
            "unknown `tender spend {other}` (summary, read, set, check)"
        ))),
    }
}

fn cadence_word(c: Cadence) -> &'static str {
    match c {
        Cadence::Monthly => "monthly",
        Cadence::Quarterly => "quarterly",
        Cadence::Annual => "annual",
        Cadence::Metered => "metered",
    }
}

fn valid_month(raw: &str) -> bool {
    let Some((y, m)) = raw.split_once('-') else {
        return false;
    };
    y.len() == 4
        && m.len() == 2
        && y.bytes().all(|b| b.is_ascii_digit())
        && m.parse::<u32>().is_ok_and(|n| (1..=12).contains(&n))
}

fn summary(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "spend summary",
        values: &[],
        repeatable: &[],
        flags: &["--json"],
        max_positional: 0,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    let now = Utc::now();
    let snap = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
    let s = &snap.spend;
    if a.flag("--json") {
        say_json(&json!({
            "summary": s,
            "problems": snap.spend_problems,
        }))?;
        return Ok(i32::from(!snap.spend_problems.is_empty()));
    }
    say!(
        "Spend ({}): ${:.2}/mo · ${:.2}/yr",
        s.month,
        s.monthly_total_usd,
        s.annual_total_usd
    );
    if let (Some(cap), Some(pct)) = (s.monthly_cap_usd, s.cap_utilization_pct) {
        say!("Budget cap: ${cap:.2}/mo ({pct:.0}% used)");
    }
    if s.items.is_empty() {
        say!(
            "No subscriptions configured. Add [subscriptions.<key>] tables or subscriptions_files to config.toml."
        );
    } else {
        say!("");
        for item in &s.items {
            let renew = match (item.next_renewal, item.days_until_renewal) {
                (Some(d), Some(days)) if days < 0 => format!(" · overdue {d} ({}d)", -days),
                (Some(d), Some(days)) => format!(" · renews {d} ({days}d)"),
                _ => String::new(),
            };
            let flags = [
                item.over_cap.then_some("OVER CAP"),
                item.spike_pct.map(|_| "SPIKE"),
                item.stale.then_some("stale"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            let flag_s = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{flags}]")
            };
            say!(
                "  {:<20} {:<9} {:<9} ${:>7.2}/mo (${:>8.2}/yr){renew}{flag_s}",
                item.name,
                item.category,
                cadence_word(item.cadence),
                item.monthly_usd,
                item.annual_usd
            );
        }
    }
    if !s.alerts.is_empty() {
        say!("");
        say!("Alerts:");
        for al in &s.alerts {
            say!("  [{}] {}: {}", al.severity_word(), al.title, al.body);
        }
    }
    for p in &snap.spend_problems {
        say!("PROBLEM: {p}");
    }
    Ok(i32::from(!snap.spend_problems.is_empty()))
}

trait AlertLabel {
    fn severity_word(&self) -> &'static str;
}

impl AlertLabel for tender_core::spend::SpendAlert {
    fn severity_word(&self) -> &'static str {
        match self.severity {
            tender_core::spend::AlertSeverity::Critical => "critical",
            tender_core::spend::AlertSeverity::Warn => "warn",
        }
    }
}

fn read(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "spend read",
        values: &[],
        repeatable: &[],
        flags: &["--if-granted", "--quiet"],
        max_positional: 32,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    let quiet = a.flag("--quiet");
    let if_granted = a.flag("--if-granted");
    let mut targets: Vec<(String, SubscriptionConfig)> = if !a.positional.is_empty() {
        a.positional
            .iter()
            .map(|k| {
                let sub = ctx
                    .cfg
                    .subscriptions
                    .get(k)
                    .ok_or_else(|| usage(format!("no [subscriptions.{k}] in config.toml")))?;
                if sub.poller() == "manual" {
                    return Err(usage(format!(
                        "{k} uses poller = \"manual\": record it with `tender spend set {k} --usd <amount>`"
                    )));
                }
                Ok((k.clone(), sub.clone()))
            })
            .collect::<Result<_>>()?
    } else {
        ctx.cfg
            .subscriptions
            .iter()
            .filter(|(_, s)| s.poller() != "manual")
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect()
    };
    if targets.is_empty() {
        if !quiet {
            say!("No subscriptions have a live spend poller.");
        }
        return Ok(0);
    }

    let now = Utc::now();
    let snap = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
    let has_env = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    let listed_secrets = if !broker::is_wrapped() {
        broker::secrets().unwrap_or_default()
    } else {
        Vec::new()
    };
    let cf_has_billing = has_env("CLOUDFLARE_BILLING_TOKEN")
        || listed_secrets
            .iter()
            .any(|(n, _)| n == "CLOUDFLARE_BILLING_TOKEN");
    let effective_keys = |poller: &str| -> &'static [&'static str] {
        if poller == "cloudflare" && cf_has_billing {
            &["CLOUDFLARE_BILLING_TOKEN", "CLOUDFLARE_ACCOUNT_ID"]
        } else {
            poller_keys(poller)
        }
    };

    if if_granted {
        let spend_state = SpendState::load(&ctx.paths.spend_file()).unwrap_or_default();
        targets.retain(|(k, sub)| {
            if sub.poller() != "b2" {
                return true;
            }
            !matches!(
                spend_state.metered.get(k),
                Some(rec)
                    if rec.source == SpendSource::Live
                        && rec.last_error.is_none()
                        && (now - rec.read_at).num_hours() < 24
            )
        });
        if targets.is_empty() {
            return Ok(0);
        }
    }

    let mut needed_keys: Vec<&'static str> = Vec::new();
    for (_, sub) in &targets {
        for &env in effective_keys(sub.poller()) {
            if !has_env(env) && !needed_keys.contains(&env) {
                needed_keys.push(env);
            }
        }
    }

    if !needed_keys.is_empty() && !broker::is_wrapped() {
        let mut chosen: Vec<String> = targets.iter().map(|(k, _)| k.clone()).collect();
        if if_granted {
            let live: Vec<&str> = listed_secrets
                .iter()
                .filter(|(_, g)| *g)
                .map(|(n, _)| n.as_str())
                .collect();
            chosen.retain(|k| {
                let Some((_, sub)) = targets.iter().find(|(tk, _)| tk == k) else {
                    return false;
                };
                effective_keys(sub.poller())
                    .iter()
                    .all(|e| has_env(e) || live.contains(e))
            });
            needed_keys.retain(|e| live.contains(e));
        }
        if !chosen.is_empty() && !needed_keys.is_empty() {
            let mut args = vec!["spend".to_string(), "read".to_string()];
            args.extend(chosen);
            if quiet {
                args.push("--quiet".into());
            }
            return broker::run_with_keys(
                &needed_keys,
                &args,
                "tender: read metered cloud spend (read-only)",
                !if_granted,
            );
        }
    }

    let mut updates = Vec::new();
    let mut errors = Vec::new();
    let mut failed = 0;
    for (key, sub) in &targets {
        let poller = sub.poller();
        let missing: Vec<&str> = effective_keys(poller)
            .iter()
            .copied()
            .filter(|e| !has_env(e))
            .collect();
        if !missing.is_empty() {
            if !if_granted {
                note!("{key}: missing {}", missing.join(", "));
                failed += 1;
            }
            continue;
        }
        match poll_live(poller, sub, &snap.wallet, now) {
            Ok(reading) => {
                if !quiet {
                    let detail = reading
                        .detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    say!("{key}: ${:.2} for {}{detail}", reading.usd, reading.month);
                }
                updates.push((key.clone(), reading));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                note!("{key}: {msg}");
                errors.push((key.clone(), msg));
                failed += 1;
            }
        }
    }

    if !updates.is_empty() || !errors.is_empty() {
        SpendState::update(&ctx.paths.spend_file(), |st| {
            for (k, r) in updates {
                st.record_metered_with_usage(
                    &k,
                    &r.month,
                    r.usd,
                    r.usage_usd,
                    SpendSource::Live,
                    r.detail,
                    now,
                );
            }
            for (k, err) in errors {
                st.record_error(&k, err, now);
            }
        })?;
        let after = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
        let by_cat = after
            .spend
            .by_category
            .iter()
            .map(|c| (c.category.clone(), c.monthly_usd))
            .collect();
        let _ = SpendState::update(&ctx.paths.spend_file(), |st| {
            st.record_history(
                after.spend.month.clone(),
                after.spend.monthly_total_usd,
                by_cat,
            );
        });
        let _ = dispatch_alerts(&ctx.paths, &ctx.cfg, &after.spend.alerts, now);
        notify_board_refresh(&ctx.paths);
    }

    Ok(i32::from(failed > 0))
}

fn set(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "spend set",
        values: &[&["--usd"], &["--month"], &["--note"]],
        repeatable: &[],
        flags: &[],
        max_positional: 1,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    let key = a.positional.first().ok_or_else(|| {
        usage("usage: tender spend set <key> --usd <amount> [--month YYYY-MM] [--note <text>]")
    })?;
    if !ctx.cfg.subscriptions.contains_key(key) {
        return Err(usage(format!("no [subscriptions.{key}] in config.toml")));
    }
    let raw_usd = a
        .value("--usd")
        .ok_or_else(|| usage("tender spend set requires --usd <amount>"))?;
    let usd: f64 = raw_usd
        .parse()
        .map_err(|_| usage(format!("invalid --usd value `{raw_usd}`")))?;
    if !usd.is_finite() || usd < 0.0 || usd > tender_core::config::MAX_DEPOSIT_USD {
        return Err(usage(format!(
            "--usd must be between 0 and {}",
            tender_core::config::MAX_DEPOSIT_USD
        )));
    }
    let now = Utc::now();
    let month = match a.value("--month") {
        Some(m) if valid_month(m) => m.to_string(),
        Some(bad) => return Err(usage(format!("--month must be YYYY-MM, got `{bad}`"))),
        None => month_key(now),
    };
    let detail = a.value("--note").map(str::to_string);
    SpendState::update(&ctx.paths.spend_file(), |st| {
        st.record_metered(key, &month, usd, SpendSource::Manual, detail, now);
    })?;
    let after = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
    let by_cat = after
        .spend
        .by_category
        .iter()
        .map(|c| (c.category.clone(), c.monthly_usd))
        .collect();
    let _ = SpendState::update(&ctx.paths.spend_file(), |st| {
        st.record_history(
            after.spend.month.clone(),
            after.spend.monthly_total_usd,
            by_cat,
        );
    });
    let _ = dispatch_alerts(&ctx.paths, &ctx.cfg, &after.spend.alerts, now);
    notify_board_refresh(&ctx.paths);
    say!("{key}: recorded ${usd:.2} for {month}");
    Ok(0)
}

fn check(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "spend check",
        values: &[],
        repeatable: &[],
        flags: &["--notify", "--json"],
        max_positional: 0,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    let now = Utc::now();
    let snap = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
    let sent = if a.flag("--notify") {
        dispatch_alerts(&ctx.paths, &ctx.cfg, &snap.spend.alerts, now)?
    } else {
        0
    };
    if a.flag("--json") {
        say_json(&json!({
            "alerts": snap.spend.alerts,
            "notified": sent,
            "problems": snap.spend_problems,
        }))?;
        return Ok(i32::from(!snap.spend_problems.is_empty()));
    }
    if snap.spend.alerts.is_empty() {
        say!("No spend or renewal alerts.");
    } else {
        for al in &snap.spend.alerts {
            let where_s = if al.surfaces_on_lamp {
                "lamp+telegraph"
            } else {
                "telegraph"
            };
            say!(
                "[{}] {} ({where_s}): {}",
                al.severity_word(),
                al.title,
                al.body
            );
        }
        if a.flag("--notify") {
            say!("Sent {sent} new alert(s) to Telegraph.");
        }
    }
    Ok(i32::from(!snap.spend_problems.is_empty()))
}
