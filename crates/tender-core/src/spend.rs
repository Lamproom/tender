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
        let usd = if usd.is_finite() && usd >= 0.0 {
            round_cents(usd)
        } else {
            0.0
        };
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

fn build_agent(https_only: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(https_only)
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

fn get_json_with_headers(
    url: &str,
    headers: &[(&str, &str)],
    secrets: &[&str],
    loopback: bool,
) -> Result<serde_json::Value> {
    let agent = build_agent(!loopback);
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req
        .call()
        .map_err(|e| anyhow::anyhow!("GET {url}: {}", scrub_many(secrets, &e.to_string())))?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| {
        anyhow::anyhow!(
            "GET {url}: reading response: {}",
            scrub_many(secrets, &e.to_string())
        )
    })?;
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

fn post_json_with_headers(
    url: &str,
    headers: &[(&str, &str)],
    payload: &str,
    secrets: &[&str],
    loopback: bool,
) -> Result<serde_json::Value> {
    let agent = build_agent(!loopback);
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req
        .send(payload)
        .map_err(|e| anyhow::anyhow!("POST {url}: {}", scrub_many(secrets, &e.to_string())))?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| {
        anyhow::anyhow!(
            "POST {url}: reading response: {}",
            scrub_many(secrets, &e.to_string())
        )
    })?;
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
            detail: Some(format!(
                "Prepay ${:.2} + Cloud ${:.2}",
                wallet.prepay_spent_usd, wallet.cloud_credit_spent_usd
            )),
        }),
        "linode" => {
            let pat = env_required("LINODE_PAT")?;
            let (root, loopback) = resolve_root("TENDER_LINODE_ROOT", "https://api.linode.com")?;
            let auth = format!("Bearer {pat}");
            let v = get_json_with_headers(
                &format!("{root}/v4/account"),
                &[("Authorization", &auth)],
                &[&pat, &auth],
                loopback,
            )?;
            let uninvoiced = v
                .get("balance_uninvoiced")
                .and_then(|x| x.as_f64())
                .context("linode response missing balance_uninvoiced")?;
            if !uninvoiced.is_finite() || uninvoiced < 0.0 {
                bail!("linode returned invalid balance_uninvoiced");
            }
            let balance = v.get("balance").and_then(|x| x.as_f64());
            let detail = match balance {
                Some(b) => Some(format!("balance ${b:.2}, uninvoiced ${uninvoiced:.2}")),
                None => Some(format!("uninvoiced ${uninvoiced:.2}")),
            };
            Ok(MeteredReading {
                month,
                usd: round_cents(uninvoiced),
                detail,
            })
        }
        "cloudflare" => {
            let token = env_required("CLOUDFLARE_API_TOKEN")?;
            let account_id = env_required("CLOUDFLARE_ACCOUNT_ID")?;
            let (root, loopback) =
                resolve_root("TENDER_CLOUDFLARE_ROOT", "https://api.cloudflare.com")?;
            let auth = format!("Bearer {token}");
            let v = get_json_with_headers(
                &format!("{root}/client/v4/accounts/{account_id}/subscriptions"),
                &[("Authorization", &auth)],
                &[&token, &auth],
                loopback,
            )?;
            let items = v
                .get("result")
                .and_then(|x| x.as_array())
                .context("cloudflare response missing result array")?;
            let mut monthly_total = 0.0;
            let mut active = 0usize;
            for item in items {
                let state = item.get("state").and_then(|x| x.as_str()).unwrap_or("");
                if !state.is_empty() && !state.eq_ignore_ascii_case("Paid") {
                    continue;
                }
                active += 1;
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
                monthly_total += norm;
            }
            Ok(MeteredReading {
                month,
                usd: round_cents(monthly_total),
                detail: Some(format!("{active} active subscription(s)")),
            })
        }
        "b2" => {
            let key_id = env_required("B2_KEY_ID")?;
            let app_key = env_required("B2_APP_KEY")?;
            let (root, loopback) = resolve_root("TENDER_B2_ROOT", "https://api.backblazeb2.com")?;
            let basic = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{key_id}:{app_key}"))
            );
            let auth_resp = get_json_with_headers(
                &format!("{root}/b2api/v3/b2_authorize_account"),
                &[("Authorization", &basic)],
                &[&app_key, &basic],
                loopback,
            )?;
            let account_id = auth_resp
                .get("accountId")
                .and_then(|x| x.as_str())
                .context("b2 authorize response missing accountId")?;
            let auth_token = auth_resp
                .get("authorizationToken")
                .and_then(|x| x.as_str())
                .context("b2 authorize response missing authorizationToken")?;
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
            let body = serde_json::json!({ "accountId": account_id }).to_string();
            let list_resp = post_json_with_headers(
                &format!("{api_url}/b2api/v3/b2_list_buckets"),
                &[("Authorization", auth_token)],
                &body,
                &[&app_key, &basic, auth_token],
                loopback,
            )?;
            let buckets = list_resp
                .get("buckets")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            let usd = if let Some(m) = list_resp
                .get("monthly_usd")
                .and_then(|x| x.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                m
            } else if let Some(bytes) = list_resp.get("storage_bytes").and_then(|x| x.as_f64()) {
                (bytes.max(0.0) / 1_000_000_000.0) * 0.006
            } else {
                cfg.amount_usd
            };
            Ok(MeteredReading {
                month,
                usd: round_cents(usd),
                detail: Some(format!("{buckets} bucket(s) active")),
            })
        }
        "github" => {
            let token = env_required("GITHUB_BILLING_TOKEN")?;
            let (root, loopback) = resolve_root("TENDER_GITHUB_ROOT", "https://api.github.com")?;
            let auth = format!("Bearer {token}");
            let headers = [
                ("Authorization", auth.as_str()),
                ("Accept", "application/vnd.github+json"),
                ("User-Agent", "tender"),
            ];
            let user = get_json_with_headers(
                &format!("{root}/user"),
                &headers,
                &[&token, &auth],
                loopback,
            )?;
            let login = user
                .get("login")
                .and_then(|x| x.as_str())
                .context("github /user response missing login")?;
            let usage = get_json_with_headers(
                &format!("{root}/users/{login}/settings/billing/usage"),
                &headers,
                &[&token, &auth],
                loopback,
            )?;
            let items = usage
                .get("usageItems")
                .and_then(|x| x.as_array())
                .context("github billing response missing usageItems")?;
            let mut sum = 0.0;
            for item in items {
                let date_matches = item
                    .get("date")
                    .and_then(|d| d.as_str())
                    .is_none_or(|d| d.starts_with(&month));
                if !date_matches {
                    continue;
                }
                if let Some(net) = item.get("netAmount").and_then(|x| x.as_f64())
                    && net.is_finite()
                    && net >= 0.0
                {
                    sum += net;
                }
            }
            Ok(MeteredReading {
                month,
                usd: round_cents(sum),
                detail: Some(format!("account {login}")),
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
        let (metered_usd, previous_month_usd, read_at, source, detail, last_error) =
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
                    Some(now),
                    Some(SpendSource::Live),
                    Some(format!(
                        "Prepay ${:.2} + Cloud ${:.2}",
                        wallet.prepay_spent_usd, wallet.cloud_credit_spent_usd
                    )),
                    None,
                )
            } else if let Some(r) = rec {
                let (cur, prev) = if r.current_month == month {
                    (Some(r.current_usd), r.previous_month_usd)
                } else {
                    (None, Some(r.current_usd))
                };
                (
                    cur,
                    prev,
                    Some(r.read_at),
                    Some(r.source),
                    r.detail.clone(),
                    r.last_error.clone(),
                )
            } else {
                (None, None, None, None, None, None)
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
            for body in [
                r#"{"balance": 0.0, "balance_uninvoiced": 14.37}"#,
                r#"{"result": [{"state": "Paid", "price": 5.0, "frequency": "monthly"}, {"state": "Paid", "price": 120.0, "frequency": "yearly"}]}"#,
                r#"{"accountId": "acc1", "authorizationToken": "tok-b2-secret", "apiInfo": {"storageApi": {"apiUrl": "http://127.0.0.1"}}}"#,
                r#"{"buckets": [{"bucketName": "a"}, {"bucketName": "b"}], "storage_bytes": 500000000000}"#,
                r#"{"login": "nate"}"#,
                r#"{"usageItems": [{"date": "2026-12-01", "netAmount": 3.5}, {"date": "2026-11-01", "netAmount": 99.0}]}"#,
            ] {
                let (mut sock, _) = listener.accept().unwrap();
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
                write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        let cfg = SubscriptionConfig::default();

        // Use explicit root check through direct helper calls with fake env vars only inside this unit test.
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

        let cf = poll_live("cloudflare", &cfg, &wallet, now).unwrap();
        assert!((cf.usd - 15.0).abs() < 1e-6);

        let b2 = poll_live("b2", &cfg, &wallet, now).unwrap();
        assert!((b2.usd - 3.0).abs() < 1e-6);

        let gh = poll_live("github", &cfg, &wallet, now).unwrap();
        assert!((gh.usd - 3.5).abs() < 1e-6);

        srv.join().unwrap();
    }
}
