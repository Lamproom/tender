//! The real binary against a fake Gemini API on loopback, in isolated directories.
#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tender_core::testing::TempDir;

const KEY: &str = "AIzaSyFAKE-test-key-0123456789abcdefghij";

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    has_key: bool,
    auth: Option<String>,
    body: String,
}

/// What the fake answers. `None` drops the connection without a word.
type Answer = Option<(u16, String, Vec<(&'static str, String)>)>;
type Handler = dyn Fn(&Req) -> Answer + Send + Sync;

struct Fake {
    root: String,
    log: Arc<Mutex<Vec<Req>>>,
}

fn read_request(s: &TcpStream) -> Option<Req> {
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let (mut len, mut has_key, mut auth) = (0usize, false, None);
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        match k.to_ascii_lowercase().as_str() {
            "content-length" => len = v.trim().parse().ok()?,
            "x-goog-api-key" => has_key = v.trim() == KEY,
            "authorization" => auth = Some(v.trim().to_string()),
            _ => {}
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    Some(Req {
        method,
        path,
        has_key,
        auth,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

impl Fake {
    fn start(handler: impl Fn(&Req) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let seen = log.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let (handler, seen) = (handler.clone(), seen.clone());
                std::thread::spawn(move || {
                    let Some(req) = read_request(&s) else { return };
                    seen.lock().unwrap().push(req.clone());
                    if let Some((status, body, headers)) = handler(&req) {
                        let extra: String = headers
                            .iter()
                            .map(|(k, v)| format!("{k}: {v}\r\n"))
                            .collect();
                        let _ = write!(
                            &s,
                            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{extra}\r\n{body}",
                            body.len()
                        );
                    }
                });
            }
        });
        Self { root, log }
    }

    fn requests(&self) -> Vec<Req> {
        self.log.lock().unwrap().clone()
    }
}

fn ok(v: Value) -> Answer {
    Some((200, v.to_string(), vec![]))
}

fn status(code: u16, msg: &str) -> Answer {
    Some((
        code,
        json!({"error": {"code": code, "message": msg}}).to_string(),
        vec![],
    ))
}

/// A 2x2 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGPoOHABiBggFAA5jghhX3qUegAAAABJRU5ErkJggg==";

fn image_reply() -> Value {
    json!({
        "service_tier": "standard",
        "steps": [{"content": [{"type": "image", "data": PNG}]}],
        "usage": {
            "total_input_tokens": 17, "total_output_tokens": 1317, "total_thought_tokens": 760,
            "output_tokens_by_modality": [{"modality": "image", "tokens": 1120}]
        }
    })
}
const GEN_COST: f64 = 0.040803;

fn batch_item(key: &str) -> Value {
    json!({
        "metadata": {"key": key},
        "response": {
            "candidates": [{"content": {"parts": [
                {"inlineData": {"mimeType": "image/png", "data": PNG}}]}}],
            "usageMetadata": {
                "promptTokenCount": 17, "candidatesTokenCount": 1317, "thoughtsTokenCount": 760,
                "candidatesTokensDetails": [{"modality": "IMAGE", "tokenCount": 1120}]}
        }
    })
}
const BATCH_COST: f64 = 0.0204015;

fn batch(id: &str, state: &str, keys: &[&str]) -> Value {
    json!({
        "name": format!("batches/{id}"),
        "metadata": {
            "state": state,
            "output": {"inlinedResponses": {"inlinedResponses":
                keys.iter().map(|k| batch_item(k)).collect::<Vec<_>>()}}
        }
    })
}

struct Rig {
    dir: TempDir,
    api: String,
    key: bool,
}

impl Rig {
    fn new(fake: &Fake) -> Self {
        let dir = TempDir::new("cli");
        for d in ["state", "run", "home", "brain", "bin", "work"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Self {
            dir,
            api: fake.root.clone(),
            key: true,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tender"));
        let system = std::env::var("PATH").unwrap_or_default();
        c.args(args)
            .current_dir(self.path("work"))
            .env_clear()
            .env("PATH", format!("{}:{system}", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("TENDER_CONFIG_DIR", self.path("config"))
            .env("TENDER_STATE_DIR", self.path("state"))
            .env("TENDER_RUNTIME_DIR", self.path("run/tender"))
            .env("TENDER_ANTIGRAVITY_BRAIN_DIR", self.path("brain"))
            .env("TENDER_API_ROOT", &self.api)
            .env("TENDER_SUNO_ROOT", &self.api)
            .env("TENDER_ELEVENLABS_ROOT", &self.api)
            .env("TENDER_MESHY_ROOT", &self.api)
            .stdin(Stdio::null());
        if self.key {
            c.env("NANO_BANANA_API_KEY", KEY);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Run and require an exit code. Returns stdout and stderr together.
    fn expect(&self, code: i32, args: &[&str]) -> String {
        let out = self.run(args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(code), "{args:?}: {text}");
        text
    }

    fn gen_args<'a>(&self, out: &'a str) -> Vec<&'a str> {
        vec!["gen", "-p", "a lamp", "-o", out, "--allow-paid"]
    }

    fn manifest(&self, outs: &[&str]) {
        let lines: Vec<String> = outs
            .iter()
            .map(|o| json!({"key": o, "prompt": o, "out": format!("{o}.png")}).to_string())
            .collect();
        std::fs::write(self.path("work/m.jsonl"), lines.join("\n")).unwrap();
    }

    fn submit(&self, code: i32, extra: &[&str]) -> String {
        let mut args = vec!["batch", "submit", "m.jsonl", "--allow-paid"];
        args.extend(extra);
        self.expect(code, &args)
    }

    fn rows(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("state/ledger.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn spent(&self) -> f64 {
        self.rows()
            .iter()
            .map(|r| r["cost_usd"].as_f64().unwrap())
            .sum()
    }

    fn state(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.path("state/state.json")).unwrap())
            .unwrap()
    }

    fn records(&self) -> Vec<String> {
        std::fs::read_dir(self.path("state/batches"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".json"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Make a tracked batch look `hours` old.
    fn age(&self, id: &str, hours: i64) {
        let p = self.path(&format!("state/batches/{id}.json"));
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["created_at"] = json!(chrono::Utc::now() - chrono::Duration::hours(hours));
        std::fs::write(&p, v.to_string()).unwrap();
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn help_and_stray_arguments_never_run_the_command() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    rig.expect(0, &["lock"]);
    rig.expect(0, &["deposit", "40"]);
    let before = rig.state();
    for (code, args) in [
        (0, &["unlock", "--help"][..]),
        (0, &["lock-toggle", "-h"]),
        (0, &["gen", "--help"]),
        (0, &["batch", "--help"]),
        (0, &["batch", "submit", "--help"]),
        (2, &["unlock", "now"]),
        (2, &["unlock", "--dry-run"]),
        (2, &["topup", "5", "--dry-run"]),
        (2, &["topup", "5", "6"]),
        (2, &["topup", "1e308"]),
        (2, &["topup", "nan"]),
        (2, &["deposit", "50", "60"]),
        (2, &["deposit", "-5"]),
        (2, &["status", "--jsn"]),
        (2, &["batch", "cancel"]),
        (2, &["batch", "cancel", ""]),
        (2, &["batch", "cancel", "../models/x"]),
        (
            2,
            &[
                "gen",
                "-p",
                "x",
                "-o",
                "x.png",
                "--allow-paid",
                "--tag",
                "--dry-run",
            ],
        ),
        (2, &["gen", "-p", "x", "stray", "-o", "x.png"]),
        (2, &["nope"]),
    ] {
        rig.expect(code, args);
    }
    assert_eq!(rig.state(), before);
    assert!(fake.requests().is_empty());
}

#[test]
fn a_lock_and_topup_made_during_a_call_survive_it() {
    let fake = Fake::start(|_| {
        std::thread::sleep(Duration::from_millis(1500));
        ok(image_reply())
    });
    let rig = Rig::new(&fake);
    let call = rig.spawn(&rig.gen_args("a.png"));
    let start = Instant::now();
    while fake.requests().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    rig.expect(0, &["lock"]);
    rig.expect(0, &["topup", "25"]);
    assert!(call.wait_with_output().unwrap().status.success());
    assert_eq!(rig.state()["api_locked"], json!(true));
    assert_eq!(rig.state()["deposit_usd"], json!(125.0));
    assert!(rig.path("work/a.png").is_file());
    assert!(close(rig.spent(), GEN_COST));
    rig.expect(5, &rig.gen_args("b.png"));
    assert_eq!(fake.requests().len(), 1);
}

#[test]
fn requests_that_could_not_be_saved_are_never_sent() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    std::fs::create_dir(rig.path("work/dir.png")).unwrap();
    std::fs::write(rig.path("work/old.png"), b"mine").unwrap();
    for out in ["dir.png", "old.png", "/proc/x/y.png", "/", "noext"] {
        rig.expect(1, &rig.gen_args(out));
        let mut dry = rig.gen_args(out);
        dry.push("--dry-run");
        rig.expect(1, &dry);
    }
    let mut bad = rig.gen_args("ok.png");
    bad.extend(["--aspect", "17:3"]);
    rig.expect(1, &bad);
    let mut bad = rig.gen_args("ok.png");
    bad.extend(["--ref", "none.png"]);
    rig.expect(1, &bad);
    assert!(fake.requests().is_empty());
    assert!(rig.rows().is_empty());

    let mut again = rig.gen_args("old.png");
    again.push("--overwrite");
    rig.expect(0, &again);
    assert_ne!(std::fs::read(rig.path("work/old.png")).unwrap(), b"mine");
}

#[test]
fn a_paid_image_that_cannot_be_written_is_logged_and_kept() {
    let blocked: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let b = blocked.clone();
    let fake = Fake::start(move |_| {
        // The destination turns into a directory while the call is out.
        std::fs::create_dir(b.lock().unwrap().as_ref().unwrap()).unwrap();
        ok(image_reply())
    });
    let rig = Rig::new(&fake);
    *blocked.lock().unwrap() = Some(rig.path("work/a.png"));
    let mut args = rig.gen_args("a.png");
    args.push("--overwrite");
    let text = rig.expect(3, &args);
    assert!(close(rig.spent(), GEN_COST));
    let kept: Vec<_> = std::fs::read_dir(rig.path("state/recovered"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(text.contains(kept[0].file_name().to_str().unwrap()));
}

#[test]
fn a_refusal_that_cost_money_is_logged_with_its_reason() {
    let fake = Fake::start(|_| {
        let mut v = image_reply();
        v["steps"] = json!([{"content": [{"type": "text", "text": "I can't draw that."}]}]);
        ok(v)
    });
    let rig = Rig::new(&fake);
    let text = rig.expect(3, &rig.gen_args("a.png"));
    assert!(text.contains("I can't draw that."), "{text}");
    assert!(close(rig.spent(), GEN_COST));
}

#[test]
fn lost_answers_rate_limits_and_server_errors_have_their_own_codes() {
    let fake = Fake::start(|r| {
        if r.body.contains("drop") {
            None
        } else if r.body.contains("slow down") {
            status(429, "quota")
        } else {
            status(400, "blocked")
        }
    });
    let rig = Rig::new(&fake);
    let send =
        |code: i32, p: &str| rig.expect(code, &["gen", "-p", p, "-o", "a.png", "--allow-paid"]);
    let text = send(4, "drop");
    assert!(text.contains("Do not retry"), "{text}");
    // It may have been billed, so the cap counts it.
    assert!(close(rig.spent(), 0.041));
    send(6, "slow down");
    send(1, "no");
    assert!(close(rig.spent(), 0.041));

    let nobody = Rig {
        api: "http://127.0.0.1:9".into(),
        ..Rig::new(&fake)
    };
    let text = nobody.expect(1, &nobody.gen_args("a.png"));
    assert!(text.contains("nothing was sent"), "{text}");
    assert!(nobody.rows().is_empty());
}

#[test]
fn the_key_is_never_stored_printed_or_sent_elsewhere() {
    let other = Fake::start(|_| ok(image_reply()));
    let to = other.root.clone();
    let fake = Fake::start(move |r| {
        if r.body.contains("redirect") {
            Some((307, String::new(), vec![("Location", format!("{to}/x"))]))
        } else if r.body.contains("echo") {
            status(403, &format!("Consumer 'api_key:{KEY}' has been suspended"))
        } else {
            Some((302, String::new(), vec![("Location", format!("{to}/y"))]))
        }
    });
    let rig = Rig::new(&fake);
    let mut seen = rig.expect(1, &["gen", "-p", "redirect", "-o", "a.png", "--allow-paid"]);
    seen += &rig.expect(1, &["gen", "-p", "echo", "-o", "a.png", "--allow-paid"]);
    seen += &rig.expect(1, &["batch", "status", "b1"]);
    seen += &rig.expect(0, &["status"]);
    seen += &std::fs::read_to_string(rig.path("state/state.json")).unwrap();
    seen += &std::fs::read_to_string(rig.path("state/ledger.jsonl")).unwrap();
    assert!(!seen.contains("AIza"), "{seen}");
    assert!(seen.contains("[REDACTED]"));
    assert!(fake.requests().iter().all(|r| r.has_key));
    assert!(other.requests().is_empty());
    let wild = Rig {
        api: "http://192.0.2.1:80".into(),
        ..Rig::new(&fake)
    };
    let text = wild.expect(1, &wild.gen_args("a.png"));
    assert!(text.contains("127.0.0.1"), "{text}");
}

#[test]
fn the_cap_stops_a_batch_before_it_is_sent_and_counts_one_in_progress() {
    let fake = Fake::start(|r| match r.method.as_str() {
        "POST" => ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}})),
        _ => ok(batch("b1", "BATCH_STATE_RUNNING", &[])),
    });
    let rig = Rig::new(&fake);
    rig.expect(0, &["deposit", "0.05"]);
    rig.manifest(&["a", "b", "c"]);
    rig.submit(5, &[]);
    rig.submit(5, &["--dry-run"]);
    assert!(fake.requests().is_empty());

    rig.manifest(&["a", "b"]);
    rig.submit(0, &[]);
    // $0.04 is bought but not collected; $0.02 more does not fit.
    rig.manifest(&["c"]);
    rig.submit(5, &[]);
    rig.expect(5, &rig.gen_args("d.png"));
    assert_eq!(fake.requests().len(), 1);
}

#[test]
fn a_lost_submit_is_not_bought_twice_and_can_be_recovered() {
    let name: Arc<Mutex<Option<String>>> = Arc::default();
    let n = name.clone();
    let fake = Fake::start(move |r| {
        if r.path.ends_with(":batchGenerateContent") {
            let v: Value = serde_json::from_str(&r.body).unwrap();
            *n.lock().unwrap() = v["batch"]["displayName"].as_str().map(str::to_string);
            None
        } else if r.path.starts_with("/v1beta/batches?") {
            if r.path.contains("pageToken=p2") {
                let mut b = batch("b9", "BATCH_STATE_SUCCEEDED", &["a", "b"]);
                b["metadata"]["displayName"] = json!(*n.lock().unwrap());
                ok(json!({"operations": [b]}))
            } else {
                ok(
                    json!({"operations": [batch("other", "BATCH_STATE_SUCCEEDED", &[])], "nextPageToken": "p2"}),
                )
            }
        } else {
            ok(batch("b9", "BATCH_STATE_SUCCEEDED", &["a", "b"]))
        }
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a", "b"]);
    let text = rig.submit(4, &[]);
    assert!(text.contains("Do not resubmit"), "{text}");
    rig.submit(4, &[]);
    assert_eq!(fake.requests().len(), 1, "bought twice");
    rig.expect(4, &["batch", "collect"]);

    let text = rig.expect(0, &["batch", "recover"]);
    assert!(text.contains("batches/b9"), "{text}");
    assert_eq!(rig.records(), ["b9.json"]);
    rig.expect(0, &["batch", "collect", "b9"]);
    assert!(close(rig.spent(), 2.0 * BATCH_COST));
    assert!(rig.path("work/a.png").is_file());
}

#[test]
fn a_submit_the_api_never_saw_can_be_given_up_and_sent_again() {
    let first: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
    let fake = Fake::start(move |r| {
        if r.path.starts_with("/v1beta/batches?") {
            return ok(json!({}));
        }
        if std::mem::take(&mut *first.lock().unwrap()) {
            return None;
        }
        ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}))
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(4, &[]);
    rig.expect(1, &["batch", "recover"]);
    let id = rig.records()[0].replace(".json", "");
    rig.expect(1, &["batch", "discard", &id]);
    rig.expect(0, &["batch", "discard", &id, "--force"]);
    rig.submit(0, &[]);
}

#[test]
fn a_rejected_submit_leaves_nothing_behind() {
    let fake = Fake::start(|_| status(400, "bad request"));
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(1, &[]);
    assert!(rig.records().is_empty());
    assert!(close(rig.spent(), 0.0));
}

#[test]
fn collecting_twice_at_once_bills_once() {
    let fake = Fake::start(|r| match r.method.as_str() {
        "POST" => ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}})),
        _ => {
            std::thread::sleep(Duration::from_millis(700));
            ok(batch("b1", "BATCH_STATE_SUCCEEDED", &["a", "b"]))
        }
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a", "b"]);
    rig.submit(0, &[]);
    let one = rig.spawn(&["batch", "collect", "b1"]);
    let two = rig.spawn(&["batch", "collect", "--all"]);
    assert!(one.wait_with_output().unwrap().status.success());
    assert!(two.wait_with_output().unwrap().status.success());
    assert_eq!(rig.rows().len(), 2);
    assert!(close(rig.spent(), 2.0 * BATCH_COST));
    assert!(!rig.path("work/a-2.png").exists());
}

#[test]
fn images_that_could_not_be_written_stay_collectable() {
    let fake = Fake::start(|r| match r.method.as_str() {
        "POST" => ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}})),
        _ => ok(batch("b1", "BATCH_STATE_SUCCEEDED", &["sub/a"])),
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["sub/a"]);
    rig.submit(0, &[]);
    std::fs::write(rig.path("work/sub"), b"in the way").unwrap();
    rig.expect(3, &["batch", "collect", "b1"]);
    rig.expect(3, &["batch", "collect", "--all"]);
    std::fs::remove_file(rig.path("work/sub")).unwrap();
    rig.expect(0, &["batch", "collect", "--all"]);
    assert!(rig.path("work/sub/a.png").is_file());
    assert!(close(rig.spent(), BATCH_COST));
    let text = rig.expect(0, &["batch", "collect", "b1"]);
    assert!(text.contains("already collected"));
}

#[test]
fn one_bad_batch_does_not_hide_the_others() {
    let fake = Fake::start(|r| {
        if r.method == "POST" {
            let v: Value = serde_json::from_str(&r.body).unwrap();
            let id = v["batch"]["displayName"].as_str().unwrap();
            let id = id.split('-').next().unwrap().to_string();
            return ok(
                json!({"name": format!("batches/{id}"), "metadata": {"state": "BATCH_STATE_PENDING"}}),
            );
        }
        match r.path.rsplit('/').next().unwrap() {
            "gone" => status(404, "not found"),
            "broken" => status(500, "oops"),
            "failed" => {
                ok(json!({"name": "batches/failed", "done": true, "error": {"message": "no luck"}}))
            }
            id => ok(batch(id, "BATCH_STATE_SUCCEEDED", &["good"])),
        }
    });
    let rig = Rig::new(&fake);
    for id in ["gone", "broken", "failed", "good"] {
        rig.manifest(&[id]);
        rig.submit(0, &["--name", id]);
    }
    // Past the 48 hours Google keeps a batch.
    rig.age("gone", 60);
    let out = rig.run(&["batch", "collect", "--all", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["collected"][0]["short_id"], json!("good"));
    assert_eq!(v["errors"][0]["id"], json!("broken"));
    assert_eq!(v["failed"].as_array().unwrap().len(), 2);
    assert!(v.to_string().contains("no luck"));
    assert!(rig.path("work/good.png").is_file());
    // Dead ones are not asked about again.
    let before = fake.requests().len();
    rig.expect(1, &["batch", "status"]);
    assert_eq!(fake.requests().len(), before + 1);
}

#[test]
fn a_batch_that_finished_before_the_cancel_keeps_its_images() {
    let state = Arc::new(Mutex::new("BATCH_STATE_RUNNING"));
    let s = state.clone();
    let fake = Fake::start(move |r| {
        if r.path.ends_with(":cancel") {
            *s.lock().unwrap() = "BATCH_STATE_SUCCEEDED";
            return ok(json!({}));
        }
        match r.method.as_str() {
            "POST" => {
                ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}))
            }
            _ => ok(batch("b1", *s.lock().unwrap(), &["a"])),
        }
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(0, &[]);
    let text = rig.expect(1, &["batch", "cancel", "b1"]);
    assert!(text.contains("collect it"), "{text}");
    rig.expect(0, &["batch", "collect", "--all"]);
    assert!(rig.path("work/a.png").is_file());
}

#[test]
fn waiting_survives_failed_checks() {
    let polls = Arc::new(Mutex::new(0));
    let p = polls.clone();
    let fake = Fake::start(move |r| {
        if r.method == "POST" {
            return ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}));
        }
        let mut n = p.lock().unwrap();
        *n += 1;
        match *n {
            1 => status(503, "busy"),
            2 => None,
            _ => ok(batch("b1", "BATCH_STATE_SUCCEEDED", &["a"])),
        }
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(0, &["--wait", "--poll-secs", "5"]);
    assert!(rig.path("work/a.png").is_file());
    assert_eq!(*polls.lock().unwrap(), 3);
}

#[test]
fn collecting_does_not_lift_an_exhausted_balance() {
    let fake = Fake::start(|r| {
        if r.path.ends_with("/interactions") {
            return status(402, "depleted");
        }
        match r.method.as_str() {
            "POST" => {
                ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}))
            }
            _ => ok(batch("b1", "BATCH_STATE_SUCCEEDED", &["a"])),
        }
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(0, &[]);
    rig.expect(1, &rig.gen_args("x.png"));
    rig.expect(0, &["batch", "collect", "b1"]);
    assert!(rig.state()["exhausted_402_at"].is_string());
    rig.expect(5, &rig.gen_args("x.png"));
    rig.expect(0, &["topup", "5"]);
    assert!(rig.state()["exhausted_402_at"].is_null());
}

#[test]
fn file_mode_uploads_then_downloads_results() {
    let fake = Fake::start(|r| {
        let host = r.path.as_str();
        if host.starts_with("/upload/") {
            // The upload address comes back on the same loopback root.
            return Some((
                200,
                String::new(),
                vec![("x-goog-upload-url", "PLACEHOLDER".to_string())],
            ));
        }
        ok(json!({}))
    });
    // An upload address off Google's hosts is refused before any image data leaves.
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    let text = rig.submit(1, &["--file-mode"]);
    assert!(text.contains("refusing to upload"), "{text}");
    assert!(rig.records().is_empty());

    let root: Arc<Mutex<String>> = Arc::default();
    let at = root.clone();
    let fake = Fake::start(move |r| {
        if r.path == "/upload/v1beta/files" {
            let url = format!("{}/session/1", at.lock().unwrap());
            return Some((200, String::new(), vec![("x-goog-upload-url", url)]));
        }
        if r.path == "/session/1" {
            assert!(!r.has_key);
            return ok(json!({"file": {"name": "files/in1"}}));
        }
        if r.path.ends_with(":batchGenerateContent") {
            assert!(r.body.contains("files/in1"));
            return ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}));
        }
        if r.path == "/download/v1beta/files/out1:download?alt=media" {
            let line = json!({"key": "a", "response": batch_item("a")["response"]});
            return Some((200, format!("{line}\n"), vec![]));
        }
        ok(
            json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_SUCCEEDED",
            "output": {"responsesFile": "files/out1"}}}),
        )
    });
    *root.lock().unwrap() = fake.root.clone();
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(0, &["--file-mode"]);
    rig.expect(0, &["batch", "collect", "b1"]);
    assert!(rig.path("work/a.png").is_file());
    assert!(close(rig.spent(), BATCH_COST));
}

#[test]
fn what_was_approved_is_what_gets_submitted() {
    let fake = Fake::start(|_| {
        ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}}))
    });
    let mut rig = Rig::new(&fake);
    rig.key = false;
    rig.manifest(&["a", "b"]);
    // This broker takes its time: the manifest grows while approval is pending.
    let grow = json!({"key": "c", "prompt": "c", "out": "c.png"});
    let stub = rig.path("bin/broker");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\necho \"$4\" > {reason}\nprintf '\\n%s' '{grow}' >> m.jsonl\nwhile [ \"$1\" != -- ]; do shift; done; shift\nNANO_BANANA_API_KEY={KEY} exec \"$@\"\n",
            reason = rig.path("reason").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    rig.submit(0, &["--tag", "t"]);
    let reason = std::fs::read_to_string(rig.path("reason")).unwrap();
    assert!(
        reason.contains("2 images") && reason.contains("$0.04"),
        "{reason}"
    );
    let sent = &fake.requests()[0].body;
    assert_eq!(sent.matches("\"metadata\"").count(), 2);
    let left: Vec<_> = std::fs::read_dir(rig.path("run/tender"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("manifest-"))
        .collect();
    assert!(left.is_empty(), "the snapshot was left behind");

    // A prompt that looks like an option survives the trip.
    rig.expect(
        3,
        &["gen", "--prompt=--help me", "-o", "a.png", "--allow-paid"],
    );
    assert!(fake.requests()[1].body.contains("--help me"));
}

#[test]
fn damaged_state_is_shown_and_refused() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    std::fs::write(rig.path("state/state.json"), "{\"api_locked\": true, \"dep").unwrap();
    rig.expect(1, &["status"]);
    rig.expect(1, &["doctor"]);
    rig.expect(1, &rig.gen_args("a.png"));
    assert!(fake.requests().is_empty());

    let mut bar = rig.spawn(&["bar"]);
    let mut line = String::new();
    BufReader::new(bar.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["class"], json!("error"));
    bar.kill().unwrap();
    bar.wait().unwrap();
}

#[test]
fn an_unreadable_ledger_blocks_spending_until_repaired() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    rig.expect(0, &["record-spend", "5"]);
    let p = rig.path("state/ledger.jsonl");
    let mut raw = std::fs::read_to_string(&p).unwrap();
    raw.push_str("{\"ts\":\"20");
    std::fs::write(&p, raw).unwrap();
    rig.expect(0, &["record-spend", "50"]);
    rig.expect(5, &rig.gen_args("a.png"));
    rig.expect(0, &["ledger", "--repair"]);
    assert!(close(rig.spent(), 55.0));
    rig.expect(0, &rig.gen_args("a.png"));
}

#[test]
fn the_bar_stops_when_its_reader_goes_away() {
    let fake = Fake::start(|_| ok(json!({})));
    let rig = Rig::new(&fake);
    let mut bar = rig.spawn(&["bar"]);
    let mut out = BufReader::new(bar.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.contains("\"idle\""), "{line}");
    drop(out);
    let start = Instant::now();
    while bar.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "still polling");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn many_processes_can_record_and_top_up_at_once() {
    let fake = Fake::start(|_| ok(json!({})));
    let rig = Rig::new(&fake);
    let kids: Vec<Child> = (0..30)
        .flat_map(|_| {
            [
                rig.spawn(&["record-spend", "0.10"]),
                rig.spawn(&["topup", "1"]),
            ]
        })
        .collect();
    for k in kids {
        assert!(k.wait_with_output().unwrap().status.success());
    }
    assert!(close(rig.spent(), 3.0));
    assert_eq!(rig.state()["deposit_usd"], json!(130.0));
}

/// `%XX` escapes back to text, for reading the sign-in page's query in a test.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// A fake Suno: sign-in under `/oauth`, the balance at `/v0/account/usage`. Each token answer
/// hands out generation `n`; only the newest access token reads.
struct FakeSuno {
    fake: Fake,
    generation: Arc<Mutex<u32>>,
    renew: Arc<Mutex<bool>>,
}

impl FakeSuno {
    fn start() -> Self {
        let generation = Arc::new(Mutex::new(0u32));
        let renew = Arc::new(Mutex::new(true));
        let (g, r) = (generation.clone(), renew.clone());
        let fake = Fake::start(move |req| {
            let path = req.path.split('?').next().unwrap_or_default();
            match (req.method.as_str(), path) {
                ("POST", "/oauth/register/") => {
                    assert!(req.body.contains("\"token_endpoint_auth_method\":\"none\""));
                    assert!(!req.body.contains("credits:spend"), "asks to spend");
                    Some((201, json!({"client_id": "dcr-test"}).to_string(), vec![]))
                }
                ("POST", "/oauth/token/") => {
                    let refreshing = req.body.contains("grant_type=refresh_token");
                    if refreshing && !*r.lock().unwrap() {
                        let body = json!({"error": "invalid_grant"}).to_string();
                        return Some((400, body, vec![]));
                    }
                    let mut n = g.lock().unwrap();
                    if refreshing {
                        assert!(req.body.contains(&format!("refresh_token=ref-{}", *n)));
                    } else {
                        assert!(req.body.contains("code=the-code"), "{}", req.body);
                        assert!(req.body.contains("code_verifier="), "{}", req.body);
                    }
                    *n += 1;
                    ok(json!({
                        "access_token": format!("acc-{n}"), "refresh_token": format!("ref-{n}"),
                        "expires_in": 3600, "token_type": "Bearer"
                    }))
                }
                ("GET", "/v0/account/usage") => {
                    let current = format!("Bearer acc-{}", *g.lock().unwrap());
                    if req.auth.as_deref() != Some(current.as_str()) {
                        return Some((401, json!({"error": "expired"}).to_string(), vec![]));
                    }
                    ok(json!({
                        "credits_remaining": 8860, "download_credits_remaining": 10,
                        "monthly_limit": 10000, "monthly_usage": 1140,
                        "plan": {"name": "Premier Plan", "period": "year"},
                        "renews_on": "2027-11-13T14:40:52Z"
                    }))
                }
                _ => status(404, "no such page"),
            }
        });
        Self {
            fake,
            generation,
            renew,
        }
    }

    fn token_calls(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.path == "/oauth/token/")
            .count()
    }
}

fn suno_rig(suno: &FakeSuno) -> Rig {
    let rig = Rig::new(&suno.fake);
    std::fs::create_dir_all(rig.path("config")).unwrap();
    std::fs::write(
        rig.path("config/config.toml"),
        "[credits.suno]\ndownloads = 60\nreset_day = 13\nalert_on = \"downloads\"\n",
    )
    .unwrap();
    rig
}

/// Run `tender credits login suno` and play the browser: open the page it prints and come back
/// to its loopback address the way Suno would.
fn sign_in(rig: &Rig) -> String {
    let mut child = rig.spawn(&["credits", "login", "suno", "--no-browser"]);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut page = String::new();
    let mut printed = String::new();
    while page.is_empty() {
        let mut line = String::new();
        assert!(
            out.read_line(&mut line).unwrap() > 0,
            "no page printed: {printed}"
        );
        printed.push_str(&line);
        if let Some(url) = line.trim().strip_prefix("http") {
            page = format!("http{url}");
        }
    }
    let query = page.split_once('?').unwrap().1;
    let param = |k: &str| {
        query
            .split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(unescape)
            .unwrap()
    };
    assert!(page.contains("/oauth/authorize/?"), "{page}");
    // Pressed again while it waits: the same page comes back, and no second sign-in starts.
    let again = rig.expect(0, &["credits", "login", "suno", "--no-browser"]);
    assert!(
        again.contains("Already waiting") && again.contains(&page),
        "{again}"
    );
    let listed: Value = serde_json::from_str(&rig.expect(0, &["credits", "--json"])).unwrap();
    assert_eq!(listed["services"][0]["login_pending"], json!(true));
    assert_eq!(param("code_challenge_method"), "S256");
    assert_eq!(param("scope"), "api:v0 profile:read offline_access");
    let back = param("redirect_uri");
    let addr = back
        .strip_prefix("http://")
        .and_then(|r| r.split('/').next())
        .unwrap();
    // A stray request (a favicon) must not end the wait.
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET /favicon.ico HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    let mut s = TcpStream::connect(addr).unwrap();
    write!(
        s,
        "GET /callback?code=the-code&state={} HTTP/1.1\r\nHost: {addr}\r\n\r\n",
        param("state")
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    let done = child.wait_with_output().unwrap();
    let text = format!("{printed}{rest}{}", String::from_utf8_lossy(&done.stderr));
    assert!(done.status.success(), "{text}");
    assert!(
        !rig.path("run/tender/suno-login.json").exists(),
        "still marked as waiting"
    );
    text
}

#[test]
fn suno_signs_in_once_then_reads_and_renews_on_its_own() {
    let suno = FakeSuno::start();
    let rig = suno_rig(&suno);
    let mut seen = String::new();

    // Before signing in: a read of everything skips Suno and says why; naming it fails.
    let text = rig.expect(0, &["credits", "read"]);
    assert!(
        text.contains("not signed in (tender credits login suno)"),
        "{text}"
    );
    let text = rig.expect(1, &["credits", "read", "suno"]);
    assert!(text.contains("run `tender credits login suno`"), "{text}");
    let text = rig.expect(0, &["credits"]);
    assert!(text.contains("not signed in"), "{text}");
    seen.push_str(&text);

    let text = sign_in(&rig);
    assert!(text.contains("Signed in to Suno"), "{text}");
    assert!(text.contains("8,860 / 10,000 · dl 10/60"), "{text}");
    seen.push_str(&text);
    let auth = rig.path("state/suno-auth.json");
    let mode = std::fs::metadata(&auth).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the sign-in is readable by others");
    let text = rig.expect(0, &["credits"]);
    assert!(!text.contains("not signed in"), "{text}");
    seen.push_str(&text);

    // A read of everything now includes Suno, with no broker in sight.
    let before = suno.token_calls();
    seen.push_str(&rig.expect(0, &["credits", "read"]));
    assert_eq!(suno.token_calls(), before, "a fresh token was renewed");

    // Suno dropped the token early: renew once and read.
    *suno.generation.lock().unwrap() += 5;
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
    v["refresh_token"] = json!(format!("ref-{}", *suno.generation.lock().unwrap()));
    std::fs::write(&auth, v.to_string()).unwrap();
    seen.push_str(&rig.expect(0, &["credits", "read", "suno"]));
    assert_eq!(suno.token_calls(), before + 1);

    // About to run out: renewed before the read, and the new refresh token is kept.
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
    v["expires_at"] = json!(chrono::Utc::now() + chrono::Duration::seconds(30));
    std::fs::write(&auth, v.to_string()).unwrap();
    seen.push_str(&rig.expect(0, &["credits", "read", "suno", "--quiet"]));
    assert_eq!(suno.token_calls(), before + 2);
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
    let n = *suno.generation.lock().unwrap();
    assert_eq!(v["refresh_token"], json!(format!("ref-{n}")));

    // The bar's quiet read reads Suno too, with no grant to ask for.
    seen.push_str(&rig.expect(0, &["credits", "read", "--if-granted", "--quiet"]));

    // Suno refuses to renew: tender forgets the sign-in and says how to get it back.
    *suno.renew.lock().unwrap() = false;
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
    v["expires_at"] = json!(chrono::Utc::now() - chrono::Duration::seconds(5));
    std::fs::write(&auth, v.to_string()).unwrap();
    let text = rig.expect(1, &["credits", "read", "suno"]);
    assert!(
        text.contains("log in again (tender credits login suno)"),
        "{text}"
    );
    assert!(!auth.exists());
    seen.push_str(&text);
    let text = rig.expect(0, &["credits"]);
    assert!(
        text.contains("8,860") && text.contains("not signed in"),
        "{text}"
    );

    assert!(!seen.contains("acc-") && !seen.contains("ref-"), "{seen}");
    seen.push_str(&rig.expect(0, &["credits", "logout", "suno"]));
    let text = rig.expect(2, &["credits", "login", "elevenlabs"]);
    assert!(text.contains("no [credits.elevenlabs]"), "{text}");
}

fn write_transcript_window(
    brain: &std::path::Path,
    session: &str,
    start: chrono::DateTime<chrono::Utc>,
    count: usize,
    reset_at: Option<chrono::DateTime<chrono::Utc>>,
) {
    let logs = brain.join(session).join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mut lines = String::new();
    for i in 0..count {
        let ts = (start + chrono::Duration::seconds(i as i64 * 5)).to_rfc3339();
        lines.push_str(&format!(
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{ts}\",\"tool_calls\":[{{\"name\":\"generate_image\"}}]}}\n\
             {{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Generated image is saved\"}}\n"
        ));
    }
    if let Some(r) = reset_at {
        let ts = (start + chrono::Duration::seconds(count as i64 * 5)).to_rfc3339();
        let r_str = r.to_rfc3339();
        lines.push_str(&format!(
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{ts}\",\"tool_calls\":[{{\"name\":\"generate_image\"}}]}}\n\
             {{\"type\":\"GENERIC\",\"status\":\"ERROR\",\"error\":\"429 Too Many Requests, reason QUOTA_EXHAUSTED, \\\"model\\\":\\\"gemini-3.1-flash-image\\\", \\\"quotaResetTimeStamp\\\":\\\"{r_str}\\\"\"}}\n"
        ));
    }
    std::fs::write(logs.join("transcript.jsonl"), lines).unwrap();
}

#[test]
fn learns_cap_from_complete_429_and_keeps_guard_closed_above_estimate() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    let brain = rig.path("brain");
    let now = chrono::Utc::now();

    // First complete 429 window (already ended): learns 125.
    let s1 = now - chrono::Duration::hours(15);
    write_transcript_window(&brain, "s1", s1, 125, Some(s1 + chrono::Duration::hours(5)));
    let st1: Value = serde_json::from_str(&rig.expect(0, &["status", "--json"])).unwrap();
    assert_eq!(st1["antigravity"]["estimated_cap"], json!(125));
    assert_eq!(st1["antigravity"]["cap_source"], json!("learned"));
    assert_eq!(st1["antigravity"]["cap_confirmed"], json!(true));
    assert_eq!(rig.state()["antigravity_learned"]["cap"], json!(125));

    // Newer complete 429 window (already ended): acclimates downward to 102.
    let s2 = now - chrono::Duration::hours(8);
    write_transcript_window(&brain, "s2", s2, 102, Some(s2 + chrono::Duration::hours(5)));
    let st2: Value = serde_json::from_str(&rig.expect(0, &["status", "--json"])).unwrap();
    assert_eq!(st2["antigravity"]["estimated_cap"], json!(102));
    assert_eq!(st2["antigravity"]["cap_confirmed"], json!(true));
    assert_eq!(rig.state()["antigravity_learned"]["cap"], json!(102));

    // Active window exceeding the learned cap with no 429 yet: guard MUST remain closed.
    let s3 = now - chrono::Duration::hours(2);
    write_transcript_window(&brain, "s3", s3, 115, None);
    let err = rig.expect(5, &["gen", "-p", "blocked", "-o", "b.png"]);
    assert!(err.contains("has not hit a 429 reset yet"), "{err}");
    let st3: Value = serde_json::from_str(&rig.expect(0, &["status", "--json"])).unwrap();
    assert_eq!(st3["antigravity"]["used"], json!(115));
    assert_eq!(st3["antigravity"]["estimated_cap"], json!(115));
    assert_eq!(st3["antigravity"]["cap_confirmed"], json!(false));
    assert_eq!(st3["antigravity"]["exceeded_estimate"], json!(true));
}

#[test]
fn cloud_credit_cli_and_monthly_sync_extend_budget_before_prepay() {
    use chrono::Datelike;

    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    rig.expect(0, &["deposit", "0.05"]);

    for bad in [
        &["cloud-credit", "bogus"][..],
        &["cloud-credit", "add", "0"],
        &["cloud-credit", "add", "5", "--months", "121"],
        &["cloud-credit", "clear", "extra"],
    ] {
        rig.expect(2, bad);
    }

    rig.expect(
        0,
        &[
            "cloud-credit",
            "add",
            "1.00",
            "--months",
            "6",
            "--note",
            "promo",
        ],
    );
    let listed: Value =
        serde_json::from_str(&rig.expect(0, &["cloud-credit", "list", "--json"])).unwrap();
    assert!(close(listed["remaining_usd"].as_f64().unwrap(), 1.0));
    assert_eq!(listed["grants"].as_array().unwrap().len(), 1);
    assert_eq!(listed["grants"][0]["source"], json!("manual"));
    assert_eq!(listed["grants"][0]["note"], json!("promo"));

    // Spend goes through Cloud credit first; Prepay remains untouched.
    rig.expect(0, &rig.gen_args("c1.png"));
    let st: Value = serde_json::from_str(&rig.expect(0, &["status", "--json"])).unwrap();
    let cc_spent = st["wallet"]["cloud_credit_spent_usd"].as_f64().unwrap();
    assert!(cc_spent > 0.0, "{st}");
    assert!(close(
        st["wallet"]["prepay_spent_usd"].as_f64().unwrap(),
        0.0
    ));
    assert!(close(
        st["wallet"]["prepay_remaining_usd"].as_f64().unwrap(),
        0.05
    ));

    // `set` changes active remaining balance without shifting historical spend to Prepay.
    rig.expect(0, &["cloud-credit", "set", "0.50", "--note", "synced"]);
    let st2: Value = serde_json::from_str(&rig.expect(0, &["status", "--json"])).unwrap();
    assert!(close(
        st2["wallet"]["cloud_credit_remaining_usd"]
            .as_f64()
            .unwrap(),
        0.50
    ));
    assert!(close(
        st2["wallet"]["prepay_spent_usd"].as_f64().unwrap(),
        0.0
    ));

    rig.expect(0, &["cloud-credit", "clear"]);
    let cleared: Value = serde_json::from_str(&rig.expect(0, &["cloud-credit", "--json"])).unwrap();
    assert!(close(cleared["remaining_usd"].as_f64().unwrap(), 0.0));
    assert!(cleared["grants"].as_array().unwrap().is_empty());

    // Scheduled monthly [cloud_credit] grant with `since` drops once and never duplicates.
    let today = chrono::Utc::now().date_naive();
    let cfg_dir = rig.path("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[cloud_credit]\nmonthly_usd = 40.0\nreset_day = {}\nreset_time = \"00:00\"\nreset_tz = \"utc\"\nsince = \"{}\"\n",
            today.day(),
            today.format("%Y-%m-%d"),
        ),
    )
    .unwrap();
    // Reset synced marker to test first sync with `since`.
    let state_path = rig.path("state/state.json");
    let mut sv: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    sv.as_object_mut()
        .unwrap()
        .remove("cloud_credit_synced_through");
    std::fs::write(&state_path, sv.to_string()).unwrap();

    let m1: Value =
        serde_json::from_str(&rig.expect(0, &["cloud-credit", "list", "--json"])).unwrap();
    assert!(close(m1["remaining_usd"].as_f64().unwrap(), 40.0));
    let m2: Value =
        serde_json::from_str(&rig.expect(0, &["cloud-credit", "list", "--json"])).unwrap();
    assert!(close(m2["remaining_usd"].as_f64().unwrap(), 40.0));
}

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_killed_call_is_logged_at_its_estimate() {
    let fake = Fake::start(|_| {
        std::thread::sleep(Duration::from_secs(20));
        None
    });
    let rig = Rig::new(&fake);
    let mut call = rig.spawn(&rig.gen_args("a.png"));
    wait_until("no request", || !fake.requests().is_empty());
    // A caller with another runtime directory still sees the call in flight.
    let out = rig
        .cmd(&["status", "--json"])
        .env("TENDER_RUNTIME_DIR", rig.path("run/other"))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(close(
        v["wallet"]["remaining_usd"].as_f64().unwrap(),
        99.959
    ));
    assert!(rig.rows().is_empty());
    call.kill().unwrap();
    call.wait().unwrap();
    for _ in 0..2 {
        rig.expect(0, &["status"]);
        assert_eq!(rig.rows().len(), 1);
    }
    let row = &rig.rows()[0];
    assert_eq!(row["estimated"], json!(true));
    assert!(row["error"].as_str().unwrap().contains("unknown"));
    assert!(close(rig.spent(), 0.041));
}

#[test]
fn a_depleted_balance_is_not_a_rate_limit() {
    let fake = Fake::start(|_| status(429, "Your prepayment credits are depleted."));
    let rig = Rig::new(&fake);
    rig.expect(1, &rig.gen_args("a.png"));
    assert!(rig.state()["exhausted_402_at"].is_string());
    rig.expect(5, &rig.gen_args("a.png"));
    assert_eq!(fake.requests().len(), 1);
}

#[test]
fn a_cancelled_batch_keeps_the_images_that_finished_first() {
    let fake = Fake::start(|r| match (r.method.as_str(), r.path.ends_with(":cancel")) {
        (_, true) => ok(json!({})),
        ("POST", _) => {
            let v: Value = serde_json::from_str(&r.body).unwrap();
            let name = v["batch"]["displayName"].as_str().unwrap();
            let id = name.split('-').next().unwrap();
            ok(
                json!({"name": format!("batches/{id}"), "metadata": {"state": "BATCH_STATE_PENDING"}}),
            )
        }
        _ if r.path.ends_with("empty") => ok(batch("empty", "BATCH_STATE_CANCELLED", &[])),
        _ => ok(batch("part", "BATCH_STATE_CANCELLED", &["a"])),
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a", "b"]);
    rig.submit(0, &["--name", "part"]);
    rig.manifest(&["c"]);
    rig.submit(0, &["--name", "empty"]);
    let text = rig.expect(0, &["batch", "cancel", "part", "empty"]);
    assert!(text.contains("tender batch collect part"), "{text}");
    assert_eq!(rig.records(), ["part.json"]);
    rig.expect(3, &["batch", "collect", "--all"]);
    assert!(rig.path("work/a.png").is_file());
    assert!(close(rig.spent(), BATCH_COST));
    assert!(rig.records().is_empty());
}

#[test]
fn a_finished_batch_the_api_forgets_is_still_paid_for() {
    let gone = Arc::new(Mutex::new(false));
    let g = gone.clone();
    let fake = Fake::start(move |r| match r.method.as_str() {
        "POST" => ok(json!({"name": "batches/b1", "metadata": {"state": "BATCH_STATE_PENDING"}})),
        _ if *g.lock().unwrap() => status(404, "not found"),
        _ => ok(batch("b1", "BATCH_STATE_SUCCEEDED", &["a"])),
    });
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    rig.submit(0, &[]);
    rig.expect(0, &["batch", "status", "b1"]);
    *gone.lock().unwrap() = true;
    // One 404 within its lifetime proves nothing.
    rig.age("b1", 3);
    rig.expect(1, &["batch", "collect", "b1"]);
    assert_eq!(rig.records(), ["b1.json"]);
    rig.age("b1", 60);
    let text = rig.expect(3, &["batch", "collect", "b1"]);
    assert!(text.contains("was logged"), "{text}");
    assert!(rig.records().is_empty());
    assert!(close(rig.spent(), 0.020));
}

#[test]
fn a_lock_during_an_upload_stops_the_batch() {
    let root: Arc<Mutex<String>> = Arc::default();
    let at = root.clone();
    let fake = Fake::start(move |r| {
        if r.path == "/upload/v1beta/files" {
            let url = format!("{}/session/1", at.lock().unwrap());
            return Some((200, String::new(), vec![("x-goog-upload-url", url)]));
        }
        std::thread::sleep(Duration::from_millis(1500));
        ok(json!({"file": {"name": "files/in1"}}))
    });
    *root.lock().unwrap() = fake.root.clone();
    let rig = Rig::new(&fake);
    rig.manifest(&["a"]);
    let submit = rig.spawn(&["batch", "submit", "m.jsonl", "--allow-paid", "--file-mode"]);
    wait_until("no upload", || fake.requests().len() == 2);
    rig.expect(0, &["lock"]);
    assert_eq!(submit.wait_with_output().unwrap().status.code(), Some(5));
    assert_eq!(fake.requests().len(), 2);
    assert!(rig.records().is_empty() && rig.rows().is_empty());
}

#[test]
fn a_missing_broker_does_not_lose_the_suno_reading() {
    let suno = FakeSuno::start();
    let mut rig = suno_rig(&suno);
    rig.key = false;
    sign_in(&rig);
    std::fs::write(
        rig.path("config/config.toml"),
        "[credits.suno]\ndownloads = 60\n[credits.meshy]\nallowance = 3000\n",
    )
    .unwrap();
    std::fs::remove_file(rig.path("state/credits.json")).unwrap();
    let broker = rig.path("bin/broker");
    std::fs::write(&broker, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&broker, std::fs::Permissions::from_mode(0o755)).unwrap();
    rig.expect(1, &["credits", "read", "--if-granted", "--quiet"]);
    let saved = std::fs::read_to_string(rig.path("state/credits.json")).unwrap();
    assert!(saved.contains("8860"), "{saved}");
}

#[test]
fn doctor_passes_without_the_optional_parts_and_hide_needs_no_drawer() {
    let fake = Fake::start(|_| ok(image_reply()));
    let mut rig = Rig::new(&fake);
    rig.key = false;
    let broker = rig.path("bin/broker");
    std::fs::write(&broker, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&broker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let text = rig.run(&["doctor", "--json"]);
    let v: Value = serde_json::from_slice(&text.stdout).unwrap();
    let failed: Vec<&Value> = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["level"] == json!("fail") && c["name"] != json!("board"))
        .collect();
    assert!(failed.is_empty(), "{failed:?}");
    rig.expect(0, &["hide"]);
}

#[test]
fn spend_summary_set_and_check_work_isolated() {
    let fake = Fake::start(|_| ok(image_reply()));
    let rig = Rig::new(&fake);
    std::fs::create_dir_all(rig.path("config")).unwrap();
    std::fs::write(
        rig.path("config/config.toml"),
        "[budget]\nmonthly_cap_usd = 50.0\nrenewal_warn_days = 30\nrenewal_urgent_days = 7\ntelegraph_alerts = false\n\n[subscriptions.linode]\ncategory = \"cloud\"\namount_usd = 12.0\ncadence = \"metered\"\npoller = \"linode\"\n\n[subscriptions.proton]\ncategory = \"security\"\namount_usd = 120.0\ncadence = \"annual\"\nrenew_date = \"2027-01-10\"\n",
    )
    .unwrap();
    let set_out = rig.expect(
        0,
        &[
            "spend", "set", "linode", "--usd", "55.25", "--note", "manual",
        ],
    );
    assert!(set_out.contains("$55.25"), "{set_out}");

    let raw = rig.expect(0, &["spend", "--json"]);
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert!((v["summary"]["monthly_total_usd"].as_f64().unwrap() - 65.25).abs() < 1e-6);

    let chk_raw = rig.expect(0, &["spend", "check", "--json"]);
    let chk: Value = serde_json::from_str(&chk_raw).unwrap();
    let alerts = chk["alerts"].as_array().unwrap();
    assert!(
        alerts
            .iter()
            .any(|a| a["id"].as_str().unwrap().starts_with("cap:total:")),
        "{alerts:?}"
    );
}
