//! Configuration model stored in `~/.config/tender/config.toml`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Larger than any real Prepay balance; keeps sums finite.
pub const MAX_DEPOSIT_USD: f64 = 1_000_000.0;

/// Fallback 5-hour Antigravity cap before a complete 429 window has been seen.
pub const DEFAULT_ANTIGRAVITY_CAP: u32 = 107;

/// Where the displayed Antigravity 5-hour cap came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapSource {
    /// Explicitly pinned via `antigravity_estimated_cap` in config.toml.
    Config,
    /// Learned from local transcripts (a complete 429 window, or usage exceeding the prior cap).
    Learned,
    /// Built-in default before anything has been learned or configured.
    #[default]
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    /// Layer-shell namespace of the bar itself (queried via `bar-anchor`).
    pub namespace: String,
    pub drawer_width: i32,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            namespace: "waybar".to_string(),
            drawer_width: 388,
        }
    }
}

/// `[theme_sync]`: the drawer's font. The drawer has the look every bar-anchor drawer shares; its
/// `from` and `accent` keys, which once followed Waybar's colors, are ignored (unknown keys here
/// are allowed, so old configs still load).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeSyncConfig {
    /// The drawer's font family; unset keeps the shared drawer font.
    pub font: Option<String>,
}

/// What one credit costs to use, shown as "about N of these left".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostConfig {
    pub label: String,
    pub credits: u64,
}

/// What lights the lamp: a watched service running out, or one being ready to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyMode {
    /// Yellow or red while a watched service is empty, listing each one and its wait.
    #[default]
    Empty,
    /// Green while a watched service has something left, gray once all of them are spent.
    Full,
}

/// Which of a service's meters can make it count as empty (and light the lamp).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertOn {
    /// Credits at or below `empty_below`, or no downloads left.
    #[default]
    Both,
    /// Only credits at or below `empty_below`.
    Credits,
    /// Only no downloads left (Suno, whose song credits always outlast its downloads).
    Downloads,
}

impl AlertOn {
    pub fn credits(self) -> bool {
        matches!(self, AlertOn::Both | AlertOn::Credits)
    }

    pub fn downloads(self) -> bool {
        matches!(self, AlertOn::Both | AlertOn::Downloads)
    }
}

/// One subscription that refills credits every month: `[credits.<key>]` in config.toml.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CreditConfig {
    /// Shown in the drawer. Defaults to a name for the known keys, else the key.
    pub name: Option<String>,
    /// How the balance is read: `elevenlabs` and `meshy` read the API through broker, `suno`
    /// through tender's own sign-in (`tender credits login suno`), `manual` waits for
    /// `tender credits set`. Defaults to the key when it is one of those.
    pub reader: Option<String>,
    /// Drawer section: `audio`, `3d`, `images`, `video`, `text` or anything else.
    pub group: Option<String>,
    pub plan: Option<String>,
    /// Credits each month. The API's own limit wins when a reading has one.
    pub allowance: Option<u64>,
    /// Download credits each month (Suno), when the plan meters downloads separately.
    pub downloads: Option<u64>,
    /// Day of the month the credits come back (1-31; past a month's end means its last day).
    /// Unset means unknown: tender learns it from the first refill it sees.
    pub reset_day: Option<u8>,
    /// `HH:MM` on that day.
    pub reset_time: String,
    /// `local` or `utc`: the clock `reset_time` is read on.
    pub reset_tz: String,
    /// At or below this many credits the service counts as empty (the cheapest useful job).
    pub empty_below: u64,
    /// `both`, `credits` or `downloads`: which meter running out counts as empty.
    pub alert_on: AlertOn,
    /// Usage or billing page opened from the drawer.
    pub url: Option<String>,
    pub costs: Vec<CostConfig>,
}

impl Default for CreditConfig {
    fn default() -> Self {
        Self {
            name: None,
            reader: None,
            group: None,
            plan: None,
            allowance: None,
            downloads: None,
            reset_day: None,
            reset_time: "00:00".to_string(),
            reset_tz: "local".to_string(),
            empty_below: 0,
            alert_on: AlertOn::Both,
            url: None,
            costs: Vec::new(),
        }
    }
}

pub const READERS: [&str; 4] = ["elevenlabs", "meshy", "suno", "manual"];

impl CreditConfig {
    pub fn reader(&self, key: &str) -> &str {
        match self.reader.as_deref() {
            Some(r) => r,
            None if READERS.contains(&key) => READERS
                .iter()
                .find(|r| **r == key)
                .copied()
                .unwrap_or("manual"),
            None => "manual",
        }
    }

    pub fn name(&self, key: &str) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        match key {
            "elevenlabs" => "ElevenLabs".into(),
            "meshy" => "Meshy".into(),
            "suno" => "Suno".into(),
            other => {
                let mut c = other.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            }
        }
    }

    pub fn group(&self, key: &str) -> String {
        if let Some(g) = &self.group {
            return g.clone();
        }
        match key {
            "elevenlabs" | "suno" => "audio".into(),
            "meshy" => "3d".into(),
            _ => "other".into(),
        }
    }

    pub fn is_utc(&self) -> bool {
        self.reset_tz.eq_ignore_ascii_case("utc")
    }

    /// `reset_time` as hours and minutes. Validated on load.
    pub fn reset_hm(&self) -> (u32, u32) {
        parse_hm(&self.reset_time).unwrap_or((0, 0))
    }

    fn validate(&self, key: &str) -> Result<()> {
        let at = |what: &str| format!("[credits.{key}] {what}");
        if !key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            || key.is_empty()
        {
            bail!("[credits.{key}]: keys are lower case letters, digits, - and _");
        }
        if let Some(r) = &self.reader
            && !READERS.contains(&r.as_str())
        {
            bail!(
                "{}",
                at(&format!("reader must be one of {}", READERS.join(", ")))
            );
        }
        if let Some(d) = self.reset_day
            && !(1..=31).contains(&d)
        {
            bail!("{}", at("reset_day must be between 1 and 31"));
        }
        if parse_hm(&self.reset_time).is_none() {
            bail!("{}", at("reset_time must be HH:MM, like \"00:49\""));
        }
        if !self.is_utc() && !self.reset_tz.eq_ignore_ascii_case("local") {
            bail!("{}", at("reset_tz must be \"local\" or \"utc\""));
        }
        if self.costs.iter().any(|c| c.credits == 0) {
            bail!("{}", at("a cost must be at least 1 credit"));
        }
        Ok(())
    }
}

pub fn parse_hm(raw: &str) -> Option<(u32, u32)> {
    let (h, m) = raw.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// Monthly Google Cloud / Developer Program credit (`[cloud_credit]` in config.toml)
/// that applies to Gemini API usage before touching Prepay cash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CloudCreditConfig {
    /// USD granted each month (0 disables scheduled grants).
    pub monthly_usd: f64,
    /// Day of the month the grant lands (1-31; past a month's end means its last day).
    pub reset_day: Option<u8>,
    /// `HH:MM` on that day.
    pub reset_time: String,
    /// `local` or `utc`: the clock `reset_time` is read on.
    pub reset_tz: String,
    /// Months each grant remains valid (default 12; 0 means no expiration).
    pub valid_months: u16,
    /// Optional start date (`"YYYY-MM-DD"`) to backfill monthly grants on first sync.
    pub since: Option<chrono::NaiveDate>,
}

impl Default for CloudCreditConfig {
    fn default() -> Self {
        Self {
            monthly_usd: 0.0,
            reset_day: None,
            reset_time: "00:00".to_string(),
            reset_tz: "local".to_string(),
            valid_months: 12,
            since: None,
        }
    }
}

impl CloudCreditConfig {
    pub fn enabled(&self) -> bool {
        self.monthly_usd > 0.0 && self.reset_day.is_some()
    }

    pub fn is_utc(&self) -> bool {
        self.reset_tz.eq_ignore_ascii_case("utc")
    }

    /// `reset_time` as hours and minutes. Validated on load.
    pub fn reset_hm(&self) -> (u32, u32) {
        parse_hm(&self.reset_time).unwrap_or((0, 0))
    }

    fn validate(&self) -> Result<()> {
        if !(0.0..=MAX_DEPOSIT_USD).contains(&self.monthly_usd) {
            bail!("[cloud_credit] monthly_usd must be between 0 and {MAX_DEPOSIT_USD}");
        }
        if let Some(d) = self.reset_day
            && !(1..=31).contains(&d)
        {
            bail!("[cloud_credit] reset_day must be between 1 and 31");
        }
        if self.monthly_usd > 0.0 && self.reset_day.is_none() {
            bail!("[cloud_credit] reset_day is required when monthly_usd > 0");
        }
        if parse_hm(&self.reset_time).is_none() {
            bail!("[cloud_credit] reset_time must be HH:MM, like \"00:00\"");
        }
        if !self.is_utc() && !self.reset_tz.eq_ignore_ascii_case("local") {
            bail!("[cloud_credit] reset_tz must be \"local\" or \"utc\"");
        }
        if self.valid_months > 120 {
            bail!("[cloud_credit] valid_months must be between 0 and 120");
        }
        Ok(())
    }
}

/// Recurring spend budget, spike detection, and renewal alert settings (`[budget]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    /// Total monthly spend cap in USD (0 disables the cap alert).
    pub monthly_cap_usd: f64,
    /// Alert when a metered service hits at least this percent of its baseline (0 disables).
    pub spike_pct: u16,
    /// Send a normal Telegraph notice when an explicit/annual/quarterly renewal is within this many days.
    pub renewal_warn_days: u16,
    /// Send an urgent Telegraph notice and light the lamp within this many days of renewal.
    pub renewal_urgent_days: u16,
    /// Deliver deduplicated alerts through `notify-send` (Telegraph).
    pub telegraph_alerts: bool,
    /// How often `tender bar` polls metered services through already-live broker grants (0 disables).
    pub spend_read_every_mins: u64,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            monthly_cap_usd: 0.0,
            spike_pct: 135,
            renewal_warn_days: 30,
            renewal_urgent_days: 7,
            telegraph_alerts: true,
            spend_read_every_mins: 60,
        }
    }
}

impl BudgetConfig {
    fn validate(&self) -> Result<()> {
        if !(0.0..=MAX_DEPOSIT_USD).contains(&self.monthly_cap_usd) {
            bail!("[budget] monthly_cap_usd must be between 0 and {MAX_DEPOSIT_USD}");
        }
        if self.spike_pct != 0 && self.spike_pct < 100 {
            bail!("[budget] spike_pct must be 0 (disabled) or at least 100");
        }
        if self.renewal_warn_days > 0 && self.renewal_urgent_days > self.renewal_warn_days {
            bail!("[budget] renewal_urgent_days must not exceed renewal_warn_days");
        }
        Ok(())
    }
}

/// Billing cycle for one `[subscriptions.<key>]` entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cadence {
    #[default]
    Monthly,
    Quarterly,
    Annual,
    Metered,
}

pub const SPEND_POLLERS: [&str; 6] = [
    "manual",
    "cloudflare",
    "linode",
    "b2",
    "github",
    "gemini-prepay",
];

/// One recurring subscription, annual renewal, or metered cloud service (`[subscriptions.<key>]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubscriptionConfig {
    pub name: Option<String>,
    pub category: Option<String>,
    /// Base recurring price per `cadence` (or baseline monthly estimate for `metered`).
    pub amount_usd: f64,
    pub cadence: Cadence,
    /// Explicit next renewal date (`"YYYY-MM-DD"`).
    pub renew_date: Option<chrono::NaiveDate>,
    /// Day of month (1-31) for routine monthly renewals when `renew_date` is unset.
    pub renew_day: Option<u8>,
    pub auto_renew: bool,
    /// Optional per-service monthly spend cap in USD (0 flags any spend above $0).
    pub monthly_cap_usd: Option<f64>,
    /// GitHub organizations to poll alongside the authenticated user (`poller = "github"`).
    #[serde(default)]
    pub orgs: Vec<String>,
    /// Emit a warning alert whenever non-zero metered/private usage is recorded this month.
    #[serde(default)]
    pub alert_on_usage: bool,
    /// Optional read-only poller (`manual`, `cloudflare`, `linode`, `b2`, `github`, `gemini-prepay`).
    pub poller: Option<String>,
    pub url: Option<String>,
    pub note: Option<String>,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            name: None,
            category: None,
            amount_usd: 0.0,
            cadence: Cadence::Monthly,
            renew_date: None,
            renew_day: None,
            auto_renew: true,
            monthly_cap_usd: None,
            orgs: Vec::new(),
            alert_on_usage: false,
            poller: None,
            url: None,
            note: None,
        }
    }
}

impl SubscriptionConfig {
    pub fn name(&self, key: &str) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        match key {
            "cloudflare" => "Cloudflare".into(),
            "linode" => "Linode".into(),
            "b2" => "Backblaze B2".into(),
            "github" => "GitHub".into(),
            "gemini-prepay" => "Gemini API Prepay".into(),
            "suno" => "Suno".into(),
            "elevenlabs" => "ElevenLabs".into(),
            "meshy" => "Meshy".into(),
            "proton" => "Proton".into(),
            "1password" => "1Password".into(),
            other => {
                let mut c = other.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            }
        }
    }

    pub fn category(&self) -> String {
        self.category
            .as_deref()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "other".into())
    }

    pub fn poller(&self) -> &str {
        self.poller.as_deref().unwrap_or("manual")
    }

    fn validate(&self, key: &str) -> Result<()> {
        let at = |what: &str| format!("[subscriptions.{key}] {what}");
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            bail!("[subscriptions.{key}]: keys are lower case letters, digits, - and _");
        }
        if !(0.0..=MAX_DEPOSIT_USD).contains(&self.amount_usd) {
            bail!(
                "{}",
                at(&format!(
                    "amount_usd must be between 0 and {MAX_DEPOSIT_USD}"
                ))
            );
        }
        if let Some(d) = self.renew_day
            && !(1..=31).contains(&d)
        {
            bail!("{}", at("renew_day must be between 1 and 31"));
        }
        if let Some(cap) = self.monthly_cap_usd
            && !(0.0..=MAX_DEPOSIT_USD).contains(&cap)
        {
            bail!(
                "{}",
                at(&format!(
                    "monthly_cap_usd must be between 0 and {MAX_DEPOSIT_USD}"
                ))
            );
        }
        for org in &self.orgs {
            if org.is_empty()
                || !org
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!(
                    "{}",
                    at(&format!(
                        "invalid org `{org}` (use letters, digits, - and _)"
                    ))
                );
            }
        }
        if let Some(p) = &self.poller
            && !SPEND_POLLERS.contains(&p.as_str())
        {
            bail!(
                "{}",
                at(&format!(
                    "poller must be one of {}",
                    SPEND_POLLERS.join(", ")
                ))
            );
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtraSubscriptionsFile {
    #[serde(default)]
    subscriptions: BTreeMap<String, SubscriptionConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub antigravity_window_hours: u64,
    /// Optional manual override for the 5-hour Antigravity cap; when unset, tender learns it.
    pub antigravity_estimated_cap: Option<u32>,
    pub low_threshold_pct: u8,
    pub api_active_hold_secs: u64,
    pub api_warn_pct: u8,
    pub default_model: String,
    pub default_deposit_usd: f64,
    pub max_single_call_usd: f64,
    pub billing_url: String,
    pub antigravity_brain_dirs: Vec<String>,
    pub bar: BarConfig,
    pub theme_sync: ThemeSyncConfig,
    /// How often `tender bar` reads balances through a broker grant that is already live.
    /// It never asks for one; 0 turns these reads off.
    pub credit_read_every_mins: u64,
    /// An empty service whose refill is further away than this turns the lamp red.
    pub credit_long_wait_days: u64,
    /// `empty` (the default) or `full`: see [`NotifyMode`].
    pub notify_mode: NotifyMode,
    /// Services the lamp leaves out: `antigravity` or a `[credits.<key>]` key. The drawer still
    /// shows them.
    pub notify_exclude: Vec<String>,
    pub cloud_credit: CloudCreditConfig,
    pub credits: BTreeMap<String, CreditConfig>,
    pub budget: BudgetConfig,
    /// Extra TOML files containing `[subscriptions.*]` entries (for private household bills kept
    /// outside shared dot-files). Missing files are skipped; explicit entries in `config.toml` win.
    pub subscriptions_files: Vec<String>,
    pub subscriptions: BTreeMap<String, SubscriptionConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            antigravity_window_hours: 5,
            antigravity_estimated_cap: None,
            low_threshold_pct: 20,
            api_active_hold_secs: 600,
            api_warn_pct: 85,
            default_model: "gemini-nano-banana-2.1".to_string(),
            default_deposit_usd: 100.0,
            max_single_call_usd: 0.50,
            billing_url: "https://aistudio.google.com/billing".to_string(),
            antigravity_brain_dirs: Vec::new(),
            bar: BarConfig::default(),
            theme_sync: ThemeSyncConfig::default(),
            credit_read_every_mins: 15,
            credit_long_wait_days: 7,
            notify_mode: NotifyMode::Empty,
            notify_exclude: Vec::new(),
            cloud_credit: CloudCreditConfig::default(),
            credits: BTreeMap::new(),
            budget: BudgetConfig::default(),
            subscriptions_files: Vec::new(),
            subscriptions: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Load configuration from `path`, returning `Config::default()` if the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg: Self = match std::fs::read_to_string(path) {
            Ok(raw) => toml::from_str(&raw)
                .with_context(|| format!("invalid config at {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading config {}", path.display()));
            }
        };
        let files = cfg.subscriptions_files.clone();
        for raw_file in files {
            let expanded = crate::paths::expand_tilde(&raw_file);
            let extra_path = if expanded.is_relative() {
                path.parent()
                    .map(|dir| dir.join(&expanded))
                    .unwrap_or(expanded)
            } else {
                expanded
            };
            let raw = match std::fs::read_to_string(&extra_path) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("reading subscriptions file {}", extra_path.display())
                    });
                }
            };
            let extra: ExtraSubscriptionsFile = toml::from_str(&raw).with_context(|| {
                format!("invalid subscriptions file at {}", extra_path.display())
            })?;
            for (k, v) in extra.subscriptions {
                cfg.subscriptions.entry(k).or_insert(v);
            }
        }
        cfg.validate()
            .with_context(|| format!("invalid config at {}", path.display()))?;
        Ok(cfg)
    }

    /// Reject values that would switch a spending check off (`nan` compares false to everything).
    fn validate(&self) -> Result<()> {
        if !(0.0..=MAX_DEPOSIT_USD).contains(&self.default_deposit_usd) {
            bail!("default_deposit_usd must be between 0 and {MAX_DEPOSIT_USD}");
        }
        if !(self.max_single_call_usd > 0.0 && self.max_single_call_usd <= MAX_DEPOSIT_USD) {
            bail!("max_single_call_usd must be above 0 and at most {MAX_DEPOSIT_USD}");
        }
        if !(1..=168).contains(&self.antigravity_window_hours) {
            bail!("antigravity_window_hours must be between 1 and 168");
        }
        if self.antigravity_estimated_cap == Some(0) {
            bail!("antigravity_estimated_cap must be at least 1");
        }
        if self.low_threshold_pct > 100 || self.api_warn_pct > 100 {
            bail!("low_threshold_pct and api_warn_pct must be at most 100");
        }
        self.cloud_credit.validate()?;
        for (key, c) in &self.credits {
            c.validate(key)?;
        }
        self.budget.validate()?;
        for (key, s) in &self.subscriptions {
            s.validate(key)?;
        }
        for key in &self.notify_exclude {
            if key != ANTIGRAVITY && !self.credits.contains_key(key) {
                let mut known = vec![ANTIGRAVITY.to_string()];
                known.extend(self.credits.keys().cloned());
                bail!(
                    "notify_exclude: no service \"{key}\" (known: {})",
                    known.join(", ")
                );
            }
        }
        Ok(())
    }

    /// Resolve the Antigravity 5-hour cap and where it came from.
    pub fn antigravity_cap(&self, learned: Option<u32>) -> (u32, CapSource) {
        if let Some(c) = self.antigravity_estimated_cap {
            (c, CapSource::Config)
        } else if let Some(l) = learned.filter(|n| *n > 0) {
            (l, CapSource::Learned)
        } else {
            (DEFAULT_ANTIGRAVITY_CAP, CapSource::Default)
        }
    }

    /// Whether the lamp watches this service (`antigravity` or a credit key).
    pub fn watches(&self, key: &str) -> bool {
        !self.notify_exclude.iter().any(|k| k == key)
    }
}

/// The key `notify_exclude` uses for the Antigravity 5h quota.
pub const ANTIGRAVITY: &str = "antigravity";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn missing_config_uses_defaults() {
        let dir = TempDir::new("cfg-missing");
        let cfg = Config::load(&dir.path().join("config.toml")).unwrap();
        assert_eq!(cfg.antigravity_window_hours, 5);
        assert_eq!(cfg.antigravity_estimated_cap, None);
        assert_eq!(cfg.antigravity_cap(None), (107, CapSource::Default));
        assert_eq!(cfg.antigravity_cap(Some(408)), (408, CapSource::Learned));
        assert_eq!(cfg.default_model, "gemini-nano-banana-2.1");
        assert!((cfg.default_deposit_usd - 100.0).abs() < 1e-9);
        assert_eq!(cfg.bar.namespace, "waybar");
        assert!(!cfg.cloud_credit.enabled());
    }

    #[test]
    fn partial_toml_keeps_defaults() {
        let dir = TempDir::new("cfg-partial");
        let tmp = dir.path().join("config.toml");
        std::fs::write(&tmp, "antigravity_estimated_cap = 120\napi_warn_pct = 90\n").unwrap();
        let cfg = Config::load(&tmp).unwrap();
        assert_eq!(cfg.antigravity_estimated_cap, Some(120));
        assert_eq!(cfg.antigravity_cap(Some(408)), (120, CapSource::Config));
        assert_eq!(cfg.api_warn_pct, 90);
        assert_eq!(cfg.default_model, "gemini-nano-banana-2.1");
        assert_eq!(cfg.bar.namespace, "waybar");
    }

    #[test]
    fn values_that_would_disable_a_cap_are_rejected() {
        let dir = TempDir::new("cfg-bad");
        let p = dir.path().join("config.toml");
        for bad in [
            "default_deposit_usd = nan",
            "default_deposit_usd = -1.0",
            "default_deposit_usd = inf",
            "max_single_call_usd = nan",
            "max_single_call_usd = 0.0",
            "antigravity_window_hours = 0",
            "antigravity_estimated_cap = 0",
            "api_warn_pct = 250",
            "not toml at all",
            "[cloud_credit]\nmonthly_usd = 100.0",
            "[cloud_credit]\nmonthly_usd = -5.0\nreset_day = 20",
            "[cloud_credit]\nmonthly_usd = nan\nreset_day = 20",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 0",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 32",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 20\nreset_time = \"25:00\"",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 20\nreset_tz = \"mars\"",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 20\nvalid_months = 121",
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = 20\nunknown_field = true",
            "[credits.meshy]\nreset_day = 0",
            "[credits.meshy]\nreset_day = 32",
            "[credits.meshy]\nreset_time = \"25:00\"",
            "[credits.meshy]\nreset_tz = \"mars\"",
            "[credits.meshy]\nreader = \"guess\"",
            "[credits.meshy]\nreset_dya = 12",
            "[credits.meshy]\nalert_on = \"never\"",
            "notify_mode = \"loud\"",
            "notify_exclude = [\"meshy\"]",
            "[credits.Meshy]\nreset_day = 12",
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(Config::load(&p).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn cloud_credit_reads_from_toml() {
        let dir = TempDir::new("cfg-cloud");
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[cloud_credit]\nmonthly_usd = 100.0\nreset_day = 20\nreset_time = \"09:30\"\nreset_tz = \"utc\"\nvalid_months = 12\nsince = \"2026-12-20\"\n",
        )
        .unwrap();
        let cfg = Config::load(&p).unwrap();
        let cc = &cfg.cloud_credit;
        assert!(cc.enabled());
        assert!((cc.monthly_usd - 100.0).abs() < 1e-9);
        assert_eq!(cc.reset_day, Some(20));
        assert_eq!(cc.reset_hm(), (9, 30));
        assert!(cc.is_utc());
        assert_eq!(cc.valid_months, 12);
        assert_eq!(cc.since, chrono::NaiveDate::from_ymd_opt(2026, 12, 20));
    }

    #[test]
    fn notify_mode_and_exclusions_read_from_toml() {
        let dir = TempDir::new("cfg-notify");
        let tmp = dir.path().join("config.toml");
        std::fs::write(
            &tmp,
            "notify_mode = \"full\"\nnotify_exclude = [\"antigravity\", \"suno\"]\n\n[credits.suno]\n",
        )
        .unwrap();
        let cfg = Config::load(&tmp).unwrap();
        assert_eq!(cfg.notify_mode, NotifyMode::Full);
        assert!(!cfg.watches("antigravity"));
        assert!(!cfg.watches("suno"));
        assert!(cfg.watches("meshy"));
    }

    #[test]
    fn the_retired_theme_keys_still_load() {
        let dir = TempDir::new("cfg-theme");
        let tmp = dir.path().join("config.toml");
        std::fs::write(
            &tmp,
            "[theme_sync]\nfrom = \"waybar\"\naccent = \"#88c0d0\"\nfont = \"Iosevka\"\n",
        )
        .unwrap();
        let cfg = Config::load(&tmp).unwrap();
        assert_eq!(cfg.theme_sync.font.as_deref(), Some("Iosevka"));
    }

    #[test]
    fn credit_services_read_from_toml() {
        let dir = TempDir::new("cfg-credits");
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[credits.meshy]\nallowance = 3000\nreset_day = 12\n\n[credits.elevenlabs]\nreset_day = 28\nreset_time = \"00:49\"\nreset_tz = \"utc\"\ncosts = [{ label = \"one-shot\", credits = 11 }]\n\n[credits.suno]\ndownloads = 60\nalert_on = \"downloads\"\n",
        )
        .unwrap();
        let cfg = Config::load(&p).unwrap();
        let m = &cfg.credits["meshy"];
        assert_eq!(m.reset_day, Some(12));
        assert_eq!(m.reset_hm(), (0, 0));
        assert_eq!(m.reader("meshy"), "meshy");
        assert_eq!(m.group("meshy"), "3d");
        let e = &cfg.credits["elevenlabs"];
        assert!(e.is_utc());
        assert_eq!(e.reset_hm(), (0, 49));
        assert_eq!(e.costs[0].credits, 11);
        assert_eq!(cfg.credits["suno"].reader("suno"), "suno");
        assert_eq!(cfg.credits["suno"].alert_on, AlertOn::Downloads);
        assert_eq!(e.alert_on, AlertOn::Both);
        assert_eq!(cfg.notify_mode, NotifyMode::Empty);
        assert!(cfg.watches("antigravity"));
        assert_eq!(cfg.credits["suno"].name("suno"), "Suno");
    }

    #[test]
    fn budget_subscriptions_and_extra_files_merge_and_validate() {
        let dir = TempDir::new("cfg-spend");
        let extra = dir.path().join("private.toml");
        std::fs::write(
            &extra,
            "[subscriptions.proton]\namount_usd = 120.0\ncadence = \"annual\"\ncategory = \"security\"\nrenew_date = \"2027-06-15\"\n[subscriptions.cloudflare]\namount_usd = 99.0\n",
        )
        .unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            format!(
                "subscriptions_files = [\"{}\", \"missing-file.toml\"]\n\n[budget]\nmonthly_cap_usd = 250.0\nspike_pct = 140\nrenewal_warn_days = 30\nrenewal_urgent_days = 7\n\n[subscriptions.cloudflare]\namount_usd = 5.0\ncadence = \"monthly\"\ncategory = \"cloud\"\npoller = \"cloudflare\"\n",
                extra.display()
            ),
        )
        .unwrap();
        let cfg = Config::load(&p).unwrap();
        assert!((cfg.budget.monthly_cap_usd - 250.0).abs() < 1e-9);
        assert_eq!(cfg.budget.spike_pct, 140);
        // Explicit config.toml entry wins over subscriptions_files.
        assert!((cfg.subscriptions["cloudflare"].amount_usd - 5.0).abs() < 1e-9);
        assert_eq!(cfg.subscriptions["cloudflare"].poller(), "cloudflare");
        assert_eq!(cfg.subscriptions["proton"].name("proton"), "Proton");
        assert_eq!(cfg.subscriptions["proton"].cadence, Cadence::Annual);

        std::fs::write(
            &p,
            "[subscriptions.github]\nmonthly_cap_usd = 0.0\nalert_on_usage = true\norgs = [\"TwinSpear-Games\", \"Lamproom\"]\npoller = \"github\"\n",
        )
        .unwrap();
        let gh_cfg = Config::load(&p).unwrap();
        assert_eq!(gh_cfg.subscriptions["github"].monthly_cap_usd, Some(0.0));
        assert!(gh_cfg.subscriptions["github"].alert_on_usage);
        assert_eq!(
            gh_cfg.subscriptions["github"].orgs,
            vec!["TwinSpear-Games", "Lamproom"]
        );

        for bad in [
            "[budget]\nmonthly_cap_usd = -1.0",
            "[budget]\nspike_pct = 50",
            "[budget]\nrenewal_warn_days = 10\nrenewal_urgent_days = 15",
            "[subscriptions.Bad]\namount_usd = 5.0",
            "[subscriptions.x]\namount_usd = nan",
            "[subscriptions.x]\npoller = \"magic\"",
            "[subscriptions.x]\nrenew_day = 0",
            "[subscriptions.x]\nmonthly_cap_usd = -1.0",
            "[subscriptions.x]\norgs = [\"bad/org\"]",
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(Config::load(&p).is_err(), "accepted: {bad}");
        }
    }
}
