//! Startup, the control socket that `tender toggle` and `tender show` talk to, and the watches
//! that refresh the drawer.

use crate::drawer::{Board, Msg, Tab};
use async_channel::Sender;
use bar_anchor::control::{self, Claim};
use bar_anchor::{Anchor, boot};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use serde::Deserialize;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use tender_core::paths::Paths;

/// One line on the control socket: `{"cmd":"toggle","anchor":...}`.
#[derive(Deserialize)]
struct ControlMsg {
    cmd: String,
    #[serde(default)]
    anchor: Option<Anchor>,
}

impl ControlMsg {
    fn into_msg(self) -> Msg {
        match self.cmd.as_str() {
            "refresh" => Msg::Refresh,
            _ => Msg::Control {
                cmd: self.cmd,
                anchor: self.anchor,
            },
        }
    }
}

struct CliOpts {
    anchor: Option<Anchor>,
    shot_out: Option<String>,
    shot_tab: Option<String>,
    window: bool,
    demo: bool,
    tab: Option<String>,
    size: (i32, i32),
}

fn parse_args() -> Result<CliOpts, i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = CliOpts {
        anchor: None,
        shot_out: None,
        shot_tab: None,
        window: false,
        demo: false,
        tab: None,
        size: (1160, 760),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "tender-board [--anchor <json>] [--window [--demo] [--tab <name>] [--size WxH]] [--shot <out.png> [overview|resets|ledger|subscriptions|renewals|<service>]]"
                );
                return Err(0);
            }
            "--window" => opts.window = true,
            "--demo" => opts.demo = true,
            "--tab" => {
                i += 1;
                opts.tab = args.get(i).cloned();
            }
            "--size" => {
                i += 1;
                if let Some((w, h)) = args.get(i).and_then(|s| s.split_once('x'))
                    && let (Ok(w), Ok(h)) = (w.parse::<i32>(), h.parse::<i32>())
                    && w > 200
                    && h > 200
                {
                    opts.size = (w, h);
                }
            }
            "--anchor" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    opts.anchor = serde_json::from_str(raw).ok();
                }
            }
            "--shot" => {
                i += 1;
                opts.shot_out = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| "tender-board.png".into()),
                );
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    i += 1;
                    opts.shot_tab = Some(next.clone());
                }
            }
            other => {
                eprintln!("tender-board: unknown flag `{other}`");
                return Err(1);
            }
        }
        i += 1;
    }
    Ok(opts)
}

/// Refreshes the drawer when tender's files change, and reloads its font when the config does.
/// Keep what it returns.
fn watch(paths: &Paths, tx: &Sender<Msg>) -> Vec<gio::FileMonitor> {
    let send = |msg: fn() -> Msg| {
        let tx = tx.clone();
        move || {
            let _ = tx.try_send(msg());
        }
    };
    let mut monitors = boot::watch_files(
        [
            paths.state_file(),
            paths.ledger_file(),
            paths.credits_file(),
            paths.credits_ledger_file(),
            paths.spend_file(),
            // A sign-in starting, finishing or giving up changes what the Suno card says.
            paths.suno_login_file(),
            paths.suno_auth_file(),
        ],
        send(|| Msg::Refresh),
    );
    monitors.extend(boot::watch_files(
        [paths.config_file()],
        send(|| Msg::Restyle),
    ));
    for dir in [paths.active_dir(), paths.batches_dir()] {
        monitors.extend(watch_folder(&dir, send(|| Msg::Refresh)));
    }
    monitors
}

/// Calls `f` once a burst of changes inside `dir` settles: calls in flight and batch records come
/// and go under names nobody knows ahead, which `boot::watch_files` cannot follow.
fn watch_folder(dir: &std::path::Path, f: impl Fn() + 'static) -> Option<gio::FileMonitor> {
    let m = gio::File::for_path(dir)
        .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        .ok()?;
    let f = Rc::new(f);
    let pending = Rc::new(Cell::new(false));
    m.connect_changed(move |_, _, _, _| {
        if pending.replace(true) {
            return;
        }
        let (f, pending) = (f.clone(), pending.clone());
        glib::timeout_add_local_once(Duration::from_millis(150), move || {
            pending.set(false);
            f();
        });
    });
    Some(m)
}

pub fn run() -> i32 {
    if boot::version_flag("tender-board", env!("CARGO_PKG_VERSION")) {
        return 0;
    }
    let opts = match parse_args() {
        Ok(o) => o,
        Err(code) => return code,
    };
    if opts.window {
        let tab = opts
            .tab
            .as_deref()
            .or(opts.shot_tab.as_deref())
            .and_then(crate::window::WinTab::parse)
            .unwrap_or(crate::window::WinTab::Overview);
        return crate::window::run(crate::window::WindowOpts {
            demo: opts.demo,
            tab,
            shot_out: opts.shot_out,
            size: opts.size,
        });
    }
    let is_shot = opts.shot_out.is_some();
    let initial_anchor = opts.anchor;
    let shot_out = opts.shot_out;
    let shot_tab = opts.shot_tab;

    let paths = Paths::from_env();
    let server = if is_shot {
        None
    } else {
        match control::claim(&paths.board_socket(), &paths.board_lock()) {
            Ok(Claim::Ours(server)) => Some(server),
            // Started twice at once: the copy that runs opens where this one was asked to.
            Ok(Claim::Taken) => {
                let show = serde_json::json!({ "cmd": "show", "anchor": initial_anchor });
                return control::hand_over(&paths.board_socket(), &show);
            }
            Err(e) => {
                eprintln!("tender-board: {e}");
                return 1;
            }
        }
    };

    let app = boot::application("io.github.nathanielinman.Tender");
    let (tx, rx) = async_channel::unbounded::<Msg>();
    boot::on_activate_once(&app, move |app| {
        let board = Board::new(app, tx.clone(), is_shot);
        boot::on_terminate({
            let (board, app) = (board.clone(), app.clone());
            move || board.quit(&app)
        });
        if let Some(out) = shot_out {
            let (tab, detail) = match shot_tab.as_deref() {
                Some("ledger") | Some("log") => (Tab::Ledger, None),
                Some("resets") => (Tab::Resets, None),
                Some("overview") | None => (Tab::Overview, None),
                Some(service) => (Tab::Overview, Some(service.to_string())),
            };
            let loop_board = board.clone();
            boot::run_loop(rx, (), move |msg| loop_board.handle(msg));
            board.shoot(out, tab, detail, app.clone());
            return;
        }

        let drawers =
            boot::join_drawers_when("tender", board.open_flag(), &tx, || Msg::OtherDrawerOpened);
        board.enable_idle_exit(app);
        if let Some(server) = server {
            let tx = tx.clone();
            server.serve(move |c: ControlMsg| tx.send_blocking(c.into_msg()).is_ok());
        }
        let watches = watch(&paths, &tx);
        board.handle(Msg::Control {
            cmd: "show".into(),
            anchor: initial_anchor,
        });
        boot::run_loop(rx, (drawers, watches), move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[]).into()
}
