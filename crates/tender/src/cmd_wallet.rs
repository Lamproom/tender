//! Status, the kill switch, deposits, the ledger and `doctor`.

use anyhow::{Context, Result, bail};
use chrono::{Local, Utc};
use serde_json::json;
use std::process::{Command, Stdio};
use tender_core::Ctx;
use tender_core::antigravity::{TranscriptScanner, scan_and_sync};
use tender_core::api::notify_board_refresh;
use tender_core::batch::job::{load_all_jobs, outstanding_jobs};
use tender_core::batch::remote::unresolved_submits;
use tender_core::config::{CapSource, MAX_DEPOSIT_USD};
use tender_core::lamp::{Lamp, batch_line, format_duration_hm, format_local_hhmm};
use tender_core::ledger::{
    Activity, Ledger, LedgerEntry, State, active_grant_balances, add_manual_cloud_credit,
    append_ledger_entry, credit_expiry, next_cloud_credit, settle_cloud_credits_to,
    summarize_wallet, sync_cloud_credits,
};
use tender_core::models::resolve_model;
use tender_core::snapshot::Snapshot;

use crate::args::{Parsed, Spec, none, usage};
use crate::out::{note, say, say_json};

pub fn status(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "status",
        values: &[],
        repeatable: &[],
        flags: &["--json"],
        max_positional: 0,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    let now = Utc::now();
    let snap = Snapshot::load(&ctx, &mut TranscriptScanner::default(), now)?;
    let (agy, state, wallet) = (&snap.agy, &snap.state, &snap.wallet);
    let act = &wallet.activity;
    let lamp = Lamp::build(&snap, &ctx.cfg, now);

    if a.flag("--json") {
        say_json(&json!({
            "lamp": lamp,
            "problems": snap.problems,
            "credits": snap.credits,
            "credit_problems": snap.credit_problems,
            "pending_batches": act.pending_batches(),
            "batches": {
                "running": act.batches_running,
                "ready": act.batches_ready,
                "unresolved": act.batches_unresolved,
                "stale": act.batches_stale,
                "unreadable": act.batches_unreadable,
            },
            "antigravity": {
                "used": agy.used,
                "estimated_cap": agy.estimated_cap,
                "cap_source": agy.cap_source,
                "cap_confirmed": agy.cap_confirmed,
                "exceeded_estimate": agy.exceeded_estimate,
                "remaining": agy.remaining,
                "on_cooldown": agy.on_cooldown,
                "cooldown_model": agy.cooldown_model,
                "window_start": agy.window_start,
                "reset_at": agy.reset_at,
                "scanned_files": agy.scanned_files,
            },
            "wallet": {
                "deposit_usd": wallet.deposit_usd,
                "spent_usd": wallet.spent_usd,
                "reserved_usd": act.reserved_usd,
                "remaining_usd": wallet.remaining_usd,
                "saturation_pct": wallet.saturation_pct,
                "prepay_spent_usd": wallet.prepay_spent_usd,
                "prepay_remaining_usd": wallet.prepay_remaining_usd,
                "cloud_credit_spent_usd": wallet.cloud_credit_spent_usd,
                "cloud_credit_remaining_usd": wallet.cloud_credit_remaining_usd,
                "total_budget_usd": wallet.total_budget_usd,
                "next_cloud_credit_at": wallet.next_cloud_credit_at,
                "next_cloud_credit_usd": wallet.next_cloud_credit_usd,
                "calls_in_cycle": wallet.calls_in_cycle,
                "today_spent_usd": wallet.today_spent_usd,
                "today_calls": wallet.today_calls,
                "in_flight_count": act.in_flight,
                "api_active": wallet.api_active,
                "api_locked": wallet.api_locked,
                "exhausted_402": wallet.exhausted_402,
                "cycle_since": state.cycle_since,
                "last_api_call_at": state.last_api_call_at,
            }
        }))?;
        return Ok(i32::from(!snap.problems.is_empty()));
    }

    say!("Lamp: {} [{}]", lamp.text, lamp.class);
    let cap_note = match agy.cap_source {
        CapSource::Learned => ", learned cap",
        CapSource::Config => ", config cap",
        CapSource::Default => "",
    };
    match (agy.on_cooldown, agy.reset_at) {
        (true, Some(r)) => say!(
            "Antigravity 5h: 0 / ~{} left (ON RESET until {} / {} remaining; {} used{cap_note}, {} files)",
            agy.estimated_cap,
            format_local_hhmm(r),
            format_duration_hm((r - now).num_seconds()),
            agy.used,
            agy.scanned_files
        ),
        (false, Some(r)) if agy.exceeded_estimate => say!(
            "Antigravity 5h: {} used, no 429 yet (rolls at {} / {}; {} files)",
            agy.used,
            format_local_hhmm(r),
            format_duration_hm((r - now).num_seconds()),
            agy.scanned_files
        ),
        (false, Some(r)) => say!(
            "Antigravity 5h: ~{} / ~{} left ({} used{cap_note}; rolls at {} / {}; {} files)",
            agy.remaining,
            agy.estimated_cap,
            agy.used,
            format_local_hhmm(r),
            format_duration_hm((r - now).num_seconds()),
            agy.scanned_files
        ),
        _ => say!(
            "Antigravity 5h: ~{} / ~{} left (idle{cap_note}; {} files)",
            agy.remaining,
            agy.estimated_cap,
            agy.scanned_files
        ),
    }
    let has_cloud = wallet.cloud_credit_remaining_usd > 0.0
        || wallet.cloud_credit_spent_usd > 0.0
        || wallet.next_cloud_credit_at.is_some();
    if has_cloud {
        say!(
            "Gemini API Prepay: ${:.4} spent / ${:.2} deposit (${:.2} left, {} calls)",
            wallet.prepay_spent_usd,
            wallet.deposit_usd,
            wallet.prepay_remaining_usd,
            wallet.calls_in_cycle
        );
        let next = match (wallet.next_cloud_credit_at, wallet.next_cloud_credit_usd) {
            (Some(at), Some(usd)) => format!(
                " · next +${usd:.0} {}",
                at.with_timezone(&Local).format("%b %-d")
            ),
            _ => String::new(),
        };
        say!(
            "Gemini Cloud credit: ${:.2} left (${:.4} spent{next}) | total left: ${:.2} ({:.1}% saturated)",
            wallet.cloud_credit_remaining_usd,
            wallet.cloud_credit_spent_usd,
            wallet.remaining_usd,
            wallet.saturation_pct
        );
    } else {
        say!(
            "Gemini API Prepay: ${:.4} spent / ${:.2} deposit ({:.1}% saturated, ${:.2} left, {} calls)",
            wallet.spent_usd,
            wallet.deposit_usd,
            wallet.saturation_pct,
            wallet.remaining_usd,
            wallet.calls_in_cycle
        );
    }
    say!(
        "API control: {} | today: ${:.4} ({} calls) | in flight: {} | reserved: ~${:.2}",
        if wallet.api_locked {
            "LOCKED"
        } else {
            "unlocked"
        },
        wallet.today_spent_usd,
        wallet.today_calls,
        act.in_flight,
        act.reserved_usd
    );
    if let Some(line) = batch_line(wallet) {
        say!("{line}");
    }
    if let Some(err) = &state.last_error {
        say!("Last error: {err}");
    }
    for line in crate::cmd_credits::status_lines(&snap.credits, now) {
        say!("{line}");
    }
    for p in &snap.problems {
        say!("PROBLEM: {p}");
    }
    for p in &snap.credit_problems {
        say!("PROBLEM: {p}");
    }
    Ok(i32::from(!snap.problems.is_empty()))
}

pub fn set_lock(cmd: &'static str, target: Option<bool>, rest: &[String]) -> Result<i32> {
    none(cmd, rest)?;
    let ctx = Ctx::from_env()?;
    let (state, ()) = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
        s.api_locked = target.unwrap_or(!s.api_locked);
    })?;
    notify_board_refresh(&ctx.paths);
    say!(
        "API is now {}",
        if state.api_locked {
            "LOCKED"
        } else {
            "unlocked"
        }
    );
    Ok(0)
}

fn parse_usd(raw: &str) -> Result<f64> {
    let val: f64 = raw
        .trim_start_matches('$')
        .parse()
        .map_err(|_| usage(format!("invalid USD `{raw}`")))?;
    if !(0.0..=MAX_DEPOSIT_USD).contains(&val) {
        return Err(usage(format!(
            "USD amount must be between 0 and {MAX_DEPOSIT_USD}"
        )));
    }
    Ok(val)
}

fn one_amount(a: &Parsed, help: &str) -> Result<f64> {
    a.positional
        .first()
        .ok_or_else(|| usage(help.to_string()))
        .and_then(|raw| parse_usd(raw))
}

pub fn deposit(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "deposit",
        values: &[],
        repeatable: &[],
        flags: &["--reset-spent"],
        max_positional: 1,
    }
    .parse(rest)?;
    let usd = one_amount(&a, "usage: tender deposit <usd> [--reset-spent]")?;
    let reset = a.flag("--reset-spent");
    let ctx = Ctx::from_env()?;
    let (state, ()) = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
        s.deposit_usd = usd;
        s.exhausted_402_at = None;
        if reset {
            s.cycle_since = Some(Utc::now());
            s.last_error = None;
        }
    })?;
    notify_board_refresh(&ctx.paths);
    say!(
        "deposit set to ${:.2}{}",
        state.deposit_usd,
        if reset { " (new cycle started)" } else { "" }
    );
    Ok(0)
}

pub fn topup(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "topup",
        values: &[],
        repeatable: &[],
        flags: &[],
        max_positional: 1,
    }
    .parse(rest)?;
    let add = one_amount(&a, "usage: tender topup <usd>")?;
    if add <= 0.0 {
        return Err(usage("topup amount must be greater than zero"));
    }
    let ctx = Ctx::from_env()?;
    let (state, ()) = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
        s.deposit_usd += add;
        s.exhausted_402_at = None;
        s.last_error = None;
    })?;
    notify_board_refresh(&ctx.paths);
    say!(
        "topped up +${add:.2} -> deposit limit now ${:.2}",
        state.deposit_usd
    );
    Ok(0)
}

fn parse_months(a: &Parsed, default: u16) -> Result<u16> {
    let months: u16 = a.number("--months")?.unwrap_or(default);
    if months > 120 {
        return Err(usage("--months must be between 0 and 120"));
    }
    Ok(months)
}

pub fn cloud_credit(rest: &[String]) -> Result<i32> {
    let (sub, args) = match rest.first().map(String::as_str) {
        Some(s) if !s.starts_with('-') => (s, &rest[1..]),
        _ => ("list", rest),
    };
    let ctx = Ctx::from_env()?;
    let now = Utc::now();
    match sub {
        "list" => {
            let a = Spec {
                cmd: "cloud-credit list",
                values: &[],
                repeatable: &[],
                flags: &["--json"],
                max_positional: 0,
            }
            .parse(args)?;
            let mut state = State::load(&ctx.paths.state_file(), &ctx.cfg)?;
            let _ = sync_cloud_credits(&ctx, &mut state, now);
            let led = Ledger::load(&ctx.paths.ledger_file())?;
            let active = active_grant_balances(&state, &led.entries, now);
            let wallet = summarize_wallet(&state, &led.entries, &ctx.cfg, now, Activity::default());
            let next = next_cloud_credit(&state, &ctx.cfg.cloud_credit, now);
            if a.flag("--json") {
                let grants: Vec<_> = active
                    .iter()
                    .map(|(g, rem)| {
                        json!({
                            "amount_usd": g.amount_usd,
                            "remaining_usd": rem,
                            "granted_at": g.granted_at,
                            "expires_at": g.expires_at,
                            "source": g.source,
                            "note": g.note,
                        })
                    })
                    .collect();
                say_json(&json!({
                    "remaining_usd": wallet.cloud_credit_remaining_usd,
                    "spent_usd": wallet.cloud_credit_spent_usd,
                    "next_at": next.map(|(t, _)| t),
                    "next_usd": next.map(|(_, u)| u),
                    "grants": grants,
                }))?;
                return Ok(0);
            }
            say!(
                "Gemini Cloud credit: ${:.2} left (${:.4} spent in cycle)",
                wallet.cloud_credit_remaining_usd,
                wallet.cloud_credit_spent_usd
            );
            if let Some((at, usd)) = next {
                say!(
                    "Next scheduled drop: +${usd:.2} on {}",
                    at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
                );
            }
            if active.is_empty() {
                say!("no active Cloud credit grants");
            } else {
                for (g, rem) in active {
                    let exp = g
                        .expires_at
                        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d").to_string())
                        .unwrap_or_else(|| "never".into());
                    let note = g
                        .note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    say!(
                        "  {} | ${rem:.2} / ${:.2} | granted {} | expires {exp}{note}",
                        if g.source.is_empty() {
                            "manual"
                        } else {
                            &g.source
                        },
                        g.amount_usd,
                        g.granted_at.with_timezone(&Local).format("%Y-%m-%d"),
                    );
                }
            }
            Ok(0)
        }
        "add" => {
            let a = Spec {
                cmd: "cloud-credit add",
                values: &[&["--months"], &["--note"]],
                repeatable: &[],
                flags: &[],
                max_positional: 1,
            }
            .parse(args)?;
            let usd = one_amount(
                &a,
                "usage: tender cloud-credit add <usd> [--months N] [--note <text>]",
            )?;
            if usd <= 0.0 {
                return Err(usage("cloud-credit add amount must be greater than zero"));
            }
            let months = parse_months(&a, ctx.cfg.cloud_credit.valid_months)?;
            let note = a.value("--note").map(ToOwned::to_owned);
            let _ = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
                add_manual_cloud_credit(s, &ctx.cfg.cloud_credit, usd, months, note, now);
            })?;
            notify_board_refresh(&ctx.paths);
            say!("added Cloud credit grant +${usd:.2}");
            Ok(0)
        }
        "set" => {
            let a = Spec {
                cmd: "cloud-credit set",
                values: &[&["--months"], &["--note"]],
                repeatable: &[],
                flags: &[],
                max_positional: 1,
            }
            .parse(args)?;
            let usd = one_amount(
                &a,
                "usage: tender cloud-credit set <usd> [--months N] [--note <text>]",
            )?;
            let months = parse_months(&a, ctx.cfg.cloud_credit.valid_months)?;
            let note = a.value("--note").map(ToOwned::to_owned);
            let expires_at = credit_expiry(now, months);
            let led = Ledger::load(&ctx.paths.ledger_file())?;
            let _ = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
                settle_cloud_credits_to(s, &led.entries, usd, expires_at, note, now);
            })?;
            notify_board_refresh(&ctx.paths);
            say!("Cloud credit balance set to ${usd:.2}");
            Ok(0)
        }
        "clear" => {
            none("cloud-credit clear", args)?;
            let led = Ledger::load(&ctx.paths.ledger_file())?;
            let _ = State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
                settle_cloud_credits_to(s, &led.entries, 0.0, None, None, now);
            })?;
            notify_board_refresh(&ctx.paths);
            say!("active unspent Cloud credits cleared");
            Ok(0)
        }
        other => Err(usage(format!(
            "unknown cloud-credit action `{other}` (use list, add, set or clear)"
        ))),
    }
}

pub fn record_spend(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "record-spend",
        values: &[
            &["--model"],
            &["--tag"],
            &["--tokens-in"],
            &["--tokens-img"],
            &["--tokens-txt"],
            &["--tier"],
            &["--aspect"],
            &["--size"],
        ],
        repeatable: &[],
        flags: &["--mark-active"],
        max_positional: 1,
    }
    .parse(rest)?;
    let cost_usd = one_amount(&a, "usage: tender record-spend <usd> --model <id>")?;
    let ctx = Ctx::from_env()?;
    let spec = resolve_model(a.value("--model").unwrap_or(&ctx.cfg.default_model))?;
    let tier = a.value("--tier").unwrap_or("standard");
    if !matches!(tier, "standard" | "batch") {
        return Err(usage("--tier must be standard or batch"));
    }
    let now = Utc::now();
    append_ledger_entry(
        &ctx.paths.ledger_file(),
        &LedgerEntry {
            aspect_ratio: a.value("--aspect").unwrap_or("1:1").to_string(),
            image_size: a.value("--size").unwrap_or("1K").to_string(),
            input_tokens: a.number("--tokens-in")?.unwrap_or(0),
            image_output_tokens: a.number("--tokens-img")?.unwrap_or(0),
            text_thought_tokens: a.number("--tokens-txt")?.unwrap_or(0),
            cost_usd,
            tag: a.value("--tag").map(ToOwned::to_owned),
            ..LedgerEntry::new(now, spec.id, tier)
        },
    )?;
    if a.flag("--mark-active") {
        State::update(&ctx.paths.state_file(), &ctx.cfg, |s| {
            s.last_api_call_at = Some(now);
        })?;
    }
    notify_board_refresh(&ctx.paths);
    say!(
        "recorded ${cost_usd:.4} ({}) in {}",
        spec.id,
        ctx.paths.ledger_file().display()
    );
    Ok(0)
}

pub fn ledger(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "ledger",
        values: &[&["--limit"]],
        repeatable: &[],
        flags: &["--all", "--json", "--repair"],
        max_positional: 0,
    }
    .parse(rest)?;
    let limit = a.number("--limit")?.unwrap_or(15usize);
    let ctx = Ctx::from_env()?;
    let path = ctx.paths.ledger_file();
    if a.flag("--repair") {
        match Ledger::repair(&path)? {
            Some((kept, n)) => say!(
                "dropped {n} unreadable line(s); the original is at {}. If any was a paid call, add it with `tender record-spend`.",
                kept.display()
            ),
            None => say!("nothing to repair"),
        }
        notify_board_refresh(&ctx.paths);
        return Ok(0);
    }
    let state = State::load(&ctx.paths.state_file(), &ctx.cfg)?;
    let led = Ledger::load(&path)?;
    for n in &led.bad_lines {
        note!("error: {} line {n} is unreadable", path.display());
    }
    let mut rows: Vec<LedgerEntry> = led
        .entries
        .into_iter()
        .filter(|e| a.flag("--all") || state.cycle_since.is_none_or(|s| e.ts >= s))
        .collect();
    rows.reverse();
    rows.truncate(limit);
    if a.flag("--json") {
        say_json(&rows)?;
    } else if rows.is_empty() {
        say!("no ledger entries yet ({})", path.display());
    }
    if !a.flag("--json") {
        for e in &rows {
            say!(
                "{} | {} | {} | {} | {}${:.4} | http={} | {}",
                e.ts.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
                e.model,
                e.image_size,
                e.service_tier,
                if e.estimated { "~" } else { "" },
                e.cost_usd,
                e.http_status,
                e.tag.as_deref().unwrap_or("-")
            );
        }
    }
    Ok(i32::from(!led.bad_lines.is_empty()))
}

pub fn open_billing(rest: &[String]) -> Result<i32> {
    none("open-billing", rest)?;
    let ctx = Ctx::from_env()?;
    let url = &ctx.cfg.billing_url;
    if !url.starts_with("https://") {
        bail!("billing_url must start with https://");
    }
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(target_os = "windows") {
        Command::new("explorer")
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("opening {url}"))?;
    say!("opened {url}");
    Ok(0)
}

fn broker_has_key() -> Result<bool> {
    let out = Command::new("broker")
        .args(["ls", "--json"])
        .output()
        .context("broker is not available")?;
    if !out.status.success() {
        bail!("`broker ls --json` exited with {}", out.status);
    }
    let list: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).context("reading `broker ls --json`")?;
    Ok(list
        .iter()
        .any(|v| v.get("name").and_then(|n| n.as_str()) == Some("NANO_BANANA_API_KEY")))
}

pub fn doctor(rest: &[String]) -> Result<i32> {
    let a = Spec {
        cmd: "doctor",
        values: &[],
        repeatable: &[],
        flags: &["--json"],
        max_positional: 0,
    }
    .parse(rest)?;
    let ctx = Ctx::from_env()?;
    // `info` is something optional that isn't here; only what is set up and broken is a `fail`.
    let mut checks: Vec<(&'static str, &'static str, String)> = Vec::new();
    const OK: &str = "ok";
    const INFO: &str = "info";
    const FAIL: &str = "fail";
    let mut line = |level: &'static str, name: &'static str, text: String| {
        checks.push((level, name, text));
    };
    let p = &ctx.paths;

    line(
        OK,
        "config",
        format!(
            "{} ({})",
            p.config_file().display(),
            if p.config_file().exists() {
                "valid"
            } else {
                "using defaults"
            }
        ),
    );
    match State::load(&p.state_file(), &ctx.cfg) {
        Ok(s) => line(
            OK,
            "state",
            format!(
                "{} ({}, deposit ${:.2})",
                p.state_file().display(),
                if p.state_file().exists() {
                    "valid"
                } else {
                    "not created yet"
                },
                s.deposit_usd
            ),
        ),
        Err(e) => line(FAIL, "state", format!("{e:#}")),
    }
    match Ledger::load(&p.ledger_file()) {
        Ok(l) if l.bad_lines.is_empty() => line(
            OK,
            "ledger",
            format!("{} ({} rows)", p.ledger_file().display(), l.entries.len()),
        ),
        Ok(l) => line(
            FAIL,
            "ledger",
            format!(
                "unreadable lines {:?}; run `tender ledger --repair`",
                l.bad_lines
            ),
        ),
        Err(e) => line(FAIL, "ledger", format!("{e:#}")),
    }
    let (jobs, bad) = load_all_jobs(&p.batches_dir());
    let lost = unresolved_submits(&ctx);
    if bad.is_empty() && lost.is_empty() {
        let open = outstanding_jobs(&p.batches_dir()).len();
        line(
            OK,
            "batches",
            format!("{} tracked, {open} outstanding", jobs.len()),
        );
    }
    for b in &bad {
        line(
            FAIL,
            "batches",
            format!("unreadable record {}; fix it or move it away", b.display()),
        );
    }
    for j in &lost {
        line(
            FAIL,
            "batches",
            format!(
                "{} has an unknown outcome; run `tender batch recover {}`",
                j.short_id, j.short_id
            ),
        );
    }

    let brains = p.brain_dirs(&ctx.cfg.antigravity_brain_dirs);
    let missing: Vec<_> = brains.iter().filter(|d| !d.is_dir()).collect();
    if brains.is_empty() {
        line(
            INFO,
            "brains",
            "no Antigravity transcripts (checked ~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain and ~/.gemini/antigravity/brain)"
                .into(),
        );
    } else if !missing.is_empty() {
        line(FAIL, "brains", format!("not a directory: {missing:?}"));
    } else {
        let mut st_for_scan = State::load(&p.state_file(), &ctx.cfg).unwrap_or_default();
        let st = scan_and_sync(
            &ctx,
            &mut TranscriptScanner::default(),
            &mut st_for_scan,
            Utc::now(),
        );
        let src = match st.cap_source {
            CapSource::Config => "config",
            CapSource::Learned => "learned",
            CapSource::Default => "default",
        };
        line(
            OK,
            "brains",
            format!(
                "{} dir(s), {} recent transcript(s), used={}/~{} ({src})",
                brains.len(),
                st.scanned_files,
                st.used,
                st.estimated_cap
            ),
        );
    }

    if let Ok(state) = State::load(&p.state_file(), &ctx.cfg)
        && (!state.cloud_credits.is_empty() || ctx.cfg.cloud_credit.enabled())
    {
        let now = Utc::now();
        let led = Ledger::load(&p.ledger_file()).unwrap_or_default();
        let active = active_grant_balances(&state, &led.entries, now);
        let rem: f64 = active.iter().map(|(_, r)| *r).fold(0.0, |a, b| a + b);
        let next = match next_cloud_credit(&state, &ctx.cfg.cloud_credit, now) {
            Some((at, usd)) => format!(
                ", next +${usd:.0} {}",
                at.with_timezone(&Local).format("%Y-%m-%d")
            ),
            None => String::new(),
        };
        line(
            OK,
            "cloud-credit",
            format!(
                "${rem:.2} left across {} active grant(s){next}",
                active.len()
            ),
        );
    }

    if crate::broker::has_key() {
        line(
            OK,
            "image key",
            "NANO_BANANA_API_KEY is in the environment".into(),
        );
    } else {
        match broker_has_key() {
            Ok(true) => line(OK, "image key", "broker has NANO_BANANA_API_KEY".into()),
            Ok(false) => line(
                INFO,
                "image key",
                "broker has no NANO_BANANA_API_KEY, so `tender gen` and `tender batch` cannot buy"
                    .into(),
            ),
            Err(e) => line(
                INFO,
                "image key",
                format!("{e:#}, so `tender gen` needs NANO_BANANA_API_KEY in the environment"),
            ),
        }
    }
    let (credit_views, _, credit_problems) = tender_core::snapshot::load_credits(&ctx, Utc::now());
    for p in &credit_problems {
        line(FAIL, "credits", p.to_string());
    }
    let listed = crate::broker::secrets().unwrap_or_default();
    for v in &credit_views {
        use tender_core::credits::Access;
        let reach = match tender_core::credits::access(&v.reader) {
            Some(Access::Login) if v.signed_out => {
                line(
                    FAIL,
                    "credits",
                    format!(
                        "{}: not signed in: run `tender credits login {}`",
                        v.key, v.key
                    ),
                );
                continue;
            }
            Some(Access::Login) => "read with tender's sign-in".into(),
            Some(Access::Key(env)) if std::env::var(env).is_ok_and(|v| !v.trim().is_empty()) => {
                format!("read with {env} from the environment")
            }
            Some(Access::Key(env)) if listed.iter().any(|(n, _)| n == env) => {
                format!("read with {env}")
            }
            Some(Access::Key(env)) => {
                line(FAIL, "credits", format!("{}: no {env}", v.key));
                continue;
            }
            None => "reported with `tender credits set`".into(),
        };
        let day = match v.reset_source {
            tender_core::credits::ResetSource::Unknown => "reset day not set".to_string(),
            s => format!("resets {:?}", s).to_lowercase(),
        };
        line(OK, "credits", format!("{} ({reach}, {day})", v.key));
    }

    match tender_core::spend::SpendState::load(&p.spend_file()) {
        Ok(st) => {
            let poller_count = ctx
                .cfg
                .subscriptions
                .values()
                .filter(|s| s.poller() != "manual")
                .count();
            line(
                OK,
                "spend",
                format!(
                    "{} ({} subscriptions, {poller_count} polled, {} history months)",
                    p.spend_file().display(),
                    ctx.cfg.subscriptions.len(),
                    st.history.len()
                ),
            );
            for (k, sub) in &ctx.cfg.subscriptions {
                let keys = tender_core::spend::poller_keys(sub.poller());
                if keys.is_empty() {
                    continue;
                }
                let has_cf_billing = sub.poller() == "cloudflare"
                    && (std::env::var("CLOUDFLARE_BILLING_TOKEN")
                        .is_ok_and(|v| !v.trim().is_empty())
                        || listed.iter().any(|(n, _)| n == "CLOUDFLARE_BILLING_TOKEN"));
                let missing: Vec<&str> = keys
                    .iter()
                    .copied()
                    .filter(|env| {
                        if *env == "CLOUDFLARE_API_TOKEN" && has_cf_billing {
                            return false;
                        }
                        !std::env::var(env).is_ok_and(|v| !v.trim().is_empty())
                            && !listed.iter().any(|(n, _)| n == env)
                    })
                    .collect();
                if !missing.is_empty() {
                    line(
                        INFO,
                        "spend",
                        format!("{k}: missing broker secret(s) {}", missing.join(", ")),
                    );
                }
            }
        }
        Err(e) => line(FAIL, "spend", format!("{e:#}")),
    }

    #[cfg(target_os = "linux")]
    match crate::cmd_bar::board_exe() {
        Some(p) => line(OK, "board", p.display().to_string()),
        None => line(
            FAIL,
            "board",
            "tender-board is not next to the tender executable".into(),
        ),
    }

    let ok = !checks.iter().any(|(level, ..)| *level == FAIL);
    if a.flag("--json") {
        let list: Vec<_> = checks
            .iter()
            .map(|(level, name, detail)| json!({"level": level, "name": name, "detail": detail}))
            .collect();
        say_json(&json!({"ok": ok, "checks": list}))?;
    } else {
        for (level, name, detail) in &checks {
            say!("{level:<4} {name}: {detail}");
        }
    }
    Ok(i32::from(!ok))
}
