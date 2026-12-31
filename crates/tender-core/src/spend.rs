//! Spend & Renewal Ledger: recurring subscriptions, annual renewals, metered cloud pollers,
//! monthly burn/forecast math, budget cap/spike detection, and deduplicated Telegraph alerts.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::{Cadence, Config, SubscriptionConfig};
use crate::credits::{add_months, days_in_month};
use crate::http::{scrub, test_root};
use crate::ledger::WalletSummary;
use crate::paths::Paths;
use crate::store::{FileLock, write_atomic};

const MAX_HISTORY_MONTHS: usize = 24;
const ALERT_RETENTION_DAYS: i64 = 400;
const STALE_METERED_HOURS: i64 = 48;

/// How a metered spend reading was collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpendSource {
    Live,
    Manual,
}

/// Latest reading for one metered or polled subscription in `spend.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeteredRecord {
    pub current_month: String,
    pub current_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_month_usd: Option<f64>,
    pub read_at: DateTime<Utc>,
    pub source: SpendSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Monthly burn snapshot persisted for historical charts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonthHistory {
    pub month: String,
    pub total_usd: f64,
    #[serde(default)]
    pub by_category: BTreeMap<String, f64>,
}

/// Persistent spend state at `state_dir/spend.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpendState {
    pub metered: BTreeMap<String, MeteredRecord>,
    pub history: Vec<MonthHistory>,
    pub alerts_sent: BTreeMap<String, DateTime<Utc>>,
}

impl SpendState {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).with_context(|| {
                format!(
                    "{} is unreadable (fix it, or move it away to start over)",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn update<R>(path: &Path, change: impl FnOnce(&mut Self) -> R) -> Result<(Self, R)> {
        let _lock = FileLock::exclusive(&path.with_extension("lock"))?;
        let mut state = Self::load(path)?;
        let out = change(&mut state);
        let raw = serde_json::to_string_pretty(&state)?;
        write_atomic(path, format!("{raw}\n").as_bytes())?;
        Ok((state, out))
    }

    /// Record a metered spend value for `month` (`YYYY-MM`), rolling `current_usd` into
    /// `previous_month_usd` when the calendar month advances.
    pub fn record_metered(
        &mut self,
        key: &str,
        month: &str,
        usd: f64,
        source: SpendSource,
        detail: Option<String>,
        now: DateTime<Utc>,
    ) {
        self.record_metered_with_usage(key, month, usd, None, source, detail, now);
    }

    /// Record a metered spend value plus optional usage/overage figure for `alert_on_usage`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_metered_with_usage(
        &mut self,
        key: &str,
        month: &str,
        usd: f64,
        usage_usd: Option<f64>,
        source: SpendSource,
        detail: Option<String>,
        now: DateTime<Utc>,
    ) {
        let usd = if usd.is_finite() && usd >= 0.0 {
            round_cents(usd)
        } else {
            0.0
        };
        let usage_usd = usage_usd
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(round_cents);
        let previous_month_usd = match self.metered.get(key) {
            Some(prev) if prev.current_month != month => Some(prev.current_usd),
            Some(prev) => prev.previous_month_usd,
            None => None,
        };
        self.metered.insert(
            key.to_string(),
            MeteredRecord {
                current_month: month.to_string(),
                current_usd: usd,
                previous_month_usd,
                read_at: now,
                source,
                detail,
                usage_usd,
                last_error: None,
            },
        );
    }

    /// Record a scrubbed polling error without erasing the last known spend figure.
    pub fn record_error(&mut self, key: &str, err: String, now: DateTime<Utc>) {
        if let Some(rec) = self.metered.get_mut(key) {
            rec.last_error = Some(err);
            return;
        }
        self.metered.insert(
            key.to_string(),
            MeteredRecord {
                current_month: month_key(now),
                current_usd: 0.0,
                previous_month_usd: None,
                read_at: now,
                source: SpendSource::Live,
                detail: None,
                usage_usd: None,
                last_error: Some(err),
            },
        );
    }

    /// Upsert one month's total and category burn into `history`, capped at 24 months.
    pub fn record_history(
        &mut self,
        month: String,
        total_usd: f64,
        by_category: BTreeMap<String, f64>,
    ) {
        let entry = MonthHistory {
            month: month.clone(),
            total_usd: round_cents(total_usd),
            by_category: by_category
                .into_iter()
                .map(|(k, v)| (k, round_cents(v)))
                .collect(),
        };
        if let Some(existing) = self.history.iter_mut().find(|h| h.month == month) {
            *existing = entry;
        } else {
            self.history.push(entry);
            self.history.sort_by(|a, b| a.month.cmp(&b.month));
            if self.history.len() > MAX_HISTORY_MONTHS {
                let drop_n = self.history.len() - MAX_HISTORY_MONTHS;
                self.history.drain(..drop_n);
            }
        }
    }

    pub fn prune_alerts(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(ALERT_RETENTION_DAYS);
        self.alerts_sent.retain(|_, at| *at >= cutoff);
    }
}

/// Output of a single live metered poller run.
#[derive(Debug, Clone, PartialEq)]
pub struct MeteredReading {
    pub month: String,
    pub usd: f64,
    pub usage_usd: Option<f64>,
    pub detail: Option<String>,
}

/// Broker secrets required by a given metered poller.
pub fn poller_keys(poller: &str) -> &'static [&'static str] {
    match poller {
        "linode" => &["LINODE_PAT"],
        "cloudflare" => &["CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID"],
        "b2" => &["B2_KEY_ID", "B2_APP_KEY"],
        "github" => &["GITHUB_BILLING_TOKEN"],
        _ => &[],
    }
}

pub fn month_key(now: DateTime<Utc>) -> String {
    let d = now.with_timezone(&Local).date_naive();
    format!("{:04}-{:02}", d.year(), d.month())
}

fn round_cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

const MAX_SPEND_BODY_BYTES: u64 = 32 * 1024 * 1024;
const B2_MAX_PAGES: usize = 600;
const B2_PAGE_SIZE: usize = 5000;

fn build_agent(https_only: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(https_only)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .into()
}

fn resolve_root(env_var: &str, default_https: &str) -> Result<(String, bool)> {
    match test_root(env_var)? {
        Some(root) => Ok((root, true)),
        None => Ok((default_https.to_string(), false)),
    }
}

fn read_body_string(
    resp: &mut ureq::http::Response<ureq::Body>,
    method: &str,
    url: &str,
    secrets: &[&str],
) -> Result<String> {
    resp.body_mut()
        .with_config()
        .limit(MAX_SPEND_BODY_BYTES)
        .read_to_string()
        .map_err(|e| {
            anyhow::anyhow!(
                "{method} {url}: reading response: {}",
                scrub_many(secrets, &e.to_string())
            )
        })
}

fn get_json_status_with_agent(
    agent: &ureq::Agent,
    url: &str,
    allowed_root: &str,
    headers: &[(&str, &str)],
    secrets: &[&str],
) -> Result<(u16, serde_json::Value)> {
    let base = allowed_root.trim_end_matches('/');
    let same_prefix = format!("{base}/");
    let mut current = url.to_string();
    for _ in 0..=3 {
        let mut req = agent.get(&current);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut resp = req.call().map_err(|e| {
            anyhow::anyhow!("GET {current}: {}", scrub_many(secrets, &e.to_string()))
        })?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 307 | 308) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::trim);
            let next = match loc {
                Some(l) if l.starts_with('/') && !l.starts_with("//") => {
                    format!("{base}{l}")
                }
                Some(l) if l.starts_with(&same_prefix) => l.to_string(),
                _ => return Ok((status, serde_json::Value::Null)),
            };
            current = next;
            continue;
        }
        let body = read_body_string(&mut resp, "GET", &current, secrets)?;
        let parsed = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        return Ok((status, parsed));
    }
    Ok((310, serde_json::Value::Null))
}

fn get_json_with_agent(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    secrets: &[&str],
) -> Result<serde_json::Value> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req
        .call()
        .map_err(|e| anyhow::anyhow!("GET {url}: {}", scrub_many(secrets, &e.to_string())))?;
    let status = resp.status().as_u16();
    let body = read_body_string(&mut resp, "GET", url, secrets)?;
    if !(200..300).contains(&status) {
        bail!("GET {url}: HTTP {status}: {}", scrub_many(secrets, &body));
    }
    serde_json::from_str(&body).map_err(|e| {
        anyhow::anyhow!(
            "GET {url}: invalid JSON: {}",
            scrub_many(secrets, &e.to_string())
        )
    })
}

fn post_json_with_agent(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    payload: &str,
    secrets: &[&str],
) -> Result<serde_json::Value> {
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req
        .send(payload)
        .map_err(|e| anyhow::anyhow!("POST {url}: {}", scrub_many(secrets, &e.to_string())))?;
    let status = resp.status().as_u16();
    let body = read_body_string(&mut resp, "POST", url, secrets)?;
    if !(200..300).contains(&status) {
        bail!("POST {url}: HTTP {status}: {}", scrub_many(secrets, &body));
    }
    serde_json::from_str(&body).map_err(|e| {
        anyhow::anyhow!(
            "POST {url}: invalid JSON: {}",
            scrub_many(secrets, &e.to_string())
        )
    })
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        })
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn json_f64(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .or_else(|| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|f| f.is_finite() && *f >= 0.0)
        })
}

fn sum_field(rows: Option<&Vec<serde_json::Value>>, field: &str) -> f64 {
    rows.into_iter()
        .flatten()
        .filter_map(|r| r.pointer(&format!("/sum/{field}")).and_then(json_f64))
        .sum()
}

fn sum_action(rows: Option<&Vec<serde_json::Value>>, keep: impl Fn(&str) -> bool) -> f64 {
    rows.into_iter()
        .flatten()
        .filter(|r| {
            r.pointer("/dimensions/actionType")
                .and_then(|x| x.as_str())
                .is_some_and(&keep)
        })
        .filter_map(|r| r.pointer("/sum/requests").and_then(json_f64))
        .sum()
}

fn cloudflare_graphql_overage(
    agent: &ureq::Agent,
    root: &str,
    account_id: &str,
    auth: &str,
    secrets: &[&str],
    period_start: &str,
    today: &str,
) -> Option<f64> {
    let query = "query ($a: String!, $p: Date!, $d: Date!) { viewer { accounts(filter: { accountTag: $a }) { \
        w: workersInvocationsAdaptive(limit: 10, filter: { date_geq: $p, date_leq: $d }) { sum { requests cpuTimeUs } } \
        d1: d1AnalyticsAdaptiveGroups(limit: 10, filter: { date_geq: $p, date_leq: $d }) { sum { rowsRead rowsWritten } } \
        dor: durableObjectsInvocationsAdaptiveGroups(limit: 10, filter: { date_geq: $p, date_leq: $d }) { sum { requests } } \
        dop: durableObjectsPeriodicGroups(limit: 10, filter: { date_geq: $p, date_leq: $d }) { sum { duration rowsRead rowsWritten } } \
        kv: kvOperationsAdaptiveGroups(limit: 20, filter: { date_geq: $p, date_leq: $d }) { dimensions { actionType } sum { requests } } \
        r2: r2OperationsAdaptiveGroups(limit: 100, filter: { date_geq: $p, date_leq: $d }) { dimensions { actionType } sum { requests } } \
    } } }";
    let payload = serde_json::json!({
        "query": query,
        "variables": { "a": account_id, "p": period_start, "d": today },
    })
    .to_string();
    let v = post_json_with_agent(
        agent,
        &format!("{root}/client/v4/graphql"),
        &[("Authorization", auth)],
        &payload,
        secrets,
    )
    .ok()?;
    let acct = v.pointer("/data/viewer/accounts/0")?;
    let over = |used: f64, included: f64, price_per_m: f64| -> f64 {
        (used - included).max(0.0) * (price_per_m / 1e6)
    };
    let w = acct.get("w").and_then(|x| x.as_array());
    let d1 = acct.get("d1").and_then(|x| x.as_array());
    let dor = acct.get("dor").and_then(|x| x.as_array());
    let dop = acct.get("dop").and_then(|x| x.as_array());
    let kv = acct.get("kv").and_then(|x| x.as_array());
    let r2 = acct.get("r2").and_then(|x| x.as_array());
    let r2_is_b =
        |t: &str| t.starts_with("Get") || t.starts_with("Head") || t.starts_with("UsageSummary");
    let r2_is_free = |t: &str| t.starts_with("Delete") || t.starts_with("Abort");
    let total = over(sum_field(w, "requests"), 10e6, 0.30)
        + over(sum_field(w, "cpuTimeUs") / 1000.0, 30e6, 0.02)
        + over(sum_field(d1, "rowsRead"), 25e9, 0.001)
        + over(sum_field(d1, "rowsWritten"), 50e6, 1.0)
        + over(sum_field(dor, "requests"), 1e6, 0.15)
        + over(sum_field(dop, "duration"), 400e3, 12.5)
        + over(sum_field(dop, "rowsRead"), 25e9, 0.001)
        + over(sum_field(dop, "rowsWritten"), 50e6, 1.0)
        + over(sum_action(kv, |t| t == "read"), 10e6, 0.50)
        + over(sum_action(kv, |t| t == "write"), 1e6, 5.0)
        + over(sum_action(kv, |t| t == "delete"), 1e6, 5.0)
        + over(sum_action(kv, |t| t == "list"), 1e6, 5.0)
        + over(sum_action(r2, |t| !r2_is_free(t) && !r2_is_b(t)), 1e6, 4.5)
        + over(sum_action(r2, r2_is_b), 10e6, 0.36);
    Some(total)
}

#[allow(clippy::too_many_arguments)]
fn github_account_usage(
    agent: &ureq::Agent,
    root: &str,
    headers: &[(&str, &str)],
    secrets: &[&str],
    owner: &str,
    is_user: bool,
    month: &str,
    year: u32,
    month_num: u32,
) -> Result<(f64, f64)> {
    let prefix = if is_user {
        format!("/users/{owner}")
    } else {
        format!("/organizations/{owner}")
    };
    let usage = get_json_with_agent(
        agent,
        &format!("{root}{prefix}/settings/billing/usage?year={year}&month={month_num}"),
        headers,
        secrets,
    )?;
    let items = usage
        .get("usageItems")
        .and_then(|x| x.as_array())
        .with_context(|| format!("github billing response missing usageItems for {owner}"))?;
    let mut net_usd = 0.0;
    let mut repo_gross: BTreeMap<String, f64> = BTreeMap::new();
    for item in items {
        let date_matches = item
            .get("date")
            .and_then(|d| d.as_str())
            .is_none_or(|d| d.starts_with(month));
        if !date_matches {
            continue;
        }
        if let Some(net) = item.get("netAmount").and_then(json_f64) {
            net_usd += net;
        }
        if let Some(repo) = item.get("repositoryName").and_then(|x| x.as_str())
            && !repo.is_empty()
            && let Some(gross) = item.get("grossAmount").and_then(json_f64)
            && gross > 0.0
        {
            *repo_gross.entry(repo.to_string()).or_insert(0.0) += gross;
        }
    }
    let mut private_gross_usd = 0.0;
    for (repo, gross) in repo_gross {
        let is_public = match get_json_status_with_agent(
            agent,
            &format!("{root}/repos/{owner}/{repo}"),
            root,
            headers,
            secrets,
        ) {
            Ok((200, body)) => body.get("private").and_then(|x| x.as_bool()) == Some(false),
            _ => false,
        };
        if !is_public {
            private_gross_usd += gross;
        }
    }
    Ok((net_usd, private_gross_usd))
}

fn scrub_many(secrets: &[&str], text: &str) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if secret.len() >= 4 {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    scrub("", &out)
}

fn env_required(name: &str) -> Result<String> {
    let val = std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    val.with_context(|| format!("{name} is not in the environment"))
}

fn b2_host_allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = authority.split(':').next().unwrap_or("");
    host.ends_with(".backblazeb2.com")
}

/// Poll one configured read-only service balance/spend using environment secrets supplied by `broker`.
pub fn poll_live(
    poller: &str,
    cfg: &SubscriptionConfig,
    wallet: &WalletSummary,
    now: DateTime<Utc>,
) -> Result<MeteredReading> {
    let month = month_key(now);
    match poller {
        "gemini-prepay" => Ok(MeteredReading {
            month,
            usd: round_cents(wallet.spent_usd),
            usage_usd: Some(round_cents(wallet.spent_usd)),
            detail: Some(format!(
                "Prepay ${:.2} + Cloud ${:.2}",
                wallet.prepay_spent_usd, wallet.cloud_credit_spent_usd
            )),
        }),
        "linode" => {
            let pat = env_required("LINODE_PAT")?;
            let (root, loopback) = resolve_root("TENDER_LINODE_ROOT", "https://api.linode.com")?;
            let agent = build_agent(!loopback);
            let auth = format!("Bearer {pat}");
            let secrets = [pat.as_str(), auth.as_str()];
            let v = get_json_with_agent(
                &agent,
                &format!("{root}/v4/account"),
                &[("Authorization", &auth)],
                &secrets,
            )?;
            let uninvoiced = v
                .get("balance_uninvoiced")
                .and_then(|x| x.as_f64())
                .context("linode response missing balance_uninvoiced")?;
            if !uninvoiced.is_finite() || uninvoiced < 0.0 {
                bail!("linode returned invalid balance_uninvoiced");
            }
            let balance = v.get("balance").and_then(|x| x.as_f64());
            let mut detail = match balance {
                Some(b) => format!("balance ${b:.2}, uninvoiced ${uninvoiced:.2}"),
                None => format!("uninvoiced ${uninvoiced:.2}"),
            };
            if let Ok(tr) = get_json_with_agent(
                &agent,
                &format!("{root}/v4/account/transfer"),
                &[("Authorization", &auth)],
                &secrets,
            ) && let (Some(used), Some(quota)) = (
                tr.get("used").and_then(json_u64),
                tr.get("quota").and_then(json_u64),
            ) {
                detail.push_str(&format!(" · transfer {used}/{quota} GB"));
                if let Some(billable) = tr.get("billable").and_then(json_u64)
                    && billable > 0
                {
                    detail.push_str(&format!(", billable +{billable} GB"));
                }
            }
            Ok(MeteredReading {
                month,
                usd: round_cents(uninvoiced),
                usage_usd: (uninvoiced > 0.0).then_some(round_cents(uninvoiced)),
                detail: Some(detail),
            })
        }
        "cloudflare" => {
            let token = match std::env::var("CLOUDFLARE_BILLING_TOKEN") {
                Ok(v) if !v.trim().is_empty() => v,
                _ => env_required("CLOUDFLARE_API_TOKEN")?,
            };
            let account_id = env_required("CLOUDFLARE_ACCOUNT_ID")?;
            let (root, loopback) =
                resolve_root("TENDER_CLOUDFLARE_ROOT", "https://api.cloudflare.com")?;
            let agent = build_agent(!loopback);
            let auth = format!("Bearer {token}");
            let secrets = [token.as_str(), auth.as_str()];
            let v = get_json_with_agent(
                &agent,
                &format!("{root}/client/v4/accounts/{account_id}/subscriptions"),
                &[("Authorization", &auth)],
                &secrets,
            )?;
            let items = v
                .get("result")
                .and_then(|x| x.as_array())
                .context("cloudflare response missing result array")?;
            let mut base_usd = 0.0;
            let mut active = 0usize;
            let mut period_start: Option<String> = None;
            for item in items {
                let state = item.get("state").and_then(|x| x.as_str()).unwrap_or("");
                if !state.is_empty() && !state.eq_ignore_ascii_case("Paid") {
                    continue;
                }
                active += 1;
                if let Some(ps) = item
                    .get("current_period_start")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.get(0..10))
                {
                    let keep = period_start.as_deref().is_none_or(|cur| ps < cur);
                    if keep {
                        period_start = Some(ps.to_string());
                    }
                }
                let price = item
                    .get("price")
                    .and_then(|x| x.as_f64())
                    .filter(|p| p.is_finite() && *p >= 0.0)
                    .unwrap_or(0.0);
                let freq = item
                    .get("frequency")
                    .and_then(|x| x.as_str())
                    .unwrap_or("monthly");
                let norm = match freq.to_ascii_lowercase().as_str() {
                    "yearly" | "annual" => price / 12.0,
                    "quarterly" => price / 3.0,
                    "weekly" => price * (52.0 / 12.0),
                    _ => price,
                };
                base_usd += norm;
            }

            let mut policy_overage_usd = 0.0;
            let mut saw_extra = false;
            if let Ok(pol) = get_json_with_agent(
                &agent,
                &format!("{root}/client/v4/accounts/{account_id}/billing/spend-policies"),
                &[("Authorization", &auth)],
                &secrets,
            ) && let Some(list) = pol.get("result").and_then(|x| x.as_array())
            {
                saw_extra = true;
                for p in list {
                    if p.get("enabled").and_then(|x| x.as_bool()) == Some(true)
                        && let Some(cents) =
                            p.pointer("/current_state/balance_cents").and_then(json_f64)
                    {
                        policy_overage_usd += cents / 100.0;
                    }
                }
            }

            let mut r2_total_bytes: u64 = 0;
            let mut r2_buckets = 0usize;
            let mut saw_r2 = false;
            if let Ok(rb) = get_json_with_agent(
                &agent,
                &format!("{root}/client/v4/accounts/{account_id}/r2/buckets"),
                &[("Authorization", &auth)],
                &secrets,
            ) && let Some(buckets) = rb.pointer("/result/buckets").and_then(|x| x.as_array())
            {
                saw_r2 = true;
                saw_extra = true;
                for b in buckets {
                    if let Some(name) = b.get("name").and_then(|x| x.as_str()) {
                        r2_buckets += 1;
                        if let Ok(usage) = get_json_with_agent(
                            &agent,
                            &format!(
                                "{root}/client/v4/accounts/{account_id}/r2/buckets/{name}/usage"
                            ),
                            &[("Authorization", &auth)],
                            &secrets,
                        ) && let Some(res) = usage.get("result")
                        {
                            let payload_b = res.get("payloadSize").and_then(json_u64).unwrap_or(0);
                            let meta_b = res.get("metadataSize").and_then(json_u64).unwrap_or(0);
                            r2_total_bytes = r2_total_bytes
                                .saturating_add(payload_b)
                                .saturating_add(meta_b);
                        }
                    }
                }
            }
            let r2_gb = r2_total_bytes as f64 / 1e9;
            let r2_storage_overage_usd = (r2_gb - 10.0).max(0.0) * 0.015;

            let today = now.format("%Y-%m-%d").to_string();
            let p_start = period_start.unwrap_or_else(|| format!("{month}-01"));
            let gql_overage_usd = cloudflare_graphql_overage(
                &agent,
                &root,
                &account_id,
                &auth,
                &secrets,
                &p_start,
                &today,
            )
            .inspect(|_| saw_extra = true)
            .unwrap_or(0.0);

            let overage_usd =
                round_cents(policy_overage_usd.max(gql_overage_usd) + r2_storage_overage_usd);
            let total_usd = round_cents(base_usd + overage_usd);
            let detail = if saw_extra {
                let mut d = format!("base ${base_usd:.2} · overage ${overage_usd:.2}");
                if saw_r2 {
                    d.push_str(&format!(" · R2 {r2_gb:.2} GB ({r2_buckets} buckets)"));
                }
                d
            } else {
                format!("{active} active subscription(s)")
            };
            Ok(MeteredReading {
                month,
                usd: total_usd,
                usage_usd: (overage_usd > 0.0).then_some(overage_usd),
                detail: Some(detail),
            })
        }
        "b2" => {
            let key_id = env_required("B2_KEY_ID")?;
            let app_key = env_required("B2_APP_KEY")?;
            let (root, loopback) = resolve_root("TENDER_B2_ROOT", "https://api.backblazeb2.com")?;
            let agent = build_agent(!loopback);
            let basic = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{key_id}:{app_key}"))
            );
            let auth_resp = get_json_with_agent(
                &agent,
                &format!("{root}/b2api/v3/b2_authorize_account"),
                &[("Authorization", &basic)],
                &[&app_key, &basic],
            )?;
            let account_id = auth_resp
                .get("accountId")
                .and_then(|x| x.as_str())
                .context("b2 authorize response missing accountId")?;
            let auth_token = auth_resp
                .get("authorizationToken")
                .and_then(|x| x.as_str())
                .context("b2 authorize response missing authorizationToken")?;
            let scoped_bucket_id = auth_resp
                .pointer("/apiInfo/storageApi/bucketId")
                .and_then(|x| x.as_str());
            let api_url = if loopback {
                root.clone()
            } else {
                let raw_api = auth_resp
                    .pointer("/apiInfo/storageApi/apiUrl")
                    .and_then(|x| x.as_str())
                    .context("b2 authorize response missing apiInfo.storageApi.apiUrl")?;
                if !b2_host_allowed(raw_api) {
                    bail!("b2 authorize returned untrusted apiUrl");
                }
                raw_api.trim_end_matches('/').to_string()
            };
            let mut list_payload = serde_json::json!({ "accountId": account_id });
            if let Some(bid) = scoped_bucket_id {
                list_payload["bucketId"] = serde_json::Value::String(bid.to_string());
            }
            let secrets = [app_key.as_str(), basic.as_str(), auth_token];
            let list_resp = post_json_with_agent(
                &agent,
                &format!("{api_url}/b2api/v3/b2_list_buckets"),
                &[("Authorization", auth_token)],
                &list_payload.to_string(),
                &secrets,
            )?;
            let bucket_arr = list_resp.get("buckets").and_then(|x| x.as_array());
            let buckets = bucket_arr.map(|a| a.len()).unwrap_or(0);
            if let Some(m) = list_resp
                .get("monthly_usd")
                .and_then(|x| x.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                let u = round_cents(m);
                return Ok(MeteredReading {
                    month,
                    usd: u,
                    usage_usd: Some(u),
                    detail: Some(format!("{buckets} bucket(s) active")),
                });
            }
            if let Some(bytes) = list_resp.get("storage_bytes").and_then(|x| x.as_f64()) {
                let u = round_cents((bytes.max(0.0) / 1_000_000_000.0) * 0.006);
                return Ok(MeteredReading {
                    month,
                    usd: u,
                    usage_usd: Some(u),
                    detail: Some(format!("{buckets} bucket(s) active")),
                });
            }

            let mut total_bytes: u64 = 0;
            let mut total_files: u64 = 0;
            let mut hidden_files: u64 = 0;
            let mut unfinished_files: u64 = 0;
            let mut partial = false;
            if let Some(arr) = bucket_arr {
                for b in arr {
                    let Some(bid) = b
                        .get("bucketId")
                        .and_then(|x| x.as_str())
                        .or(scoped_bucket_id)
                    else {
                        continue;
                    };
                    let mut start_name: Option<String> = None;
                    let mut start_id: Option<String> = None;
                    let mut pages = 0usize;
                    while pages < B2_MAX_PAGES {
                        let mut body = serde_json::json!({
                            "bucketId": bid,
                            "maxFileCount": B2_PAGE_SIZE,
                        });
                        if let Some(sn) = &start_name {
                            body["startFileName"] = serde_json::Value::String(sn.clone());
                            if let Some(si) = &start_id {
                                body["startFileId"] = serde_json::Value::String(si.clone());
                            }
                        }
                        let page = post_json_with_agent(
                            &agent,
                            &format!("{api_url}/b2api/v3/b2_list_file_versions"),
                            &[("Authorization", auth_token)],
                            &body.to_string(),
                            &secrets,
                        )?;
                        pages += 1;
                        if let Some(files) = page.get("files").and_then(|x| x.as_array()) {
                            for f in files {
                                if f.get("action").and_then(|x| x.as_str()) == Some("hide") {
                                    hidden_files += 1;
                                } else {
                                    total_files += 1;
                                    total_bytes = total_bytes.saturating_add(
                                        f.get("contentLength").and_then(json_u64).unwrap_or(0),
                                    );
                                }
                            }
                        }
                        start_name = page
                            .get("nextFileName")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        start_id = page
                            .get("nextFileId")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if start_name.is_none() {
                            break;
                        }
                    }
                    if start_name.is_some() {
                        partial = true;
                    }
                    if let Ok(uf) = post_json_with_agent(
                        &agent,
                        &format!("{api_url}/b2api/v3/b2_list_unfinished_large_files"),
                        &[("Authorization", auth_token)],
                        &serde_json::json!({ "bucketId": bid, "maxFileCount": 100 }).to_string(),
                        &secrets,
                    ) && let Some(files) = uf.get("files").and_then(|x| x.as_array())
                    {
                        unfinished_files += files.len() as u64;
                    }
                }
            }
            let total_gb = total_bytes as f64 / 1_000_000_000.0;
            let billable_gb = (total_gb - 10.0).max(0.0);
            let usd = round_cents((billable_gb / 1000.0) * 6.0);
            let mut detail = format!(
                "{buckets} bucket(s) · {total_gb:.1} GB ({total_files} files, {hidden_files} hidden"
            );
            if unfinished_files > 0 {
                detail.push_str(&format!(", {unfinished_files} unfinished"));
            }
            if partial {
                detail.push_str(", partial");
            }
            detail.push(')');
            Ok(MeteredReading {
                month,
                usd,
                usage_usd: Some(usd),
                detail: Some(detail),
            })
        }
        "github" => {
            let token = env_required("GITHUB_BILLING_TOKEN")?;
            let (root, loopback) = resolve_root("TENDER_GITHUB_ROOT", "https://api.github.com")?;
            let agent = build_agent(!loopback);
            let auth = format!("Bearer {token}");
            let secrets = [token.as_str(), auth.as_str()];
            let headers = [
                ("Authorization", auth.as_str()),
                ("Accept", "application/vnd.github+json"),
                ("User-Agent", "tender"),
            ];
            let (year, month_num) = month
                .split_once('-')
                .and_then(|(y, m)| Some((y.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
                .unwrap_or((now.year() as u32, now.month()));
            let user = get_json_with_agent(&agent, &format!("{root}/user"), &headers, &secrets)?;
            let login = user
                .get("login")
                .and_then(|x| x.as_str())
                .context("github /user response missing login")?;
            let mut plan_usd = match user
                .pointer("/plan/name")
                .and_then(|x| x.as_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref()
            {
                Some("pro") => 4.0,
                _ => 0.0,
            };
            let (mut net_usd, mut private_gross_usd) = github_account_usage(
                &agent, &root, &headers, &secrets, login, true, &month, year, month_num,
            )?;
            for org in &cfg.orgs {
                if let Ok(info) =
                    get_json_with_agent(&agent, &format!("{root}/orgs/{org}"), &headers, &secrets)
                    && info
                        .pointer("/plan/name")
                        .and_then(|x| x.as_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("team"))
                {
                    let seats = info
                        .pointer("/plan/seats")
                        .and_then(json_u64)
                        .unwrap_or(1)
                        .max(1);
                    plan_usd += 4.0 * seats as f64;
                }
                let (o_net, o_priv) = github_account_usage(
                    &agent, &root, &headers, &secrets, org, false, &month, year, month_num,
                )?;
                net_usd += o_net;
                private_gross_usd += o_priv;
            }
            let total_usd = round_cents(plan_usd + net_usd);
            let usage_usd = round_cents(private_gross_usd.max(net_usd));
            let detail = if cfg.orgs.is_empty() && plan_usd == 0.0 && private_gross_usd == 0.0 {
                format!("account {login}")
            } else {
                format!(
                    "{} accts · plans ${plan_usd:.2} · overage ${net_usd:.2} · priv ${private_gross_usd:.2}",
                    1 + cfg.orgs.len()
                )
            };
            Ok(MeteredReading {
                month,
                usd: total_usd,
                usage_usd: Some(usage_usd),
                detail: Some(detail),
            })
        }
        other => bail!("`{other}` has no live spend poller"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenewalUrgency {
    Overdue,
    Urgent,
    Soon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Warn,
    Critical,
}

/// One alert produced from budget caps, spend spikes, or upcoming renewals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendAlert {
    pub id: String,
    pub severity: AlertSeverity,
    pub title: String,
    pub body: String,
    /// True for cap breaches, spikes, overdue, and <= urgent_days renewals.
    pub surfaces_on_lamp: bool,
    /// Optional short label used directly in the compact bar lamp pill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lamp_tag: Option<String>,
}

/// One normalized subscription or metered service entry for CLI and Tier 5 UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendItem {
    pub key: String,
    pub name: String,
    pub category: String,
    pub cadence: Cadence,
    pub poller: String,
    pub base_amount_usd: f64,
    pub metered_usd: Option<f64>,
    pub previous_month_usd: Option<f64>,
    pub monthly_usd: f64,
    pub annual_usd: f64,
    pub monthly_cap_usd: Option<f64>,
    pub over_cap: bool,
    pub spike_pct: Option<f64>,
    pub next_renewal: Option<NaiveDate>,
    pub days_until_renewal: Option<i64>,
    pub renewal_urgency: Option<RenewalUrgency>,
    pub auto_renew: bool,
    pub read_at: Option<DateTime<Utc>>,
    pub source: Option<SpendSource>,
    pub stale: bool,
    pub detail: Option<String>,
    pub last_error: Option<String>,
    pub url: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CategoryBurn {
    pub category: String,
    pub monthly_usd: f64,
    pub annual_usd: f64,
    pub share_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonthForecast {
    pub month: String,
    pub label: String,
    pub base_monthly_usd: f64,
    pub renewals_usd: f64,
    pub total_usd: f64,
    pub renewing: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendSummary {
    pub month: String,
    pub monthly_total_usd: f64,
    pub annual_total_usd: f64,
    pub monthly_cap_usd: Option<f64>,
    pub cap_utilization_pct: Option<f64>,
    pub items: Vec<SpendItem>,
    pub by_category: Vec<CategoryBurn>,
    pub forecast_12m: Vec<MonthForecast>,
    pub history: Vec<MonthHistory>,
    pub alerts: Vec<SpendAlert>,
    pub has_polled_services: bool,
}

impl SpendSummary {
    pub fn next_renewal(&self) -> Option<&SpendItem> {
        self.items
            .iter()
            .filter(|i| {
                i.next_renewal.is_some()
                    && matches!(i.cadence, Cadence::Annual | Cadence::Quarterly)
            })
            .min_by_key(|i| i.days_until_renewal.unwrap_or(i64::MAX))
            .or_else(|| {
                self.items
                    .iter()
                    .filter(|i| i.next_renewal.is_some())
                    .min_by_key(|i| i.days_until_renewal.unwrap_or(i64::MAX))
            })
    }

    pub fn lamp_alerts(&self) -> impl Iterator<Item = &SpendAlert> {
        self.alerts.iter().filter(|a| a.surfaces_on_lamp)
    }
}

fn next_monthly_date(today: NaiveDate, day: u8) -> NaiveDate {
    let cur_dom = u32::from(day).min(days_in_month(today.year(), today.month()));
    if let Some(d) = NaiveDate::from_ymd_opt(today.year(), today.month(), cur_dom)
        && d >= today
    {
        return d;
    }
    let (ny, nm) = add_months(today.year(), today.month(), 1);
    let next_dom = u32::from(day).min(days_in_month(ny, nm));
    NaiveDate::from_ymd_opt(ny, nm, next_dom).unwrap_or(today)
}

fn project_renewal_dates(
    start: NaiveDate,
    cadence: Cadence,
    window_start: (i32, u32),
    window_end: (i32, u32),
) -> Vec<(i32, u32)> {
    let step = match cadence {
        Cadence::Annual => 12,
        Cadence::Quarterly => 3,
        _ => return Vec::new(),
    };
    let start_idx = start.year() * 12 + start.month() as i32 - 1;
    let ws = window_start.0 * 12 + window_start.1 as i32 - 1;
    let we = window_end.0 * 12 + window_end.1 as i32 - 1;
    let mut out = Vec::new();
    let mut idx = start_idx;
    while idx < ws {
        idx += step;
    }
    while idx <= we {
        out.push((idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1));
        idx += step;
    }
    out
}

fn short_month(m: u32) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    }
}

/// Compute burn totals, category shares, 12-month renewal forecast, and alerts.
pub fn summarize(
    cfg: &Config,
    state: &SpendState,
    wallet: &WalletSummary,
    now: DateTime<Utc>,
) -> SpendSummary {
    let today = now.with_timezone(&Local).date_naive();
    let month = format!("{:04}-{:02}", today.year(), today.month());
    let mut items = Vec::with_capacity(cfg.subscriptions.len());
    let mut cat_totals: BTreeMap<String, f64> = BTreeMap::new();
    let mut alerts = Vec::new();
    let mut has_polled_services = false;

    for (key, sub) in &cfg.subscriptions {
        let poller = sub.poller().to_string();
        if poller != "manual" {
            has_polled_services = true;
        }
        let rec = state.metered.get(key);
        let (metered_usd, previous_month_usd, usage_usd, read_at, source, detail, last_error) =
            if poller == "gemini-prepay" {
                let prev = rec.and_then(|r| {
                    if r.current_month != month {
                        Some(r.current_usd)
                    } else {
                        r.previous_month_usd
                    }
                });
                (
                    Some(round_cents(wallet.spent_usd)),
                    prev,
                    Some(round_cents(wallet.spent_usd)),
                    Some(now),
                    Some(SpendSource::Live),
                    Some(format!(
                        "Prepay ${:.2} + Cloud ${:.2}",
                        wallet.prepay_spent_usd, wallet.cloud_credit_spent_usd
                    )),
                    None,
                )
            } else if let Some(r) = rec {
                let (cur, prev, usage) = if r.current_month == month {
                    (Some(r.current_usd), r.previous_month_usd, r.usage_usd)
                } else {
                    (None, Some(r.current_usd), None)
                };
                (
                    cur,
                    prev,
                    usage,
                    Some(r.read_at),
                    Some(r.source),
                    r.detail.clone(),
                    r.last_error.clone(),
                )
            } else {
                (None, None, None, None, None, None, None)
            };

        let monthly_usd = match sub.cadence {
            Cadence::Metered => metered_usd.unwrap_or(sub.amount_usd),
            Cadence::Monthly => metered_usd
                .map(|m| m.max(sub.amount_usd))
                .unwrap_or(sub.amount_usd),
            Cadence::Quarterly => sub.amount_usd / 3.0,
            Cadence::Annual => sub.amount_usd / 12.0,
        };
        let monthly_usd = round_cents(monthly_usd);
        let annual_usd = round_cents(monthly_usd * 12.0);
        let category = sub.category();
        *cat_totals.entry(category.clone()).or_insert(0.0) += monthly_usd;

        let next_renewal = sub.renew_date.or_else(|| {
            if sub.cadence == Cadence::Monthly {
                sub.renew_day.map(|d| next_monthly_date(today, d))
            } else {
                None
            }
        });
        let days_until_renewal = next_renewal.map(|d| (d - today).num_days());
        let tracks_renewal_alert =
            sub.renew_date.is_some() || matches!(sub.cadence, Cadence::Annual | Cadence::Quarterly);
        let renewal_urgency = if tracks_renewal_alert {
            days_until_renewal.and_then(|days| {
                if days < 0 {
                    Some(RenewalUrgency::Overdue)
                } else if days <= i64::from(cfg.budget.renewal_urgent_days) {
                    Some(RenewalUrgency::Urgent)
                } else if days <= i64::from(cfg.budget.renewal_warn_days) {
                    Some(RenewalUrgency::Soon)
                } else {
                    None
                }
            })
        } else {
            None
        };

        let over_cap = sub.monthly_cap_usd.is_some_and(|cap| monthly_usd > cap);
        let spike_pct = if cfg.budget.spike_pct > 0 {
            metered_usd.filter(|cur| *cur > 0.0).and_then(|cur| {
                let baseline = previous_month_usd
                    .filter(|b| *b > 0.0)
                    .or_else(|| (sub.amount_usd > 0.0).then_some(sub.amount_usd))?;
                let pct = cur / baseline * 100.0;
                (pct >= f64::from(cfg.budget.spike_pct)).then_some((pct * 10.0).round() / 10.0)
            })
        } else {
            None
        };

        let stale = poller != "manual"
            && poller != "gemini-prepay"
            && read_at.is_none_or(|at| (now - at).num_hours() >= STALE_METERED_HOURS);

        let name = sub.name(key);
        if over_cap && let Some(cap) = sub.monthly_cap_usd {
            alerts.push(SpendAlert {
                id: format!("cap:{key}:{month}"),
                severity: AlertSeverity::Critical,
                title: format!("{name} over monthly cap"),
                body: format!("${monthly_usd:.2} this month exceeds ${cap:.2} cap."),
                surfaces_on_lamp: true,
                lamp_tag: Some("CAP".into()),
            });
        }
        if sub.alert_on_usage
            && !over_cap
            && let Some(u) = usage_usd
            && u > 0.0
        {
            alerts.push(SpendAlert {
                id: format!("usage:{key}:{month}"),
                severity: AlertSeverity::Warn,
                title: format!("{name} private usage detected"),
                body: format!("${u:.2} metered usage recorded this month."),
                surfaces_on_lamp: true,
                lamp_tag: Some("USE".into()),
            });
        }
        if let Some(pct) = spike_pct {
            alerts.push(SpendAlert {
                id: format!("spike:{key}:{month}"),
                severity: AlertSeverity::Warn,
                title: format!("{name} spend spike"),
                body: format!("Current month (${monthly_usd:.2}) is {pct:.0}% of baseline."),
                surfaces_on_lamp: true,
                lamp_tag: Some("SPIKE".into()),
            });
        }
        if let (Some(date), Some(days), Some(urgency)) =
            (next_renewal, days_until_renewal, renewal_urgency)
        {
            match urgency {
                RenewalUrgency::Overdue => alerts.push(SpendAlert {
                    id: format!("renewal:{key}:{date}:urgent"),
                    severity: AlertSeverity::Critical,
                    title: format!("{name} renewal overdue"),
                    body: format!("${:.2} was due {date} ({}d ago).", sub.amount_usd, -days),
                    surfaces_on_lamp: true,
                    lamp_tag: Some("OVER".into()),
                }),
                RenewalUrgency::Urgent => alerts.push(SpendAlert {
                    id: format!("renewal:{key}:{date}:urgent"),
                    severity: AlertSeverity::Critical,
                    title: format!("{name} renews in {days}d"),
                    body: format!("${:.2} due on {date}.", sub.amount_usd),
                    surfaces_on_lamp: true,
                    lamp_tag: Some(format!("REN {days}d")),
                }),
                RenewalUrgency::Soon => alerts.push(SpendAlert {
                    id: format!("renewal:{key}:{date}:soon"),
                    severity: AlertSeverity::Warn,
                    title: format!("{name} renews in {days}d"),
                    body: format!("${:.2} due on {date}.", sub.amount_usd),
                    surfaces_on_lamp: false,
                    lamp_tag: None,
                }),
            }
        }

        items.push(SpendItem {
            key: key.clone(),
            name,
            category,
            cadence: sub.cadence,
            poller,
            base_amount_usd: sub.amount_usd,
            metered_usd,
            previous_month_usd,
            monthly_usd,
            annual_usd,
            monthly_cap_usd: sub.monthly_cap_usd,
            over_cap,
            spike_pct,
            next_renewal,
            days_until_renewal,
            renewal_urgency,
            auto_renew: sub.auto_renew,
            read_at,
            source,
            stale,
            detail,
            last_error,
            url: sub.url.clone(),
            note: sub.note.clone(),
        });
    }

    let monthly_total_usd = round_cents(items.iter().map(|i| i.monthly_usd).sum());
    let annual_total_usd = round_cents(monthly_total_usd * 12.0);
    let monthly_cap_usd = (cfg.budget.monthly_cap_usd > 0.0).then_some(cfg.budget.monthly_cap_usd);
    let cap_utilization_pct = monthly_cap_usd.map(|cap| (monthly_total_usd / cap * 100.0).round());

    if let Some(cap) = monthly_cap_usd
        && monthly_total_usd > cap
    {
        alerts.insert(
            0,
            SpendAlert {
                id: format!("cap:total:{month}"),
                severity: AlertSeverity::Critical,
                title: "Monthly spend cap exceeded".into(),
                body: format!("${monthly_total_usd:.2}/mo exceeds ${cap:.2}/mo total cap."),
                surfaces_on_lamp: true,
                lamp_tag: Some("CAP".into()),
            },
        );
    }

    // Sort alerts: Critical first, then lamp-visible, then id.
    alerts.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then(b.surfaces_on_lamp.cmp(&a.surfaces_on_lamp))
            .then(a.id.cmp(&b.id))
    });

    let mut by_category: Vec<CategoryBurn> = cat_totals
        .into_iter()
        .map(|(category, m)| {
            let monthly_usd = round_cents(m);
            let share_pct = if monthly_total_usd > 0.0 {
                (monthly_usd / monthly_total_usd * 1000.0).round() / 10.0
            } else {
                0.0
            };
            CategoryBurn {
                category,
                monthly_usd,
                annual_usd: round_cents(monthly_usd * 12.0),
                share_pct,
            }
        })
        .collect();
    by_category.sort_by(|a, b| {
        b.monthly_usd
            .total_cmp(&a.monthly_usd)
            .then(a.category.cmp(&b.category))
    });

    let base_monthly_usd = round_cents(
        items
            .iter()
            .filter(|i| matches!(i.cadence, Cadence::Monthly | Cadence::Metered))
            .map(|i| i.monthly_usd)
            .sum(),
    );
    let win_start = (today.year(), today.month());
    let win_end = add_months(win_start.0, win_start.1, 11);
    let mut forecast_12m: Vec<MonthForecast> = (0..12)
        .map(|offset| {
            let (y, m) = add_months(win_start.0, win_start.1, offset);
            MonthForecast {
                month: format!("{y:04}-{m:02}"),
                label: short_month(m).into(),
                base_monthly_usd,
                renewals_usd: 0.0,
                total_usd: base_monthly_usd,
                renewing: Vec::new(),
            }
        })
        .collect();
    for item in &items {
        if let Some(date) = item.next_renewal
            && matches!(item.cadence, Cadence::Annual | Cadence::Quarterly)
        {
            for (y, m) in project_renewal_dates(date, item.cadence, win_start, win_end) {
                let ym = format!("{y:04}-{m:02}");
                if let Some(slot) = forecast_12m.iter_mut().find(|f| f.month == ym) {
                    slot.renewals_usd = round_cents(slot.renewals_usd + item.base_amount_usd);
                    slot.total_usd = round_cents(slot.base_monthly_usd + slot.renewals_usd);
                    slot.renewing.push(item.name.clone());
                }
            }
        }
    }

    SpendSummary {
        month,
        monthly_total_usd,
        annual_total_usd,
        monthly_cap_usd,
        cap_utilization_pct,
        items,
        by_category,
        forecast_12m,
        history: state.history.clone(),
        alerts,
        has_polled_services,
    }
}

/// Dispatch unsent alerts to Telegraph via `notify-send` and persist sent IDs to `spend.json`.
pub fn dispatch_alerts(
    paths: &Paths,
    cfg: &Config,
    alerts: &[SpendAlert],
    now: DateTime<Utc>,
) -> Result<usize> {
    if !cfg.budget.telegraph_alerts
        || alerts.is_empty()
        || std::env::var_os("TENDER_NO_NOTIFY").is_some()
    {
        return Ok(0);
    }
    dispatch_alerts_with(&paths.spend_file(), alerts, now, send_telegraph)
}

pub(crate) fn dispatch_alerts_with(
    spend_path: &Path,
    alerts: &[SpendAlert],
    now: DateTime<Utc>,
    mut sender: impl FnMut(&SpendAlert) -> Result<()>,
) -> Result<usize> {
    if alerts.is_empty() {
        return Ok(0);
    }
    let state = SpendState::load(spend_path)?;
    let unsent: Vec<&SpendAlert> = alerts
        .iter()
        .filter(|a| !state.alerts_sent.contains_key(&a.id))
        .collect();
    if unsent.is_empty() {
        return Ok(0);
    }
    let mut delivered = Vec::new();
    for alert in unsent {
        if sender(alert).is_ok() {
            delivered.push(alert.id.clone());
        }
    }
    if !delivered.is_empty() {
        SpendState::update(spend_path, |st| {
            st.prune_alerts(now);
            for id in &delivered {
                st.alerts_sent.insert(id.clone(), now);
            }
        })?;
    }
    Ok(delivered.len())
}

fn send_telegraph(alert: &SpendAlert) -> Result<()> {
    let urgency = match alert.severity {
        AlertSeverity::Critical => "critical",
        AlertSeverity::Warn => "normal",
    };
    let status = Command::new("notify-send")
        .args([
            "-a",
            "Tender",
            "-u",
            urgency,
            "--",
            &alert.title,
            &alert.body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running notify-send")?;
    if !status.success() {
        bail!("notify-send exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Activity;
    use crate::testing::TempDir;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn base_wallet() -> WalletSummary {
        crate::ledger::summarize_wallet(
            &crate::ledger::State::default(),
            &[],
            &Config::default(),
            dt("2026-12-15T12:00:00Z"),
            Activity::default(),
        )
    }

    #[test]
    fn normalizes_cadences_forecasts_renewals_and_detects_cap_and_spikes() {
        let mut cfg = Config::default();
        cfg.budget.monthly_cap_usd = 60.0;
        cfg.budget.spike_pct = 135;
        cfg.budget.renewal_warn_days = 30;
        cfg.budget.renewal_urgent_days = 7;

        cfg.subscriptions.insert(
            "cf".into(),
            SubscriptionConfig {
                name: Some("Cloudflare".into()),
                category: Some("cloud".into()),
                amount_usd: 5.0,
                cadence: Cadence::Monthly,
                poller: Some("cloudflare".into()),
                ..Default::default()
            },
        );
        cfg.subscriptions.insert(
            "linode".into(),
            SubscriptionConfig {
                name: Some("Linode".into()),
                category: Some("cloud".into()),
                amount_usd: 12.0,
                cadence: Cadence::Metered,
                poller: Some("linode".into()),
                monthly_cap_usd: Some(20.0),
                ..Default::default()
            },
        );
        cfg.subscriptions.insert(
            "suno".into(),
            SubscriptionConfig {
                name: Some("Suno".into()),
                category: Some("ai".into()),
                amount_usd: 288.0,
                cadence: Cadence::Annual,
                renew_date: NaiveDate::from_ymd_opt(2026, 12, 20),
                ..Default::default()
            },
        );
        cfg.subscriptions.insert(
            "proton".into(),
            SubscriptionConfig {
                name: Some("Proton".into()),
                category: Some("security".into()),
                amount_usd: 120.0,
                cadence: Cadence::Annual,
                renew_date: NaiveDate::from_ymd_opt(2027, 1, 5),
                ..Default::default()
            },
        );
        cfg.subscriptions.insert(
            "pest".into(),
            SubscriptionConfig {
                name: Some("Pest Control".into()),
                category: Some("home".into()),
                amount_usd: 108.0,
                cadence: Cadence::Quarterly,
                renew_date: NaiveDate::from_ymd_opt(2027, 2, 1),
                ..Default::default()
            },
        );

        let now = dt("2026-12-15T12:00:00Z");
        let mut st = SpendState::default();
        st.record_metered("linode", "2026-11", 10.0, SpendSource::Live, None, now);
        // Rollover into 2026-12 preserves 10.0 as previous_month_usd and triggers spike + cap.
        st.record_metered("linode", "2026-12", 24.0, SpendSource::Live, None, now);

        let sum = summarize(&cfg, &st, &base_wallet(), now);
        // 5 (cf) + 24 (linode) + 24 (suno/12) + 10 (proton/12) + 36 (pest/3) = 99.0
        assert!(
            (sum.monthly_total_usd - 99.0).abs() < 1e-6,
            "{}",
            sum.monthly_total_usd
        );
        assert!((sum.annual_total_usd - 1188.0).abs() < 1e-6);

        let linode = sum.items.iter().find(|i| i.key == "linode").unwrap();
        assert_eq!(linode.previous_month_usd, Some(10.0));
        assert!(linode.over_cap);
        assert_eq!(linode.spike_pct, Some(240.0));

        let suno = sum.items.iter().find(|i| i.key == "suno").unwrap();
        assert_eq!(suno.renewal_urgency, Some(RenewalUrgency::Urgent));
        let proton = sum.items.iter().find(|i| i.key == "proton").unwrap();
        assert_eq!(proton.renewal_urgency, Some(RenewalUrgency::Soon));

        // 12-month forecast catches Suno in Dec 2026, Proton in Jan 2027, Pest every 3 months.
        assert_eq!(sum.forecast_12m.len(), 12);
        assert!((sum.forecast_12m[0].renewals_usd - 288.0).abs() < 1e-6);
        assert!((sum.forecast_12m[1].renewals_usd - 120.0).abs() < 1e-6);
        assert!((sum.forecast_12m[2].renewals_usd - 108.0).abs() < 1e-6);
        assert!((sum.forecast_12m[5].renewals_usd - 108.0).abs() < 1e-6);

        // Urgent renewal lights the lamp; 21-day soon renewal does not.
        assert!(
            sum.alerts
                .iter()
                .any(|a| a.id == "cap:total:2026-12" && a.surfaces_on_lamp)
        );
        assert!(
            sum.alerts
                .iter()
                .any(|a| a.id == "renewal:suno:2026-12-20:urgent" && a.surfaces_on_lamp)
        );
        assert!(
            sum.alerts
                .iter()
                .any(|a| a.id == "renewal:proton:2027-01-05:soon" && !a.surfaces_on_lamp)
        );

        // alert_on_usage stays quiet at $0 and warns on the lamp once non-zero usage lands.
        let mut ucfg = Config::default();
        ucfg.subscriptions.insert(
            "github".into(),
            SubscriptionConfig {
                name: Some("GitHub".into()),
                amount_usd: 8.0,
                cadence: Cadence::Monthly,
                monthly_cap_usd: Some(8.0),
                alert_on_usage: true,
                poller: Some("github".into()),
                ..Default::default()
            },
        );
        let mut ust = SpendState::default();
        ust.record_metered_with_usage(
            "github",
            "2026-12",
            8.0,
            Some(0.0),
            SpendSource::Live,
            None,
            now,
        );
        assert!(
            summarize(&ucfg, &ust, &base_wallet(), now)
                .alerts
                .is_empty()
        );
        ust.record_metered_with_usage(
            "github",
            "2026-12",
            8.0,
            Some(4.78),
            SpendSource::Live,
            None,
            now,
        );
        let usum = summarize(&ucfg, &ust, &base_wallet(), now);
        assert!(usum.alerts.iter().any(|a| {
            a.id == "usage:github:2026-12"
                && a.severity == AlertSeverity::Warn
                && a.surfaces_on_lamp
        }));
    }

    #[test]
    fn telegraph_alerts_deduplicate_by_id() {
        let dir = TempDir::new("spend-dedup");
        let path = dir.path().join("spend.json");
        let alerts = vec![
            SpendAlert {
                id: "renewal:suno:2027-11-13:soon".into(),
                severity: AlertSeverity::Warn,
                title: "Suno renews in 30d".into(),
                body: "$288 due".into(),
                surfaces_on_lamp: false,
                lamp_tag: None,
            },
            SpendAlert {
                id: "renewal:suno:2027-11-13:urgent".into(),
                severity: AlertSeverity::Critical,
                title: "Suno renews in 7d".into(),
                body: "$288 due".into(),
                surfaces_on_lamp: true,
                lamp_tag: Some("REN 7d".into()),
            },
        ];
        let mut sent = Vec::new();
        let now = dt("2027-10-14T12:00:00Z");
        let n1 = dispatch_alerts_with(&path, &alerts, now, |a| {
            sent.push(a.id.clone());
            Ok(())
        })
        .unwrap();
        let n2 = dispatch_alerts_with(&path, &alerts, now + Duration::hours(1), |a| {
            sent.push(a.id.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(n1, 2);
        assert_eq!(n2, 0);
        assert_eq!(sent.len(), 2);
    }

    #[test]
    fn scrub_many_redacts_secrets_from_errors() {
        let s = scrub_many(
            &["super-secret-token"],
            "bad auth Bearer super-secret-token!",
        );
        assert!(!s.contains("super-secret-token"));
        assert!(s.contains("[REDACTED]"));
    }

    #[test]
    fn loopback_pollers_parse_and_scrub_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            for _ in 0..32 {
                let (mut sock, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let mut req = Vec::new();
                let mut chunk = [0u8; 1024];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&req[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let first_line = String::from_utf8_lossy(&req)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                if path == "/__stop" {
                    let _ = write!(
                        sock,
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    );
                    break;
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let body_str = String::from_utf8_lossy(body_bytes);
                let loc_moved = format!("http://127.0.0.1:{port}/repositories/42");
                let mut extra_hdr = String::new();
                let (status, body) = if path == "/v4/account" {
                    (200, r#"{"balance": 0.0, "balance_uninvoiced": 14.37}"#)
                } else if path == "/v4/account/transfer" {
                    (200, r#"{"used": 12, "quota": 1000, "billable": 0}"#)
                } else if path == "/client/v4/accounts/acct123/subscriptions" {
                    (
                        200,
                        r#"{"result": [{"state": "Paid", "price": 5.0, "frequency": "monthly", "current_period_start": "2026-12-05T00:00:00Z"}]}"#,
                    )
                } else if path == "/client/v4/accounts/acct123/billing/spend-policies" {
                    (
                        200,
                        r#"{"result": [{"product_id": "workers", "enabled": true, "current_state": {"balance_cents": 250}}]}"#,
                    )
                } else if path == "/client/v4/accounts/acct123/r2/buckets" {
                    (200, r#"{"result": {"buckets": [{"name": "media"}]}}"#)
                } else if path == "/client/v4/accounts/acct123/r2/buckets/media/usage" {
                    (
                        200,
                        r#"{"result": {"payloadSize": "110000000000", "metadataSize": "0"}}"#,
                    )
                } else if path == "/client/v4/graphql" {
                    (
                        200,
                        r#"{"data": {"viewer": {"accounts": [{"w": [{"sum": {"requests": 1000, "cpuTimeUs": 1000}}], "d1": [], "dor": [], "dop": [], "kv": [], "r2": []}]}}}"#,
                    )
                } else if path == "/b2api/v3/b2_authorize_account" {
                    (
                        200,
                        r#"{"accountId": "acc1", "authorizationToken": "tok-b2-secret", "apiInfo": {"storageApi": {"apiUrl": "http://127.0.0.1", "bucketId": "b-scoped"}}}"#,
                    )
                } else if path == "/b2api/v3/b2_list_buckets" {
                    assert!(
                        body_str.contains("b-scoped"),
                        "missing bucketId: {body_str}"
                    );
                    (
                        200,
                        r#"{"buckets": [{"bucketId": "b-scoped", "bucketName": "priv"}]}"#,
                    )
                } else if path == "/b2api/v3/b2_list_file_versions" {
                    if body_str.contains("startFileName") {
                        (
                            200,
                            r#"{"files": [{"action": "upload", "contentLength": 60000000000}, {"action": "hide", "contentLength": 99999999999}], "nextFileName": null, "nextFileId": null}"#,
                        )
                    } else {
                        (
                            200,
                            r#"{"files": [{"action": "upload", "contentLength": 50000000000}], "nextFileName": "f2", "nextFileId": "id2"}"#,
                        )
                    }
                } else if path == "/b2api/v3/b2_list_unfinished_large_files" {
                    (200, r#"{"files": [{"fileId": "u1"}]}"#)
                } else if path == "/user" {
                    (200, r#"{"login": "nate", "plan": {"name": "pro"}}"#)
                } else if path.starts_with("/users/nate/settings/billing/usage") {
                    (
                        200,
                        r#"{"usageItems": [{"date": "2026-12-01", "netAmount": 0.0, "grossAmount": 1.0, "repositoryName": "pub"}, {"date": "2026-12-01", "netAmount": 0.0, "grossAmount": 3.0, "repositoryName": "moved"}, {"date": "2026-12-01", "netAmount": 0.0, "grossAmount": 0.5, "repositoryName": "evil"}]}"#,
                    )
                } else if path == "/orgs/myorg" {
                    (200, r#"{"plan": {"name": "team", "seats": 1}}"#)
                } else if path.starts_with("/organizations/myorg/settings/billing/usage") {
                    (
                        200,
                        r#"{"usageItems": [{"date": "2026-12-01", "netAmount": 2.0, "grossAmount": 5.5, "repositoryName": "priv"}]}"#,
                    )
                } else if path == "/repos/nate/pub" || path == "/repositories/42" {
                    (200, r#"{"private": false}"#)
                } else if path == "/repos/nate/moved" {
                    extra_hdr = format!("Location: {loc_moved}\r\n");
                    (301, r#"{}"#)
                } else if path == "/repos/nate/evil" {
                    extra_hdr = "Location: https://evil.example/leak\r\n".into();
                    (301, r#"{}"#)
                } else if path == "/repos/myorg/priv" {
                    (404, r#"{"message": "Not Found"}"#)
                } else {
                    (404, r#"{"error": "unexpected"}"#)
                };
                write!(
                    sock,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_hdr}\r\n{body}",
                    body.len()
                )
                .unwrap();
                let _ = sock.flush();
                let _ = sock.shutdown(std::net::Shutdown::Write);
            }
        });

        let root = format!("http://127.0.0.1:{port}");
        let now = dt("2026-12-15T12:00:00Z");
        let wallet = base_wallet();
        let cfg = SubscriptionConfig {
            orgs: vec!["myorg".into()],
            ..Default::default()
        };

        // SAFETY: single-threaded check inside this dedicated test binary invocation.
        unsafe {
            std::env::set_var("TENDER_LINODE_ROOT", &root);
            std::env::set_var("LINODE_PAT", "linode-test-secret");
            std::env::set_var("TENDER_CLOUDFLARE_ROOT", &root);
            std::env::set_var("CLOUDFLARE_API_TOKEN", "cf-test-secret");
            std::env::set_var("CLOUDFLARE_ACCOUNT_ID", "acct123");
            std::env::set_var("TENDER_B2_ROOT", &root);
            std::env::set_var("B2_KEY_ID", "b2id");
            std::env::set_var("B2_APP_KEY", "b2-test-secret");
            std::env::set_var("TENDER_GITHUB_ROOT", &root);
            std::env::set_var("GITHUB_BILLING_TOKEN", "gh-test-secret");
        }
        let lin = poll_live("linode", &cfg, &wallet, now).unwrap();
        assert!((lin.usd - 14.37).abs() < 1e-6);
        assert!(lin.detail.unwrap().contains("12/1000 GB"));

        // base $5 + policy overage $2.50 + R2 (110 - 10) * $0.015 = $9.00
        let cf = poll_live("cloudflare", &cfg, &wallet, now).unwrap();
        assert!((cf.usd - 9.0).abs() < 1e-6, "{cf:?}");
        assert_eq!(cf.usage_usd, Some(4.0));
        assert!(cf.detail.unwrap().contains("R2 110.00 GB"));

        // 50 GB + 60 GB = 110 GB (hidden ignored); (110 - 10) / 1000 * 6 = $0.60
        let b2 = poll_live("b2", &cfg, &wallet, now).unwrap();
        assert!((b2.usd - 0.60).abs() < 1e-6, "{b2:?}");
        let b2_detail = b2.detail.unwrap();
        assert!(b2_detail.contains("110.0 GB"), "{b2_detail}");
        assert!(b2_detail.contains("1 hidden"), "{b2_detail}");
        assert!(b2_detail.contains("1 unfinished"), "{b2_detail}");

        // Pro ($4) + Team ($4) + net ($2) = $10; moved public repo ignored ($3.0),
        // cross-origin redirect not followed ($0.5) + priv ($5.5) = $6.0
        let gh = poll_live("github", &cfg, &wallet, now).unwrap();
        assert!((gh.usd - 10.0).abs() < 1e-6, "{gh:?}");
        assert_eq!(gh.usage_usd, Some(6.0));
        assert!(gh.detail.unwrap().contains("priv $6.00"));

        let _ = std::net::TcpStream::connect(("127.0.0.1", port)).and_then(|mut s| {
            write!(
                s,
                "GET /__stop HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            )
        });
        srv.join().unwrap();
    }
}
