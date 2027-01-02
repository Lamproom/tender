//! Tier 5 desktop window: Tender Spend & Renewal Ledger.
//! Expands Tender's Ledger into recurring subscriptions, annual renewals, metered cloud burn,
//! category/forecast charts, and full API/credit history without crowding the 388px bar drawer.

use crate::charts;
use crate::credits_ui;
use async_channel::Sender;
use bar_anchor::control::{self, Claim};
use bar_anchor::keys::{self, Nav, NavKeys, Press};
use bar_anchor::kit::{self, Emphasis};
use bar_anchor::look;
use bar_anchor::widgets::{self, Header, Notice, Status, Tabs, Tone, label, wrapped};
use bar_anchor::{WindowTarget, boot};
use chrono::{Datelike, Local, NaiveDate, Utc};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender as StdSender};
use std::time::Duration;
use tender_core::antigravity::AntigravityStatus;
use tender_core::config::{Cadence, Config, CreditConfig, SubscriptionConfig};
use tender_core::credits::{CreditsState, Reading, Source, views as credit_views};
use tender_core::lamp::SPARK;
use tender_core::ledger::{Activity, LedgerEntry, State, summarize_wallet};
use tender_core::models::resolve_model;
use tender_core::paths::Paths;
use tender_core::snapshot::{Snapshot, SnapshotCache};
use tender_core::spend::{
    AlertSeverity, RenewalUrgency, SpendItem, SpendSource, SpendState, summarize as summarize_spend,
};

const APP_CSS: &str = include_str!("style.css");
pub const APP_ID: &str = "io.github.nathanielinman.Tender";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WinTab {
    Overview,
    Subscriptions,
    Renewals,
    Ledger,
}

impl WinTab {
    const ALL: [(WinTab, &'static str); 4] = [
        (WinTab::Overview, "Overview"),
        (WinTab::Subscriptions, "Subscriptions"),
        (WinTab::Renewals, "Renewals"),
        (WinTab::Ledger, "API & Credits"),
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "overview" => Some(Self::Overview),
            "subscriptions" | "subs" => Some(Self::Subscriptions),
            "renewals" | "renew" => Some(Self::Renewals),
            "ledger" | "api" | "credits" => Some(Self::Ledger),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct WindowControl {
    cmd: String,
    #[serde(default)]
    tab: Option<String>,
}

pub enum WinMsg {
    Loaded(
        Box<Result<(Config, Snapshot), String>>,
        chrono::DateTime<Utc>,
    ),
    Refresh,
    Restyle,
    Notice(String, bool),
    Present(Option<WinTab>),
}

pub struct WindowOpts {
    pub demo: bool,
    pub tab: WinTab,
    pub shot_out: Option<String>,
    pub size: (i32, i32),
}

struct SpendWindow {
    window: gtk::ApplicationWindow,
    paths: Paths,
    tx: Sender<WinMsg>,
    load_tx: StdSender<()>,
    demo: bool,
    tab: Cell<WinTab>,
    tabs: Tabs<WinTab>,
    category_filter: RefCell<Option<String>>,
    search_entry: gtk::SearchEntry,
    search_bar: gtk::Box,
    header: Header,
    notice: Notice,
    content: gtk::Box,
    lock_btn: gtk::Button,
    last: RefCell<Option<(Config, Snapshot, chrono::DateTime<Utc>)>>,
    chart_areas: RefCell<Vec<gtk::DrawingArea>>,
}

fn tender_exe() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tender")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("tender"))
}

fn run_bg(tx: Sender<WinMsg>, args: Vec<String>, ok_note: Option<String>) {
    std::thread::spawn(move || {
        let res = std::process::Command::new(tender_exe())
            .args(&args)
            .stdin(std::process::Stdio::null())
            .output();
        match res {
            Ok(out) if out.status.success() => {
                let _ = tx.send_blocking(WinMsg::Refresh);
                if let Some(n) = ok_note {
                    let _ = tx.send_blocking(WinMsg::Notice(n, false));
                }
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let msg = err
                    .lines()
                    .last()
                    .unwrap_or("command failed")
                    .trim()
                    .to_string();
                let _ = tx.send_blocking(WinMsg::Notice(msg, true));
            }
            Err(e) => {
                let _ =
                    tx.send_blocking(WinMsg::Notice(format!("failed running tender: {e}"), true));
            }
        }
    });
}

fn open_url_bg(url: String) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    std::thread::spawn(move || {
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn cadence_label(c: Cadence) -> &'static str {
    match c {
        Cadence::Monthly => "MONTHLY",
        Cadence::Quarterly => "QUARTERLY",
        Cadence::Annual => "ANNUAL",
        Cadence::Metered => "METERED",
    }
}

fn days_badge(item: &SpendItem) -> Option<(String, Option<Status>)> {
    let days = item.days_until_renewal?;
    let (txt, tone) = if days < 0 {
        (format!("OVERDUE {}d", -days), Some(Status::Stop))
    } else if days == 0 {
        ("TODAY".into(), Some(Status::Stop))
    } else if item.renewal_urgency == Some(RenewalUrgency::Urgent) {
        (format!("IN {days}d"), Some(Status::Stop))
    } else if item.renewal_urgency == Some(RenewalUrgency::Soon) {
        (format!("IN {days}d"), Some(Status::Caution))
    } else {
        (format!("IN {days}d"), None)
    };
    Some((txt, tone))
}

fn kpi_card(kicker: &str, value: &str, sub: &str, tone: Option<Status>) -> gtk::Box {
    let card = kit::card(tone, Emphasis::Quiet);
    card.add_css_class("tw-kpi");
    card.set_hexpand(true);
    card.append(&label(kicker, &["k-micro", "dim"]));
    let val_cls = match tone {
        Some(Status::Stop) => "stop",
        Some(Status::Caution) => "caution",
        Some(Status::Burn) => "burn",
        Some(Status::Go) => "go",
        Some(Status::Violet) => "violet",
        Some(Status::Frost) => "frost",
        _ => "bright",
    };
    let v = label(value, &["k-hero", "num", val_cls]);
    v.set_xalign(0.0);
    card.append(&v);
    let s = kit::ellipsized(sub, &["k-meta"], gtk::pango::EllipsizeMode::End);
    s.set_xalign(0.0);
    card.append(&s);
    card
}

/// Deterministic synthetic world for `--demo` screenshots and visual checks across themes.
fn demo_data() -> (Config, Snapshot, chrono::DateTime<Utc>) {
    let now = Utc::now();
    let today = now.with_timezone(&Local).date_naive();
    let mut cfg = Config::default();
    cfg.budget.monthly_cap_usd = 120.0;
    cfg.budget.spike_pct = 135;
    cfg.budget.renewal_warn_days = 30;
    cfg.budget.renewal_urgent_days = 7;

    let add = |cfg: &mut Config,
               k: &str,
               name: &str,
               cat: &str,
               amt: f64,
               cad: Cadence,
               renew: Option<NaiveDate>,
               poller: &str,
               cap: Option<f64>| {
        cfg.subscriptions.insert(
            k.into(),
            SubscriptionConfig {
                name: Some(name.into()),
                category: Some(cat.into()),
                amount_usd: amt,
                cadence: cad,
                renew_date: renew,
                renew_day: None,
                auto_renew: true,
                monthly_cap_usd: cap,
                orgs: Vec::new(),
                alert_on_usage: false,
                poller: Some(poller.into()),
                url: Some("https://example.com/billing".into()),
                note: None,
            },
        );
    };
    add(
        &mut cfg,
        "suno",
        "Suno Premier",
        "ai",
        288.0,
        Cadence::Annual,
        Some(today + chrono::Duration::days(6)),
        "manual",
        None,
    );
    add(
        &mut cfg,
        "elevenlabs",
        "ElevenLabs Creator",
        "ai",
        22.0,
        Cadence::Monthly,
        None,
        "manual",
        None,
    );
    add(
        &mut cfg,
        "cloudflare",
        "Cloudflare Workers",
        "cloud",
        5.0,
        Cadence::Monthly,
        None,
        "cloudflare",
        Some(20.0),
    );
    add(
        &mut cfg,
        "linode",
        "Linode Compute",
        "cloud",
        18.0,
        Cadence::Metered,
        None,
        "linode",
        Some(30.0),
    );
    add(
        &mut cfg,
        "b2",
        "Backblaze B2",
        "cloud",
        6.0,
        Cadence::Metered,
        None,
        "b2",
        None,
    );
    add(
        &mut cfg,
        "proton",
        "Proton Unlimited",
        "security",
        120.0,
        Cadence::Annual,
        Some(today + chrono::Duration::days(22)),
        "manual",
        None,
    );
    add(
        &mut cfg,
        "onepassword",
        "1Password",
        "security",
        36.0,
        Cadence::Annual,
        Some(today + chrono::Duration::days(145)),
        "manual",
        None,
    );
    add(
        &mut cfg,
        "github",
        "GitHub Team",
        "infra",
        12.0,
        Cadence::Metered,
        None,
        "github",
        None,
    );
    add(
        &mut cfg,
        "gemini-prepay",
        "Gemini API Prepay",
        "ai",
        10.0,
        Cadence::Metered,
        None,
        "gemini-prepay",
        Some(50.0),
    );
    cfg.credits.insert(
        "elevenlabs".into(),
        CreditConfig {
            name: Some("ElevenLabs".into()),
            allowance: Some(122_600),
            reset_day: Some(28),
            ..Default::default()
        },
    );

    let month = format!("{:04}-{:02}", today.year(), today.month());
    let mut spend_state = SpendState::default();
    spend_state.record_metered(
        "linode",
        &month,
        27.50,
        SpendSource::Live,
        Some("balance $0.00".into()),
        now,
    );
    spend_state
        .metered
        .get_mut("linode")
        .unwrap()
        .previous_month_usd = Some(18.0);
    spend_state.record_metered(
        "cloudflare",
        &month,
        5.0,
        SpendSource::Live,
        Some("1 active subscription".into()),
        now,
    );
    spend_state.record_metered(
        "b2",
        &month,
        4.20,
        SpendSource::Live,
        Some("3 buckets active".into()),
        now,
    );
    spend_state.record_metered(
        "github",
        &month,
        11.40,
        SpendSource::Live,
        Some("account demo".into()),
        now,
    );

    let state = State::default();
    let entries = vec![LedgerEntry {
        ts: now - chrono::Duration::hours(2),
        model: "gemini-nano-banana-2.1".into(),
        service_tier: "batch".into(),
        aspect_ratio: "1:1".into(),
        image_size: "1K".into(),
        input_tokens: 420,
        image_output_tokens: 1290,
        text_thought_tokens: 0,
        cost_usd: 14.32,
        estimated: false,
        tag: Some("sprites-demo".into()),
        out_path: None,
        batch: None,
        item: None,
        http_status: 200,
        error: None,
    }];
    let wallet = summarize_wallet(&state, &entries, &cfg, now, Activity::default());
    let spend = summarize_spend(&cfg, &spend_state, &wallet, now);

    let mut cstate = CreditsState::default();
    cstate.record(
        "elevenlabs",
        Reading {
            at: now - chrono::Duration::minutes(12),
            source: Source::Live,
            left: 87_690,
            limit: Some(122_600),
            dl_left: None,
            dl_limit: None,
            next_reset: Some(now + chrono::Duration::days(12)),
            plan: Some("Creator".into()),
        },
        Some(122_600),
    );
    let credits = credit_views(&cfg, &cstate, &[], now);
    let snap = Snapshot {
        agy: AntigravityStatus {
            used: 42,
            estimated_cap: 107,
            cap_source: tender_core::config::CapSource::Learned,
            cap_confirmed: true,
            exceeded_estimate: false,
            remaining: 65,
            window_start: Some(now - chrono::Duration::hours(1)),
            reset_at: Some(now + chrono::Duration::hours(4)),
            on_cooldown: false,
            cooldown_model: None,
            last_429_at: None,
            scanned_files: 6,
        },
        state,
        wallet,
        problems: Vec::new(),
        credits,
        spends: Vec::new(),
        credit_problems: Vec::new(),
        spend,
        spend_problems: Vec::new(),
    };
    (cfg, snap, now)
}

impl SpendWindow {
    fn new(app: &gtk::Application, opts: &WindowOpts, tx: Sender<WinMsg>) -> Rc<Self> {
        let paths = Paths::from_env();
        let initial_cfg = if opts.demo {
            demo_data().0
        } else {
            Config::load(&paths.config_file()).unwrap_or_default()
        };

        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Tender - Spend & Renewal Ledger")
            .default_width(opts.size.0)
            .default_height(opts.size.1)
            .build();
        window.add_css_class("tender-window");
        look::install(&window, "tender", APP_CSS, Some(paths.style_file()));
        look::set_font(initial_cfg.theme_sync.font.as_deref());

        let root = vbox(0);
        root.add_css_class("tw-root");

        // Top rail (Tier 5 chrome in @ba_rail).
        let topbar = vbox(8);
        topbar.add_css_class("k-rail");
        topbar.add_css_class("tw-topbar");

        let header = Header::new("TENDER");
        header.lamp.set_text(SPARK);
        header.set_sub("Spend & Renewal Ledger");
        header.set_tone(Status::Idle, "READY");

        let top_btns = hbox(6);
        top_btns.set_valign(gtk::Align::Center);
        let refresh_btn = gtk::Button::with_label("Poll APIs");
        refresh_btn.set_focus_on_click(false);
        refresh_btn.add_css_class("flat-chip");
        let lock_btn = gtk::Button::with_label("Lock API");
        lock_btn.set_focus_on_click(false);
        lock_btn.add_css_class("flat-chip");
        let billing_btn = gtk::Button::with_label("AI Studio");
        billing_btn.set_focus_on_click(false);
        billing_btn.add_css_class("flat-chip");
        top_btns.append(&refresh_btn);
        top_btns.append(&lock_btn);
        top_btns.append(&billing_btn);
        header.root.append(&top_btns);
        topbar.append(&header.root);

        let tabs = Tabs::new(&WinTab::ALL, true);
        tabs.set_compact(true);
        tabs.select(opts.tab);
        topbar.append(tabs.widget());
        root.append(&topbar);

        let notice = Notice::new();
        let notice_wrap = vbox(0);
        notice_wrap.add_css_class("tw-notice");
        notice_wrap.append(notice.widget());
        root.append(&notice_wrap);

        // Optional filter bar shown on Subscriptions tab.
        let search_bar = hbox(8);
        search_bar.add_css_class("tw-filterbar");
        let search_entry = gtk::SearchEntry::new();
        search_entry.set_placeholder_text(Some("Filter subscriptions (/ to focus)..."));
        search_entry.set_hexpand(true);
        search_entry.add_css_class("search");
        search_bar.append(&search_entry);
        search_bar.set_visible(false);
        root.append(&search_bar);

        let content = vbox(12);
        content.add_css_class("tw-content");
        let (scroll_overlay, scroll) = kit::scroll_body(&content);
        scroll.set_vexpand(true);
        scroll_overlay.set_vexpand(true);
        root.append(&scroll_overlay);

        // Bottom footer rail in @ba_rail.
        let footer = hbox(8);
        footer.add_css_class("k-rail");
        footer.add_css_class("tw-footer");
        footer.append(&kit::footer_hints(&[
            ("1-4", "tabs"),
            ("Tab", "next view"),
            ("/", "filter"),
            ("r", "poll"),
            ("l", "lock API"),
            ("Esc", "close"),
        ]));
        root.append(&footer);

        window.set_child(Some(&root));

        let (load_tx, load_rx) = mpsc::channel::<()>();
        let worker_tx = tx.clone();
        let worker_paths = paths.clone();
        let demo = opts.demo;
        std::thread::Builder::new()
            .name("tender-window-snap".into())
            .spawn(move || {
                let mut cache = SnapshotCache::new();
                while load_rx.recv().is_ok() {
                    while load_rx.try_recv().is_ok() {}
                    if demo {
                        let (cfg, snap, now) = demo_data();
                        if worker_tx
                            .send_blocking(WinMsg::Loaded(Box::new(Ok((cfg, snap))), now))
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        let now = Utc::now();
                        let res = cache.load(&worker_paths, now).map_err(|e| format!("{e:#}"));
                        if worker_tx
                            .send_blocking(WinMsg::Loaded(Box::new(res), now))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            })
            .expect("spawning window loader");

        let sw = Rc::new(Self {
            window,
            paths,
            tx,
            load_tx,
            demo: opts.demo,
            tab: Cell::new(opts.tab),
            tabs,
            category_filter: RefCell::new(None),
            search_entry,
            search_bar,
            header,
            notice,
            content,
            lock_btn,
            last: RefCell::new(None),
            chart_areas: RefCell::new(Vec::new()),
        });

        // Wire controls.
        let w = Rc::downgrade(&sw);
        sw.tabs.connect_selected(move |t| {
            if let Some(s) = w.upgrade() {
                s.set_tab(t);
            }
        });
        let w = Rc::downgrade(&sw);
        refresh_btn.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.poll_all();
            }
        });
        let w = Rc::downgrade(&sw);
        sw.lock_btn.connect_clicked(move |_| {
            if let Some(s) = w.upgrade()
                && !s.demo
            {
                run_bg(s.tx.clone(), vec!["lock-toggle".into()], None);
            }
        });
        let w = Rc::downgrade(&sw);
        billing_btn.connect_clicked(move |_| {
            if let Some(s) = w.upgrade()
                && !s.demo
            {
                run_bg(s.tx.clone(), vec!["open-billing".into()], None);
            }
        });
        let w = Rc::downgrade(&sw);
        sw.search_entry.connect_search_changed(move |_| {
            if let Some(s) = w.upgrade() {
                s.render();
            }
        });

        let w = Rc::downgrade(&sw);
        keys::attach(&sw.window, move |press| match w.upgrade() {
            Some(s) => s.on_key(press),
            None => glib::Propagation::Proceed,
        });

        let _ = sw.load_tx.send(());
        sw
    }

    fn on_key(self: &Rc<Self>, press: Press) -> glib::Propagation {
        let typing = press.in_entry;
        let nav = press.nav(NavKeys {
            tabs: self.tabs.count(),
            filter: self.tab.get() == WinTab::Subscriptions,
            nested: typing && !self.search_entry.text().is_empty(),
            typing,
        });
        if let Some(nav) = nav {
            match nav {
                Nav::Back if typing => {
                    self.search_entry.set_text("");
                    gtk::prelude::RootExt::set_focus(&self.window, gtk::Widget::NONE);
                }
                Nav::Back => {}
                Nav::Close => self.window.close(),
                Nav::Tab(i) => {
                    if let Some(t) = self.tabs.nth(i) {
                        self.set_tab(t);
                    }
                }
                Nav::NextTab => {
                    if let Some(t) = self.tabs.step(1) {
                        self.set_tab(t);
                    }
                }
                Nav::PrevTab => {
                    if let Some(t) = self.tabs.step(-1) {
                        self.set_tab(t);
                    }
                }
                Nav::Filter => {
                    self.search_entry.grab_focus();
                }
            }
            return glib::Propagation::Stop;
        }
        if typing {
            return glib::Propagation::Proceed;
        }
        match press.key {
            gdk::Key::r => self.poll_all(),
            gdk::Key::l if !self.demo => run_bg(self.tx.clone(), vec!["lock-toggle".into()], None),
            gdk::Key::b if !self.demo => run_bg(self.tx.clone(), vec!["open-billing".into()], None),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn poll_all(&self) {
        if self.demo {
            self.notice.flash(
                "Demo mode: live polling skipped",
                Tone::Info,
                Tone::Info.lasts(),
            );
            return;
        }
        self.notice.flash(
            "Polling metered services & credits...",
            Tone::Info,
            Tone::Info.lasts(),
        );
        run_bg(self.tx.clone(), vec!["spend".into(), "read".into()], None);
        run_bg(self.tx.clone(), vec!["credits".into(), "read".into()], None);
    }

    fn set_tab(self: &Rc<Self>, tab: WinTab) {
        if self.tab.replace(tab) != tab {
            self.tabs.select(tab);
            self.search_bar.set_visible(tab == WinTab::Subscriptions);
            self.render();
        } else {
            self.search_bar.set_visible(tab == WinTab::Subscriptions);
        }
    }

    fn handle(self: &Rc<Self>, msg: WinMsg) {
        match msg {
            WinMsg::Refresh => {
                let _ = self.load_tx.send(());
            }
            WinMsg::Restyle => {
                for area in self.chart_areas.borrow().iter() {
                    area.queue_draw();
                }
                if let Ok(cfg) = Config::load(&self.paths.config_file())
                    && !self.demo
                {
                    look::set_font(cfg.theme_sync.font.as_deref());
                }
                let _ = self.load_tx.send(());
            }
            WinMsg::Loaded(res, now) => match *res {
                Ok((cfg, snap)) => {
                    self.last.replace(Some((cfg, snap, now)));
                    self.render();
                }
                Err(e) => {
                    self.header.set_tone(Status::Stop, "ERROR");
                    widgets::clear(&self.content);
                    self.chart_areas.borrow_mut().clear();
                    self.content.append(&wrapped(&e, &["banner", "stop"], None));
                }
            },
            WinMsg::Notice(text, is_bad) => {
                let tone = if is_bad { Tone::Error } else { Tone::Info };
                self.notice.flash(&text, tone, tone.lasts());
            }
            WinMsg::Present(tab) => {
                if let Some(t) = tab {
                    self.set_tab(t);
                }
                self.window.present();
                let _ = bar_anchor::focus(&WindowTarget::AppId(APP_ID.into()));
            }
        }
    }

    fn render(self: &Rc<Self>) {
        let Some((cfg, snap, now)) = self.last.borrow().clone() else {
            return;
        };
        let wallet = &snap.wallet;
        let spend = &snap.spend;
        let (status, chip) = if !snap.problems.is_empty() {
            (Status::Stop, "NEEDS FIXING")
        } else if spend
            .alerts
            .iter()
            .any(|a| a.severity == AlertSeverity::Critical)
        {
            (Status::Stop, "ATTENTION")
        } else if spend.alerts.iter().any(|a| a.surfaces_on_lamp) {
            (Status::Caution, "SPIKE")
        } else if wallet.api_locked {
            (Status::Violet, "API LOCKED")
        } else {
            (Status::Go, "ON BUDGET")
        };
        self.header.set_tone(status, chip);
        self.header.set_sub(&format!(
            "Spend & Renewal Ledger · {} subscriptions · ${:.0}/mo",
            spend.items.len(),
            spend.monthly_total_usd
        ));
        self.lock_btn.set_label(if wallet.api_locked {
            "Unlock API"
        } else {
            "Lock API"
        });
        self.tabs.select(self.tab.get());
        self.search_bar
            .set_visible(self.tab.get() == WinTab::Subscriptions);

        widgets::clear(&self.content);
        self.chart_areas.borrow_mut().clear();

        match self.tab.get() {
            WinTab::Overview => self.render_overview(&cfg, &snap, now),
            WinTab::Subscriptions => self.render_subscriptions(&snap),
            WinTab::Renewals => self.render_renewals(&snap),
            WinTab::Ledger => self.render_ledger(&snap, now),
        }
    }

    fn render_overview(self: &Rc<Self>, cfg: &Config, snap: &Snapshot, now: chrono::DateTime<Utc>) {
        let spend = &snap.spend;
        let wallet = &snap.wallet;

        // Active alerts strip (cap breaches, spikes, <=30d renewals).
        for al in spend.alerts.iter().take(4) {
            let tone = match al.severity {
                AlertSeverity::Critical => Status::Stop,
                AlertSeverity::Warn => Status::Caution,
            };
            let card = kit::card(Some(tone), Emphasis::Tint);
            let row = hbox(10);
            let tag = if al.surfaces_on_lamp {
                "LAMP + TELEGRAPH"
            } else {
                "TELEGRAPH"
            };
            row.append(&kit::badge(tag, Some(tone)));
            let txt = vbox(2);
            txt.set_hexpand(true);
            let title = label(&al.title, &["k-body", "bright"]);
            title.set_xalign(0.0);
            let body = wrapped(&al.body, &["k-meta"], None);
            txt.append(&title);
            txt.append(&body);
            row.append(&txt);
            card.append(&row);
            self.content.append(&card);
        }

        // KPI row.
        let kpis = hbox(10);
        kpis.set_homogeneous(true);
        let cap_tone = spend.cap_utilization_pct.map(|pct| {
            if pct > 100.0 {
                Status::Stop
            } else if pct >= 85.0 {
                Status::Caution
            } else {
                Status::Frost
            }
        });
        kpis.append(&kpi_card(
            "MONTHLY BURN",
            &format!("${:.2}", spend.monthly_total_usd),
            &format!("{} active entries", spend.items.len()),
            cap_tone,
        ));
        kpis.append(&kpi_card(
            "ANNUALIZED",
            &format!("${:.0}", spend.annual_total_usd),
            &format!("month {}", spend.month),
            None,
        ));
        let (ren_val, ren_sub, ren_tone) = match spend.next_renewal() {
            Some(i) => (
                i.days_until_renewal
                    .map(|d| {
                        if d < 0 {
                            format!("{}d ago", -d)
                        } else {
                            format!("{d}d")
                        }
                    })
                    .unwrap_or_else(|| "?".into()),
                format!("{} · ${:.2}", i.name, i.base_amount_usd),
                match i.renewal_urgency {
                    Some(RenewalUrgency::Overdue | RenewalUrgency::Urgent) => Some(Status::Stop),
                    Some(RenewalUrgency::Soon) => Some(Status::Caution),
                    None => None,
                },
            ),
            None => ("None".into(), "No renewal dates set".into(), None),
        };
        kpis.append(&kpi_card("NEXT RENEWAL", &ren_val, &ren_sub, ren_tone));
        let w_tone = if wallet.api_locked {
            Some(Status::Violet)
        } else if wallet.is_critical(cfg) {
            Some(Status::Stop)
        } else if wallet.api_active {
            Some(Status::Burn)
        } else {
            Some(Status::Go)
        };
        kpis.append(&kpi_card(
            "GEMINI WALLET",
            &format!("${:.2}", wallet.remaining_usd),
            if wallet.api_locked {
                "API locked by tender"
            } else {
                "Cloud + Prepay left"
            },
            w_tone,
        ));
        self.content.append(&kpis);

        if let Some(cap) = spend.monthly_cap_usd {
            let cap_card = kit::card(cap_tone, Emphasis::Quiet);
            cap_card.append(&charts::cap_meter(spend.monthly_total_usd, cap));
            self.content.append(&cap_card);
        }

        // Charts row: Category breakdown + 12-month burn & renewal spike forecast.
        let charts_row = hbox(10);
        charts_row.set_homogeneous(true);

        let cat_card = kit::card(None, Emphasis::Quiet);
        cat_card.append(&kit::section_kicker("CATEGORY BURN BREAKDOWN"));
        let cat_well = vbox(0);
        cat_well.add_css_class("well");
        let cat_area = charts::category_bars(spend.by_category.clone());
        cat_well.append(&cat_area);
        cat_card.append(&cat_well);
        charts_row.append(&cat_card);

        let fc_card = kit::card(None, Emphasis::Quiet);
        let fc_head = hbox(8);
        let fc_title = kit::section_kicker("12-MONTH BURN & RENEWAL FORECAST");
        fc_title.set_hexpand(true);
        fc_head.append(&fc_title);
        fc_head.append(&label("base", &["k-micro", "frost"]));
        fc_head.append(&label("renewal", &["k-micro", "burn"]));
        fc_card.append(&fc_head);
        let fc_well = vbox(0);
        fc_well.add_css_class("well");
        let fc_area = charts::forecast_bars(spend.forecast_12m.clone(), spend.monthly_cap_usd);
        fc_well.append(&fc_area);
        fc_card.append(&fc_well);
        charts_row.append(&fc_card);

        self.chart_areas.borrow_mut().push(cat_area);
        self.chart_areas.borrow_mut().push(fc_area);
        self.content.append(&charts_row);

        // Metered services snapshot.
        let metered: Vec<&SpendItem> = spend
            .items
            .iter()
            .filter(|i| i.poller != "manual")
            .collect();
        if !metered.is_empty() {
            let mcard = kit::card(None, Emphasis::Quiet);
            mcard.append(&kit::section_kicker("METERED SERVICES & AI WALLET"));
            for item in metered {
                mcard.append(&self.subscription_row(item));
            }
            if !snap.credits.is_empty() {
                let cred_note = format!(
                    "{} monthly credit service(s) tracked (last updated {})",
                    snap.credits.len(),
                    now.with_timezone(&Local).format("%H:%M")
                );
                mcard.append(&label(&cred_note, &["k-meta"]));
            }
            self.content.append(&mcard);
        }
    }

    fn render_subscriptions(self: &Rc<Self>, snap: &Snapshot) {
        let spend = &snap.spend;
        let query = self.search_entry.text().to_ascii_lowercase();
        let active_cat = self.category_filter.borrow().clone();

        // Category filter chips.
        let mut cats: Vec<(usize, String, u32)> = Vec::new();
        for item in &spend.items {
            if let Some(slot) = cats.iter_mut().find(|(_, c, _)| c == &item.category) {
                slot.2 += 1;
            } else {
                let idx = cats.len() + 1;
                cats.push((idx, item.category.clone(), 1));
            }
        }
        let mut chip_items: Vec<(usize, String, Option<u32>)> =
            vec![(0, "All".into(), Some(spend.items.len() as u32))];
        chip_items.extend(cats.iter().map(|(i, c, n)| (*i, c.clone(), Some(*n))));
        let chip_refs: Vec<(usize, &str, Option<u32>)> = chip_items
            .iter()
            .map(|(i, c, n)| (*i, c.as_str(), *n))
            .collect();
        let active_id = active_cat
            .as_deref()
            .and_then(|c| {
                cats.iter()
                    .find(|(_, name, _)| name == c)
                    .map(|(i, _, _)| *i)
            })
            .unwrap_or(0);
        let w = Rc::downgrade(self);
        let cats_for_cb: Vec<(usize, String)> =
            cats.iter().map(|(i, c, _)| (*i, c.clone())).collect();
        let chips = kit::filter_chips(&chip_refs, active_id, move |picked| {
            if let Some(s) = w.upgrade() {
                let next = if picked == 0 {
                    None
                } else {
                    cats_for_cb
                        .iter()
                        .find(|(i, _)| *i == picked)
                        .map(|(_, c)| c.clone())
                };
                s.category_filter.replace(next);
                s.render();
            }
        });
        self.content.append(&chips);

        let filtered: Vec<&SpendItem> = spend
            .items
            .iter()
            .filter(|i| active_cat.as_deref().is_none_or(|c| i.category == c))
            .filter(|i| {
                query.is_empty()
                    || i.name.to_ascii_lowercase().contains(&query)
                    || i.category.to_ascii_lowercase().contains(&query)
                    || i.key.to_ascii_lowercase().contains(&query)
            })
            .collect();

        let card = kit::card(None, Emphasis::Quiet);
        card.append(&kit::section_kicker(&format!(
            "SUBSCRIPTIONS ({} SHOWN)",
            filtered.len()
        )));
        if filtered.is_empty() {
            card.append(&wrapped(
                "No subscriptions match this filter. Configure [subscriptions.<key>] or subscriptions_files in config.toml.",
                &["k-meta"],
                None,
            ));
        } else {
            for item in filtered {
                card.append(&self.subscription_row(item));
            }
        }
        self.content.append(&card);
    }

    fn subscription_row(&self, item: &SpendItem) -> gtk::Box {
        let row = hbox(10);
        row.add_css_class("k-row");
        if item.over_cap
            || matches!(
                item.renewal_urgency,
                Some(RenewalUrgency::Overdue | RenewalUrgency::Urgent)
            )
        {
            row.add_css_class("k-stop");
        } else if item.spike_pct.is_some() || item.renewal_urgency == Some(RenewalUrgency::Soon) {
            row.add_css_class("k-caution");
        }

        let left = vbox(2);
        left.set_hexpand(true);
        let title_line = hbox(6);
        let name = kit::ellipsized(
            &item.name,
            &["k-body", "bright"],
            gtk::pango::EllipsizeMode::End,
        );
        title_line.append(&name);
        title_line.append(&kit::badge(&item.category, None));
        title_line.append(&kit::badge(
            cadence_label(item.cadence),
            Some(Status::Frost),
        ));
        if item.over_cap {
            title_line.append(&kit::badge("OVER CAP", Some(Status::Stop)));
        }
        if let Some(pct) = item.spike_pct {
            title_line.append(&kit::badge(
                &format!("SPIKE {pct:.0}%"),
                Some(Status::Caution),
            ));
        }
        if item.stale {
            title_line.append(&kit::badge("STALE", Some(Status::Idle)));
        } else if item.poller != "manual" {
            title_line.append(&kit::badge(&item.poller, Some(Status::Go)));
        }
        left.append(&title_line);

        let mut meta_parts = Vec::new();
        if let Some(d) = item.next_renewal {
            meta_parts.push(format!("renews {d}"));
        }
        if let Some(det) = &item.detail {
            meta_parts.push(det.clone());
        }
        if let Some(err) = &item.last_error {
            meta_parts.push(format!("err: {err}"));
        }
        if let Some(note) = &item.note {
            meta_parts.push(note.clone());
        }
        if !meta_parts.is_empty() {
            let sub = kit::ellipsized(
                &meta_parts.join(" · "),
                &["k-meta"],
                gtk::pango::EllipsizeMode::End,
            );
            sub.set_xalign(0.0);
            left.append(&sub);
        }
        row.append(&left);

        if let Some((txt, tone)) = days_badge(item) {
            let b = kit::badge(&txt, tone);
            b.set_valign(gtk::Align::Center);
            row.append(&b);
        }

        let nums = vbox(1);
        nums.set_valign(gtk::Align::Center);
        let mo = label(
            &format!("${:.2}/mo", item.monthly_usd),
            &["k-body", "num", "bright"],
        );
        mo.set_xalign(1.0);
        let yr = label(
            &format!("${:.0}/yr", item.annual_usd),
            &["k-micro", "num", "dim"],
        );
        yr.set_xalign(1.0);
        nums.append(&mo);
        nums.append(&yr);
        row.append(&nums);

        if let Some(url) = item.url.clone() {
            let btn = gtk::Button::with_label("Billing");
            btn.add_css_class("flat-chip");
            btn.set_valign(gtk::Align::Center);
            btn.set_focus_on_click(false);
            btn.connect_clicked(move |_| open_url_bg(url.clone()));
            row.append(&btn);
        }

        row
    }

    fn render_renewals(&self, snap: &Snapshot) {
        let mut urgent = Vec::new();
        let mut soon = Vec::new();
        let mut later = Vec::new();
        for item in &snap.spend.items {
            if item.next_renewal.is_none() {
                continue;
            }
            match item.renewal_urgency {
                Some(RenewalUrgency::Overdue | RenewalUrgency::Urgent) => urgent.push(item),
                Some(RenewalUrgency::Soon) => soon.push(item),
                None => later.push(item),
            }
        }
        let sort_days = |v: &mut Vec<&SpendItem>| {
            v.sort_by_key(|i| i.days_until_renewal.unwrap_or(i64::MAX));
        };
        sort_days(&mut urgent);
        sort_days(&mut soon);
        sort_days(&mut later);

        let group =
            |title: &str, items: &[&SpendItem], tone: Option<Status>, emphasis: Emphasis| {
                let card = kit::card(tone, emphasis);
                card.append(&kit::section_kicker(&format!("{title} ({})", items.len())));
                if items.is_empty() {
                    card.append(&label("None in this window.", &["k-meta"]));
                } else {
                    for item in items {
                        card.append(&self.subscription_row(item));
                    }
                }
                card
            };

        self.content.append(&group(
            "URGENT & OVERDUE (<= 7d)",
            &urgent,
            Some(Status::Stop),
            Emphasis::Tint,
        ));
        self.content.append(&group(
            "COMING UP (8-30d)",
            &soon,
            Some(Status::Caution),
            Emphasis::Tint,
        ));
        self.content
            .append(&group("LATER (> 30d)", &later, None, Emphasis::Quiet));
    }

    fn render_ledger(&self, snap: &Snapshot, now: chrono::DateTime<Utc>) {
        let wallet = &snap.wallet;
        let summary = kit::card(None, Emphasis::Quiet);
        summary.append(&kit::section_kicker("GEMINI API & CLOUD CREDITS"));
        summary.append(&label(
            &format!(
                "Cycle spent: ${:.4} ({} calls) · Remaining: ${:.2} (${:.2} Cloud + ${:.2} Prepay)",
                wallet.spent_usd,
                wallet.calls_in_cycle,
                wallet.remaining_usd,
                wallet.cloud_credit_remaining_usd,
                wallet.prepay_remaining_usd
            ),
            &["k-body", "num"],
        ));
        self.content.append(&summary);

        let calls = kit::card(None, Emphasis::Quiet);
        calls.append(&kit::section_kicker(&format!(
            "RECENT API CALLS ({})",
            wallet.recent.len()
        )));
        if wallet.recent.is_empty() {
            calls.append(&label(
                "No Gemini API calls logged in this cycle.",
                &["k-meta"],
            ));
        } else {
            for e in &wallet.recent {
                calls.append(&api_row(e));
            }
        }
        self.content.append(&calls);

        if !snap.credits.is_empty() {
            let credits = kit::card(None, Emphasis::Quiet);
            credits.append(&kit::section_kicker("MONTHLY CREDIT SERVICES"));
            for v in &snap.credits {
                credits.append(&label(&v.summary(now), &["k-meta", "num"]));
            }
            if !snap.spends.is_empty() {
                for s in snap.spends.iter().rev().take(40) {
                    let abbr = snap
                        .credits
                        .iter()
                        .find(|v| v.key == s.service)
                        .map(|v| v.abbr())
                        .unwrap_or_else(|| {
                            s.service.chars().take(2).collect::<String>().to_uppercase()
                        });
                    credits.append(&credits_ui::spend_row(s, &abbr));
                }
            }
            self.content.append(&credits);
        }
    }

    fn shoot(self: &Rc<Self>, out: PathBuf, app: gtk::Application) {
        self.window.present();
        let w = Rc::downgrade(self);
        let tries = Rc::new(Cell::new(0u32));
        glib::timeout_add_local(Duration::from_millis(60), move || {
            let Some(sw) = w.upgrade() else {
                return glib::ControlFlow::Break;
            };
            tries.set(tries.get() + 1);
            if sw.last.borrow().is_none() && tries.get() < 40 {
                return glib::ControlFlow::Continue;
            }
            let paintable = gtk::WidgetPaintable::new(Some(&sw.window));
            let width = sw.window.width();
            let height = sw.window.height();
            if (width <= 0 || height <= 0) && tries.get() < 40 {
                return glib::ControlFlow::Continue;
            }
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(&snapshot, width as f64, height as f64);
            match (
                snapshot.to_node(),
                sw.window.native().and_then(|n| n.renderer()),
            ) {
                (Some(node), Some(renderer)) => {
                    let tex = renderer.render_texture(&node, None);
                    match tex.save_to_png(&out) {
                        Ok(()) => println!("{} {}x{}", out.display(), width, height),
                        Err(e) => eprintln!("tender-board: {e}"),
                    }
                }
                _ if tries.get() < 60 => return glib::ControlFlow::Continue,
                _ => eprintln!("tender-board: nothing to draw ({width}x{height})"),
            }
            sw.window.close();
            app.quit();
            glib::ControlFlow::Break
        });
    }
}

fn api_row(e: &LedgerEntry) -> gtk::Box {
    let row = hbox(8);
    row.add_css_class("k-row");
    row.append(&kit::badge("NB", Some(Status::Frost)));
    let model = resolve_model(&e.model)
        .map(|m| m.short_name)
        .unwrap_or(e.model.as_str());
    let when = e.ts.with_timezone(&Local).format("%b %-d %H:%M");
    let tag = e.tag.as_deref().unwrap_or(&e.image_size);
    let left = kit::ellipsized(
        &format!("{when} · {model} · {tag}"),
        &["k-meta"],
        gtk::pango::EllipsizeMode::End,
    );
    left.set_hexpand(true);
    row.append(&left);
    let about = if e.estimated { "~" } else { "" };
    let val = label(
        &format!("{about}${:.4}", e.cost_usd),
        &[
            "k-body",
            "num",
            if e.http_status == 200 && e.error.is_none() {
                "frost"
            } else {
                "stop"
            },
        ],
    );
    row.append(&val);
    row
}

fn watch_window(paths: &Paths, tx: &Sender<WinMsg>) -> Vec<gio::FileMonitor> {
    let send = |msg: fn() -> WinMsg| {
        let tx = tx.clone();
        move || {
            let _ = tx.try_send(msg());
        }
    };
    let mut files = vec![
        paths.state_file(),
        paths.ledger_file(),
        paths.credits_file(),
        paths.credits_ledger_file(),
        paths.spend_file(),
    ];
    let mut monitors = boot::watch_files(files.drain(..), send(|| WinMsg::Refresh));
    let mut style_files = vec![paths.config_file()];
    if let Some(p) = bar_anchor::palette::theme_css_path() {
        style_files.push(p);
    }
    if let Some(p) = bar_anchor::palette::theme_json_path() {
        style_files.push(p);
    }
    monitors.extend(boot::watch_files(style_files, send(|| WinMsg::Restyle)));
    monitors
}

pub fn run(opts: WindowOpts) -> i32 {
    let paths = Paths::from_env();
    let is_shot = opts.shot_out.is_some();
    let tab_name = match opts.tab {
        WinTab::Overview => "overview",
        WinTab::Subscriptions => "subscriptions",
        WinTab::Renewals => "renewals",
        WinTab::Ledger => "ledger",
    };
    let server = if opts.demo || is_shot {
        None
    } else {
        match control::claim(&paths.window_socket(), &paths.window_lock()) {
            Ok(Claim::Ours(srv)) => Some(srv),
            Ok(Claim::Taken) => {
                let msg = serde_json::json!({ "cmd": "present", "tab": tab_name });
                return control::hand_over(&paths.window_socket(), &msg);
            }
            Err(e) => {
                eprintln!("tender-board: {e}");
                return 1;
            }
        }
    };

    let app = boot::application(APP_ID);
    let (tx, rx) = async_channel::unbounded::<WinMsg>();
    let demo = opts.demo;
    let initial_tab = opts.tab;
    let shot_out = opts.shot_out;
    let size = opts.size;
    let server = Cell::new(server);
    let built = Cell::new(false);
    app.connect_activate(move |app| {
        if built.replace(true) {
            return;
        }
        let sw = SpendWindow::new(
            app,
            &WindowOpts {
                demo,
                tab: initial_tab,
                shot_out: shot_out.clone(),
                size,
            },
            tx.clone(),
        );
        if let Some(srv) = server.take() {
            let tx = tx.clone();
            srv.serve(move |c: WindowControl| {
                if c.cmd == "present" {
                    let tab = c.tab.as_deref().and_then(WinTab::parse);
                    let _ = tx.send_blocking(WinMsg::Present(tab));
                } else if c.cmd == "refresh" {
                    let _ = tx.send_blocking(WinMsg::Refresh);
                }
                true
            });
        }
        let monitors = if demo || shot_out.is_some() {
            Vec::new()
        } else {
            watch_window(&paths, &tx)
        };
        if let Some(out) = shot_out.clone() {
            let loop_sw = sw.clone();
            boot::run_loop(rx.clone(), monitors, move |msg| loop_sw.handle(msg));
            sw.shoot(PathBuf::from(out), app.clone());
            return;
        }
        sw.window.present();
        let loop_sw = sw.clone();
        boot::run_loop(rx.clone(), monitors, move |msg| loop_sw.handle(msg));
    });
    app.run_with_args::<&str>(&[]).into()
}
