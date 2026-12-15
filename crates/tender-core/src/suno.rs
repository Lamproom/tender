//! Suno's balance through its public OAuth sign-in. Suno has no API keys: `tender credits login
//! suno` registers tender as a client, the owner approves it once in a browser, and tender keeps
//! the token in its state directory (owner-only), refreshing it as it goes. A refresh token
//! changes on use, so it can't live in broker without a touch after every read.
//!
//! Only read scopes are asked for: tender can see the balance, never spend it.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

use crate::credits::{Reading, Source};
use crate::paths::Paths;
use crate::store::{FileLock, write_atomic_private};

const API_ROOT: &str = "https://api.suno.com";
const AUTH_ROOT: &str = "https://studio-api-prod.suno.com/api/v2/external/oauth";
/// Enough to read the balance and keep reading it; nothing that spends. Every `/v0` call,
/// `/v0/account/usage` included, needs `api:v0`; spending needs `credits:spend` on top, which
/// tender never asks for.
const SCOPE: &str = "api:v0 profile:read offline_access";
/// Refresh this long before the token runs out, so a read never races its expiry.
const REFRESH_EARLY_SECS: i64 = 120;
/// How long a sign-in waits for the owner to approve it in the browser.
pub const LOGIN_WAIT_SECS: u64 = 600;

/// RFC 3986 unreserved characters stay as they are; everything else is escaped.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn enc(s: &str) -> String {
    utf8_percent_encode(s, QUERY).to_string()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Where Suno lives. `TENDER_SUNO_ROOT=http://127.0.0.1:<port>` points both the API and the
/// sign-in at one loopback test server (sign-in under `/oauth`).
#[derive(Debug, Clone)]
pub struct Endpoints {
    api: String,
    auth: String,
    https_only: bool,
}

impl Endpoints {
    pub fn from_env() -> Result<Self> {
        match std::env::var("TENDER_SUNO_ROOT") {
            Ok(root) if !root.is_empty() => {
                let port_ok = root
                    .strip_prefix("http://127.0.0.1:")
                    .is_some_and(|p| p.parse::<u16>().is_ok());
                if !port_ok {
                    bail!("TENDER_SUNO_ROOT must be http://127.0.0.1:<port>");
                }
                Ok(Self {
                    api: root.clone(),
                    auth: format!("{root}/oauth"),
                    https_only: false,
                })
            }
            _ => Ok(Self {
                api: API_ROOT.into(),
                auth: AUTH_ROOT.into(),
                https_only: true,
            }),
        }
    }

    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .https_only(self.https_only)
            .http_status_as_error(false)
            // A redirect must never carry the token to another host.
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .build()
            .into()
    }
}

/// Tender's sign-in, as saved in `suno-auth.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    pub client_id: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub signed_in_at: DateTime<Utc>,
}

impl Token {
    fn load(path: &Path) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(s) => serde_json::from_str(&s)
                .map(Some)
                .with_context(|| format!("{} is damaged", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_atomic_private(path, serde_json::to_string_pretty(self)?.as_bytes())
    }

    /// Take a token answer, keeping the refresh token when the answer leaves it out.
    fn absorb(&mut self, v: &Value, now: DateTime<Utc>) -> Result<()> {
        self.access_token = v["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .context("Suno's token answer has no access_token")?
            .to_string();
        if let Some(r) = v["refresh_token"].as_str().filter(|t| !t.is_empty()) {
            self.refresh_token = Some(r.to_string());
        }
        self.expires_at = v["expires_in"].as_i64().map(|s| now + Duration::seconds(s));
        if let Some(s) = v["scope"].as_str() {
            self.scope = Some(s.to_string());
        }
        Ok(())
    }

    /// Strip both tokens out of text that is about to be printed.
    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for t in [Some(&self.access_token), self.refresh_token.as_ref()]
            .into_iter()
            .flatten()
        {
            if !t.is_empty() {
                out = out.replace(t.as_str(), "[token]");
            }
        }
        out
    }
}

/// Whether tender holds a Suno sign-in. A damaged file counts as signed in, so the read says
/// what is wrong with it instead of asking to log in again.
pub fn signed_in(paths: &Paths) -> bool {
    paths.suno_auth_file().exists()
}

fn random_b64(bytes: usize) -> Result<String> {
    use ring::rand::SecureRandom;
    let mut buf = vec![0u8; bytes];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("the system has no random numbers to give"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ))
}

/// One HTTP exchange: status and the body as JSON (or the text, when it is not JSON).
fn exchange(
    req: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<(u16, Result<Value, String>)> {
    let mut resp = req.map_err(|e| anyhow!("{what}: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow!("{what}: reading the answer: {e}"))?;
    Ok((status, serde_json::from_str(&body).map_err(|_| body)))
}

fn short(body: &Result<Value, String>) -> String {
    let text = match body {
        Ok(v) => v.to_string(),
        Err(s) => s.clone(),
    };
    text.chars().take(200).collect()
}

/// What `suno-login.json` says about a sign-in waiting in another process.
#[derive(Serialize, Deserialize)]
struct Pending {
    url: String,
    pid: u32,
    started: DateTime<Utc>,
}

/// A sign-in still waiting for the owner to approve it.
pub struct Waiting {
    /// Its approval page.
    pub url: String,
    /// When it stops waiting.
    pub until: DateTime<Utc>,
}

/// The sign-in still waiting for the owner, if one is.
pub fn pending_login(paths: &Paths) -> Option<Waiting> {
    let raw = std::fs::read_to_string(paths.suno_login_file()).ok()?;
    let p: Pending = serde_json::from_str(&raw).ok()?;
    let fresh = Utc::now() - p.started < Duration::seconds(LOGIN_WAIT_SECS as i64 + 30);
    // A crash leaves the file behind; a process that is gone isn't waiting.
    #[cfg(target_os = "linux")]
    let alive = Path::new(&format!("/proc/{}", p.pid)).exists();
    #[cfg(not(target_os = "linux"))]
    let alive = true;
    (fresh && alive).then(|| Waiting {
        url: p.url,
        until: p.started + Duration::seconds(LOGIN_WAIT_SECS as i64),
    })
}

/// Removes `suno-login.json` when the sign-in it describes stops waiting.
pub struct PendingMark(std::path::PathBuf);

impl Drop for PendingMark {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A sign-in waiting for the owner to approve it in a browser.
pub struct Login {
    pub url: String,
    listener: TcpListener,
    redirect: String,
    client_id: String,
    verifier: String,
    state: String,
}

impl Login {
    /// Listen on a loopback port, register tender with Suno for it, and build the page to open.
    pub fn start(ep: &Endpoints) -> Result<Self> {
        let listener =
            TcpListener::bind("127.0.0.1:0").context("listening on loopback for the sign-in")?;
        let port = listener.local_addr()?.port();
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let reg = json!({
            "client_name": "tender",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "scope": SCOPE,
        });
        let url = format!("{}/register/", ep.auth);
        let (status, body) = exchange(
            ep.agent()
                .post(&url)
                .header("content-type", "application/json")
                .send(reg.to_string()),
            "registering tender with Suno",
        )?;
        let client_id = match (&body, status) {
            (Ok(v), 200..=299) => v["client_id"]
                .as_str()
                .context("Suno registered tender but sent no client_id")?
                .to_string(),
            _ => bail!(
                "registering tender with Suno: HTTP {status}: {}",
                short(&body)
            ),
        };
        let verifier = random_b64(32)?;
        let state = random_b64(16)?;
        let url = format!(
            "{}/authorize/?{}",
            ep.auth,
            form(&[
                ("response_type", "code"),
                ("client_id", &client_id),
                ("redirect_uri", &redirect),
                ("scope", SCOPE),
                ("state", &state),
                ("code_challenge", &challenge(&verifier)),
                ("code_challenge_method", "S256"),
                ("resource", &ep.api),
            ])
        );
        Ok(Self {
            url,
            listener,
            redirect,
            client_id,
            verifier,
            state,
        })
    }

    /// Tell the drawer this sign-in is waiting, until the returned mark is dropped.
    pub fn announce(&self, paths: &Paths) -> Result<PendingMark> {
        let path = paths.suno_login_file();
        let p = Pending {
            url: self.url.clone(),
            pid: std::process::id(),
            started: Utc::now(),
        };
        write_atomic_private(&path, serde_json::to_string(&p)?.as_bytes())?;
        Ok(PendingMark(path))
    }

    /// Wait for the browser to come back, trade the code for a token, and save it.
    pub fn finish(self, paths: &Paths, ep: &Endpoints, wait: std::time::Duration) -> Result<()> {
        let code = self.wait_for_code(wait)?;
        let now = Utc::now();
        let url = format!("{}/token/", ep.auth);
        let (status, body) = exchange(
            ep.agent()
                .post(&url)
                .header("content-type", "application/x-www-form-urlencoded")
                .send(form(&[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &self.redirect),
                    ("client_id", &self.client_id),
                    ("code_verifier", &self.verifier),
                    ("resource", &ep.api),
                ])),
            "finishing the Suno sign-in",
        )?;
        let v = match body {
            Ok(v) if (200..300).contains(&status) => v,
            other => bail!(
                "finishing the Suno sign-in: HTTP {status}: {}",
                short(&other)
            ),
        };
        let mut token = Token {
            client_id: self.client_id.clone(),
            access_token: String::new(),
            refresh_token: None,
            expires_at: None,
            scope: None,
            signed_in_at: now,
        };
        token.absorb(&v, now)?;
        let _lock = FileLock::exclusive(&paths.suno_auth_lock())?;
        token.save(&paths.suno_auth_file())
    }

    fn wait_for_code(&self, wait: std::time::Duration) -> Result<String> {
        let deadline = std::time::Instant::now() + wait;
        self.listener.set_nonblocking(true)?;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(answer) = self.callback(stream)? {
                        return answer;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        bail!(
                            "nobody approved the Suno sign-in within {} minutes",
                            wait.as_secs() / 60
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
                Err(e) => return Err(e).context("waiting for the Suno sign-in"),
            }
        }
    }

    /// Answer one browser request. `None` means it wasn't the sign-in coming back (a favicon,
    /// a stale tab), so keep waiting.
    fn callback(&self, stream: TcpStream) -> Result<Option<Result<String>>> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            return Ok(None);
        }
        let target = line.split_whitespace().nth(1).unwrap_or_default();
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let params: Vec<(String, String)> = query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| {
                let d = |s: &str| {
                    percent_decode_str(&s.replace('+', " "))
                        .decode_utf8_lossy()
                        .into_owned()
                };
                (d(k), d(v))
            })
            .collect();
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        if path != "/callback" || get("state") != Some(self.state.as_str()) {
            respond(&stream, 404, "Not the sign-in tender is waiting for.");
            return Ok(None);
        }
        if let Some(err) = get("error") {
            respond(
                &stream,
                200,
                "Tender was not signed in to Suno. You can close this tab.",
            );
            return Ok(Some(Err(anyhow!("Suno sign-in was not approved ({err})"))));
        }
        match get("code") {
            Some(code) => {
                respond(
                    &stream,
                    200,
                    "Tender is signed in to Suno and can read your balance. You can close this tab.",
                );
                Ok(Some(Ok(code.to_string())))
            }
            None => {
                respond(&stream, 400, "Suno sent no code.");
                Ok(Some(Err(anyhow!("Suno came back without a sign-in code"))))
            }
        }
    }
}

fn respond(mut stream: &TcpStream, status: u16, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>tender</title>\
         <body style=\"font:15px system-ui;margin:3em;background:#2e3440;color:#eceff4\">\
         <p>{text}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The sign-in is gone or no longer good: say how to get it back.
fn signed_out(paths: &Paths, why: &str) -> anyhow::Error {
    let _ = std::fs::remove_file(paths.suno_auth_file());
    anyhow!("Suno {why}: log in again (tender credits login suno)")
}

fn refresh(paths: &Paths, ep: &Endpoints, token: &mut Token, now: DateTime<Utc>) -> Result<()> {
    let Some(rt) = token.refresh_token.clone() else {
        return Err(signed_out(paths, "sign-in expired and can't be renewed"));
    };
    let url = format!("{}/token/", ep.auth);
    let (status, body) = exchange(
        ep.agent()
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded")
            .send(form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &rt),
                ("client_id", &token.client_id),
                ("resource", &ep.api),
            ])),
        "renewing the Suno sign-in",
    )?;
    match body {
        Ok(v) if (200..300).contains(&status) => {
            token.absorb(&v, now)?;
            // Saved before anything else: the old refresh token may already be spent.
            token.save(&paths.suno_auth_file())
        }
        Ok(v) if status == 400 || status == 401 => {
            let why = v["error"].as_str().unwrap_or("refused");
            Err(signed_out(
                paths,
                &format!("refused to renew the sign-in ({why})"),
            ))
        }
        other => bail!(
            "renewing the Suno sign-in: HTTP {status}: {}",
            token.scrub(&short(&other))
        ),
    }
}

/// Read the balance, renewing the sign-in first when it is about to run out.
pub fn read(paths: &Paths, ep: &Endpoints, now: DateTime<Utc>) -> Result<Reading> {
    let _lock = FileLock::exclusive(&paths.suno_auth_lock())?;
    let mut token = Token::load(&paths.suno_auth_file())?
        .context("not signed in to Suno: run `tender credits login suno`")?;
    let mut renewed = false;
    if token
        .expires_at
        .is_some_and(|t| t - Duration::seconds(REFRESH_EARLY_SECS) <= now)
    {
        refresh(paths, ep, &mut token, now)?;
        renewed = true;
    }
    let url = format!("{}/v0/account/usage", ep.api);
    loop {
        let (status, body) = exchange(
            ep.agent()
                .get(&url)
                .header("authorization", &format!("Bearer {}", token.access_token))
                .call(),
            "reading the Suno balance",
        )?;
        match body {
            Ok(v) if (200..300).contains(&status) => return parse_usage(&v, now),
            _ if status == 401 && !renewed => {
                refresh(paths, ep, &mut token, now)?;
                renewed = true;
            }
            other if status == 401 => {
                return Err(signed_out(
                    paths,
                    &format!(
                        "no longer accepts the sign-in ({})",
                        token.scrub(&short(&other))
                    ),
                ));
            }
            other => bail!(
                "reading the Suno balance: HTTP {status}: {}",
                token.scrub(&short(&other))
            ),
        }
    }
}

/// Forget the sign-in, and ask Suno to drop it too (best effort).
pub fn logout(paths: &Paths, ep: &Endpoints) -> Result<bool> {
    let _lock = FileLock::exclusive(&paths.suno_auth_lock())?;
    let path = paths.suno_auth_file();
    let token = Token::load(&path).unwrap_or(None);
    if let Some(t) = &token {
        let url = format!("{}/revoke_token/", ep.auth);
        for tok in [t.refresh_token.as_deref(), Some(t.access_token.as_str())]
            .into_iter()
            .flatten()
        {
            let _ = ep
                .agent()
                .post(&url)
                .header("content-type", "application/x-www-form-urlencoded")
                .send(form(&[("token", tok), ("client_id", &t.client_id)]));
        }
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(token.is_some()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// `GET /v0/account/usage`, bare or wrapped in `suno_account` as the MCP tool shows it.
pub fn parse_usage(v: &Value, now: DateTime<Utc>) -> Result<Reading> {
    let a = v.get("suno_account").unwrap_or(v);
    let left = a["credits_remaining"]
        .as_u64()
        .context("Suno: no credits_remaining")?;
    // A yearly plan renews once a year but refills monthly, so only a monthly renewal is the
    // next refill.
    let monthly = a["plan"]["period"].as_str() == Some("month");
    let next_reset = a["renews_on"]
        .as_str()
        .filter(|_| monthly)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc));
    Ok(Reading {
        at: now,
        source: Source::Live,
        left,
        limit: a["monthly_limit"].as_u64(),
        dl_left: a["download_credits_remaining"].as_u64(),
        dl_limit: None,
        next_reset,
        plan: a["plan"]["name"].as_str().map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_parses_bare_or_wrapped() {
        let now = Utc::now();
        let inner = json!({
            "credits_remaining": 8860, "download_credits_remaining": 10,
            "monthly_limit": 10000, "monthly_usage": 1190,
            "plan": {"name": "Premier Plan", "period": "year"},
            "renews_on": "2027-11-13T14:40:52Z"
        });
        for v in [inner.clone(), json!({ "suno_account": inner })] {
            let r = parse_usage(&v, now).unwrap();
            assert_eq!(r.left, 8860);
            assert_eq!(r.limit, Some(10000));
            assert_eq!(r.dl_left, Some(10));
            assert_eq!(r.plan.as_deref(), Some("Premier Plan"));
            assert_eq!(r.source, Source::Live);
            assert_eq!(r.next_reset, None, "a yearly renewal is not the refill");
        }
        let monthly = json!({"credits_remaining": 5, "plan": {"period": "month"},
            "renews_on": "2027-01-13T14:40:52Z"});
        assert!(parse_usage(&monthly, now).unwrap().next_reset.is_some());
        assert!(parse_usage(&json!({}), now).is_err());
    }

    #[test]
    fn pkce_challenge_matches_rfc_7636() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn forms_escape_everything_but_unreserved() {
        assert_eq!(
            form(&[("redirect_uri", "http://127.0.0.1:5/cb"), ("s", "a b~")]),
            "redirect_uri=http%3A%2F%2F127.0.0.1%3A5%2Fcb&s=a%20b~"
        );
    }

    #[test]
    fn printed_text_never_carries_a_token() {
        let t = Token {
            client_id: "c".into(),
            access_token: "acc-123".into(),
            refresh_token: Some("ref-456".into()),
            expires_at: None,
            scope: None,
            signed_in_at: Utc::now(),
        };
        assert_eq!(t.scrub("x acc-123 y ref-456"), "x [token] y [token]");
    }
}
