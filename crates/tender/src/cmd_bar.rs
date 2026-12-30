//! The Waybar module and the drawer toggle.

use anyhow::Result;
use chrono::Utc;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tender_core::batch::job::archive_finished;
use tender_core::config::Config;
use tender_core::lamp::Lamp;
use tender_core::paths::Paths;
use tender_core::snapshot::{Snapshot, SnapshotCache};

use crate::args::none;

/// Whether whatever read our output has gone away. Waybar dying must not leave a poller behind.
#[cfg(unix)]
fn reader_gone() -> bool {
    let mut fd = libc::pollfd {
        fd: 1,
        events: 0,
        revents: 0,
    };
    // SAFETY: `fd` is one valid pollfd for the duration of the call.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
}

#[cfg(not(unix))]
fn reader_gone() -> bool {
    false
}

fn build(cache: &mut SnapshotCache, paths: &Paths) -> (Lamp, Option<(Config, Snapshot)>) {
    let now = Utc::now();
    match cache.load(paths, now) {
        Ok((cfg, snap)) => (Lamp::build(&snap, &cfg, now), Some((cfg, snap))),
        Err(e) => (Lamp::error(&e), None),
    }
}

fn emit(out: &mut impl Write, last_line: &mut String, lamp: Lamp) -> bool {
    let line = lamp.with_pango_tooltip().to_json_line();
    if line != *last_line {
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            return false;
        }
        *last_line = line;
    }
    true
}

#[cfg(target_os = "linux")]
const TRANSCRIPT_SETTLE: Duration = Duration::from_millis(250);

#[cfg(target_os = "linux")]
mod watch {
    use chrono::{DateTime, Timelike, Utc};
    use std::collections::{HashMap, HashSet};
    use std::ffi::{CString, OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use tender_core::config::Config;
    use tender_core::paths::Paths;
    use tender_core::snapshot::Snapshot;

    const MASK: u32 = libc::IN_CLOSE_WRITE
        | libc::IN_MODIFY
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;

    const MAX_LOG_DIR_WATCHES: usize = 128;
    const TRANSCRIPT_CAP: Duration = Duration::from_secs(30);
    const CHILD_REAP_CAP: Duration = Duration::from_secs(5);
    const MIN_SLEEP: Duration = Duration::from_millis(50);

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Rule {
        File { name: OsString, retarget: bool },
        TranscriptFile,
        BatchesDir,
        ActiveDir,
        BrainDir,
        Ancestor { child: OsString, is_brain: bool },
    }

    #[derive(Default)]
    pub struct Events {
        pub state_changed: bool,
        pub transcript_changed: bool,
        pub watches_dirty: bool,
        pub force_sweep: bool,
        pub new_sessions: Vec<PathBuf>,
    }

    impl Events {
        /// Only an agent writing its transcript, which happens many times a second.
        pub fn only_transcript(&self) -> bool {
            self.transcript_changed
                && !self.state_changed
                && !self.force_sweep
                && self.new_sessions.is_empty()
        }

        pub fn needs_rebuild(&self) -> bool {
            self.state_changed
                || self.transcript_changed
                || self.force_sweep
                || !self.new_sessions.is_empty()
        }
    }

    struct Entry {
        dir: PathBuf,
        rules: Vec<Rule>,
    }

    pub struct Inotify {
        fd: libc::c_int,
        by_wd: HashMap<libc::c_int, Entry>,
        by_dir: HashMap<PathBuf, libc::c_int>,
    }

    impl Drop for Inotify {
        fn drop(&mut self) {
            // SAFETY: `self.fd` is owned exclusively by this struct and closed once.
            unsafe {
                libc::close(self.fd);
            }
        }
    }

    fn nearest_existing_dir(target: &Path) -> (PathBuf, Option<OsString>) {
        if target.is_dir() {
            return (target.to_path_buf(), None);
        }
        let mut child = target.file_name().map(ToOwned::to_owned);
        let mut cur = target.parent();
        while let Some(p) = cur {
            if p.as_os_str().is_empty() {
                break;
            }
            if p.is_dir() {
                return (p.to_path_buf(), child);
            }
            child = p.file_name().map(ToOwned::to_owned);
            cur = p.parent();
        }
        (PathBuf::from("/"), child)
    }

    fn push_rule(desired: &mut HashMap<PathBuf, Vec<Rule>>, dir: PathBuf, rule: Rule) {
        let rules = desired.entry(dir).or_default();
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }

    fn add_file_watch(desired: &mut HashMap<PathBuf, Vec<Rule>>, file: &Path, retarget: bool) {
        let (Some(parent), Some(name)) = (file.parent(), file.file_name()) else {
            return;
        };
        let (dir, missing) = nearest_existing_dir(parent);
        match missing {
            None => push_rule(
                desired,
                dir,
                Rule::File {
                    name: name.to_owned(),
                    retarget,
                },
            ),
            Some(child) => push_rule(
                desired,
                dir,
                Rule::Ancestor {
                    child,
                    is_brain: false,
                },
            ),
        }
    }

    fn add_dir_watch(desired: &mut HashMap<PathBuf, Vec<Rule>>, target: &Path, rule: Rule) {
        let is_brain = matches!(rule, Rule::BrainDir);
        let (dir, missing) = nearest_existing_dir(target);
        match missing {
            None => push_rule(desired, dir, rule),
            Some(child) => push_rule(desired, dir, Rule::Ancestor { child, is_brain }),
        }
    }

    impl Inotify {
        pub fn new() -> Option<Self> {
            // SAFETY: pure syscall returning a new fd or -1.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if fd < 0 {
                return None;
            }
            Some(Self {
                fd,
                by_wd: HashMap::new(),
                by_dir: HashMap::new(),
            })
        }

        pub fn sync(&mut self, paths: &Paths, brain_dirs: &[PathBuf], log_dirs: &[PathBuf]) {
            let mut desired: HashMap<PathBuf, Vec<Rule>> = HashMap::new();
            for file in [
                paths.state_file(),
                paths.ledger_file(),
                paths.credits_file(),
                paths.credits_ledger_file(),
                paths.spend_file(),
                paths.suno_auth_file(),
                paths.suno_login_file(),
            ] {
                add_file_watch(&mut desired, &file, false);
            }
            let cfg_path = paths.config_file();
            let cfg_target = std::fs::canonicalize(&cfg_path)
                .ok()
                .filter(|target| target != &cfg_path);
            add_file_watch(&mut desired, &cfg_path, true);
            if let Some(target) = cfg_target {
                add_file_watch(&mut desired, &target, true);
            }
            add_dir_watch(&mut desired, &paths.batches_dir(), Rule::BatchesDir);
            add_dir_watch(&mut desired, &paths.active_dir(), Rule::ActiveDir);
            for brain in brain_dirs {
                add_dir_watch(&mut desired, brain, Rule::BrainDir);
            }
            for log_dir in log_dirs.iter().take(MAX_LOG_DIR_WATCHES) {
                if log_dir.is_dir() {
                    push_rule(&mut desired, log_dir.clone(), Rule::TranscriptFile);
                }
            }

            let stale_dirs: Vec<PathBuf> = self
                .by_dir
                .keys()
                .filter(|d| !desired.contains_key(*d))
                .cloned()
                .collect();
            for dir in stale_dirs {
                if let Some(wd) = self.by_dir.remove(&dir) {
                    self.by_wd.remove(&wd);
                    // SAFETY: `self.fd` is valid and `wd` came from `inotify_add_watch`.
                    unsafe {
                        libc::inotify_rm_watch(self.fd, wd);
                    }
                }
            }

            for (dir, rules) in desired {
                if let Some(&wd) = self.by_dir.get(&dir) {
                    if let Some(entry) = self.by_wd.get_mut(&wd) {
                        entry.rules = rules;
                    }
                    continue;
                }
                let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
                    continue;
                };
                // SAFETY: `self.fd` is valid and `cpath` is NUL-terminated.
                let wd = unsafe { libc::inotify_add_watch(self.fd, cpath.as_ptr(), MASK) };
                if wd >= 0 {
                    // Kernel may reuse an existing wd if two paths alias the same inode.
                    if let Some(prev) = self.by_wd.remove(&wd)
                        && prev.dir != dir
                    {
                        self.by_dir.remove(&prev.dir);
                        let mut merged = prev.rules;
                        for r in rules {
                            if !merged.contains(&r) {
                                merged.push(r);
                            }
                        }
                        self.by_dir.insert(dir.clone(), wd);
                        self.by_wd.insert(wd, Entry { dir, rules: merged });
                    } else {
                        self.by_dir.insert(dir.clone(), wd);
                        self.by_wd.insert(wd, Entry { dir, rules });
                    }
                }
            }
        }

        pub fn drain(&mut self) -> Events {
            let mut ev = Events::default();
            let mut seen_sessions = HashSet::new();
            let mut buf = [0u8; 8192];
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            loop {
                // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
                let n = unsafe {
                    libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                };
                if n <= 0 {
                    break;
                }
                let n = n as usize;
                let mut pos = 0usize;
                while pos + hdr_size <= n {
                    // SAFETY: bounds checked above; `read_unaligned` avoids alignment UB.
                    let raw = unsafe {
                        std::ptr::read_unaligned(
                            buf.as_ptr().add(pos).cast::<libc::inotify_event>(),
                        )
                    };
                    let name_len = raw.len as usize;
                    let step = hdr_size.saturating_add(name_len);
                    if pos + step > n {
                        break;
                    }
                    let name = if name_len > 0 {
                        let slice = &buf[pos + hdr_size..pos + step];
                        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                        Some(OsStr::from_bytes(&slice[..end]))
                    } else {
                        None
                    };
                    pos += step;

                    if raw.mask & libc::IN_Q_OVERFLOW != 0 {
                        ev.state_changed = true;
                        ev.watches_dirty = true;
                        ev.force_sweep = true;
                        continue;
                    }
                    if raw.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)
                        != 0
                    {
                        // Ignore IN_IGNORED emitted for watches we already removed during sync().
                        if raw.mask & libc::IN_IGNORED != 0 && !self.by_wd.contains_key(&raw.wd) {
                            continue;
                        }
                        ev.watches_dirty = true;
                        ev.state_changed = true;
                        if let Some(entry) = self.by_wd.get(&raw.wd)
                            && entry
                                .rules
                                .iter()
                                .any(|r| matches!(r, Rule::BrainDir | Rule::TranscriptFile))
                        {
                            ev.force_sweep = true;
                        }
                        if let Some(removed) = self.by_wd.remove(&raw.wd) {
                            self.by_dir.remove(&removed.dir);
                            if raw.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF) == 0 {
                                // Moving a directory keeps the watch on the moved inode;
                                // drop it so sync() re-arms the recreated path.
                                // SAFETY: self.fd is an open inotify descriptor.
                                unsafe {
                                    libc::inotify_rm_watch(self.fd, raw.wd);
                                }
                            }
                        }
                        continue;
                    }
                    let Some(entry) = self.by_wd.get(&raw.wd) else {
                        continue;
                    };
                    let Some(name) = name else {
                        continue;
                    };
                    let hidden = name.as_bytes().starts_with(b".");
                    for rule in &entry.rules {
                        match rule {
                            Rule::File {
                                name: target,
                                retarget,
                            } => {
                                if name == target.as_os_str() {
                                    ev.state_changed = true;
                                    if *retarget {
                                        ev.watches_dirty = true;
                                    }
                                }
                            }
                            Rule::TranscriptFile => {
                                if name == OsStr::new("transcript.jsonl") {
                                    ev.transcript_changed = true;
                                }
                            }
                            Rule::BatchesDir | Rule::ActiveDir => {
                                if !hidden
                                    && Path::new(name).extension() == Some(OsStr::new("json"))
                                {
                                    ev.state_changed = true;
                                }
                            }
                            Rule::BrainDir => {
                                if !hidden && raw.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                                {
                                    let session = entry.dir.join(name);
                                    if seen_sessions.insert(session.clone()) {
                                        ev.new_sessions.push(session);
                                    }
                                }
                            }
                            Rule::Ancestor { child, is_brain } => {
                                if name == child.as_os_str()
                                    && raw.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                                {
                                    ev.watches_dirty = true;
                                    ev.state_changed = true;
                                    if *is_brain {
                                        ev.force_sweep = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ev
        }

        /// Wait until stdout closes, an inotify event arrives, or `timeout` elapses.
        /// Returns `Some(true)` if stdout closed, `Some(false)` if inotify is readable, `None` on timeout/EINTR.
        pub fn wait(&self, timeout: Duration) -> Option<bool> {
            let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            let mut fds = [
                libc::pollfd {
                    fd: libc::STDOUT_FILENO,
                    events: 0,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid 2-element pollfd array for the duration of the call.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
            if n <= 0 {
                return None;
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Some(true);
            }
            if fds[1].revents & libc::POLLIN != 0 {
                return Some(false);
            }
            None
        }
    }

    pub fn next_deadline(
        last: Option<&(Config, Snapshot)>,
        reader_due: Option<Duration>,
        has_child: bool,
        now: DateTime<Utc>,
        last_check: Instant,
    ) -> Duration {
        let mut wait = TRANSCRIPT_CAP.saturating_sub(last_check.elapsed());
        if has_child {
            wait = wait.min(CHILD_REAP_CAP);
        }
        if let Some(d) = reader_due {
            wait = wait.min(d);
        }
        if let Some((cfg, snap)) = last {
            let next_minute = || {
                let secs = (60 - i64::from(now.second())).max(1) as u64;
                let nanos = u64::from(now.nanosecond());
                Duration::from_secs(secs)
                    .saturating_sub(Duration::from_nanos(nanos))
                    .saturating_add(Duration::from_millis(50))
            };
            let has_agy_countdown = snap.agy.reset_at.is_some();
            let has_api_hold = snap.state.last_api_call_at.is_some_and(|last_at| {
                let elapsed = (now - last_at).num_seconds();
                elapsed >= 0 && elapsed < cfg.api_active_hold_secs as i64
            });
            let has_credit_countdown = snap.credits.iter().any(|v| {
                cfg.watches(&v.key)
                    && v.next_reset
                        .is_some_and(|r| r > now && (r - now).num_seconds() <= 3600)
            });
            if has_agy_countdown || has_api_hold || has_credit_countdown {
                wait = wait.min(next_minute());
            }
            if let Some(r) = snap.agy.reset_at
                && r > now
                && let Ok(d) = (r - now).to_std()
            {
                wait = wait.min(d.saturating_add(Duration::from_millis(50)));
            }
            if has_api_hold && let Some(last_at) = snap.state.last_api_call_at {
                let end = last_at + chrono::Duration::seconds(cfg.api_active_hold_secs as i64);
                if end > now
                    && let Ok(d) = (end - now).to_std()
                {
                    wait = wait.min(d.saturating_add(Duration::from_millis(50)));
                }
            }
        }
        wait.max(MIN_SLEEP)
    }
}

pub fn bar(rest: &[String]) -> Result<i32> {
    none("bar", rest)?;
    let paths = Paths::from_env();
    let mut reader = CreditReader::default();
    let mut spend_reader = SpendReader::default();
    let mut out = std::io::stdout().lock();
    let mut cache = SnapshotCache::new();
    archive_finished(&paths.batches_dir());
    let mut last_line = String::new();

    #[cfg(target_os = "linux")]
    if let Some(mut inotify) = watch::Inotify::new() {
        let mut last_state: Option<(Config, Snapshot)>;
        let mut last_check: Instant;
        let mut synced_once = false;
        let mut synced_brains: Vec<PathBuf> = Vec::new();
        let mut synced_logs: Vec<PathBuf> = Vec::new();

        loop {
            if reader_gone() {
                break;
            }
            let (lamp, loaded) = build(&mut cache, &paths);
            last_check = Instant::now();
            if let Some((cfg, snap)) = loaded {
                reader.tick(&cfg);
                spend_reader.tick(&cfg, &snap);
                if !snap.spend.alerts.is_empty() {
                    let _ = tender_core::spend::dispatch_alerts(
                        &paths,
                        &cfg,
                        &snap.spend.alerts,
                        Utc::now(),
                    );
                }
                let brains = cache.brain_dirs(&paths, &cfg.antigravity_brain_dirs);
                let logs = cache.active_transcript_log_dirs(128);
                if !synced_once || brains != synced_brains || logs != synced_logs {
                    inotify.sync(&paths, &brains, &logs);
                    synced_once = true;
                    synced_brains = brains;
                    synced_logs = logs;
                }
                last_state = Some((cfg, snap));
            } else {
                reader.reap();
                spend_reader.reap();
                let brains = cache.brain_dirs(&paths, &[]);
                let logs = cache.active_transcript_log_dirs(128);
                if !synced_once || brains != synced_brains || logs != synced_logs {
                    inotify.sync(&paths, &brains, &logs);
                    synced_once = true;
                    synced_brains = brains;
                    synced_logs = logs;
                }
                last_state = None;
            }
            if !emit(&mut out, &mut last_line, lamp) {
                break;
            }

            // Set by a transcript write: the rebuild waits for the rest of the burst.
            let mut settle: Option<Instant> = None;
            loop {
                let due = last_state
                    .as_ref()
                    .and_then(|(cfg, _)| reader.time_until_due(cfg));
                let spend_due = last_state
                    .as_ref()
                    .and_then(|(cfg, snap)| spend_reader.time_until_due(cfg, snap));
                let min_due = match (due, spend_due) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let wait = watch::next_deadline(
                    last_state.as_ref(),
                    min_due,
                    reader.has_child() || spend_reader.has_child(),
                    Utc::now(),
                    last_check,
                );
                let wait = settle.map_or(wait, |at| {
                    wait.min(at.saturating_duration_since(Instant::now()))
                });
                if settle.is_some_and(|at| Instant::now() >= at) {
                    break;
                }
                match inotify.wait(wait) {
                    Some(true) => return Ok(0),
                    Some(false) => {
                        let ev = inotify.drain();
                        for session in &ev.new_sessions {
                            cache.note_session_dir(session.clone());
                        }
                        if ev.force_sweep {
                            cache.force_transcript_sweep();
                        }
                        if ev.watches_dirty {
                            let extra = last_state
                                .as_ref()
                                .map(|(cfg, _)| cfg.antigravity_brain_dirs.as_slice())
                                .unwrap_or(&[]);
                            let brains = cache.brain_dirs(&paths, extra);
                            let logs = cache.active_transcript_log_dirs(128);
                            inotify.sync(&paths, &brains, &logs);
                            synced_brains = brains;
                            synced_logs = logs;
                        }
                        if ev.only_transcript() {
                            settle.get_or_insert_with(|| Instant::now() + TRANSCRIPT_SETTLE);
                        } else if ev.needs_rebuild() {
                            break;
                        }
                    }
                    None => {
                        if last_check.elapsed() >= wait {
                            break;
                        }
                    }
                }
            }
        }
        return Ok(0);
    }

    // Relaxed fallback for non-Linux targets (or if inotify cannot be initialized).
    while !reader_gone() {
        let (lamp, loaded) = build(&mut cache, &paths);
        if let Some((cfg, snap)) = loaded {
            reader.tick(&cfg);
            spend_reader.tick(&cfg, &snap);
            if !snap.spend.alerts.is_empty() {
                let _ = tender_core::spend::dispatch_alerts(
                    &paths,
                    &cfg,
                    &snap.spend.alerts,
                    Utc::now(),
                );
            }
        } else {
            reader.reap();
            spend_reader.reap();
        }
        if !emit(&mut out, &mut last_line, lamp) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Ok(0)
}

/// Reads credit balances now and then: signed-in services (Suno) every time, keyed ones only
/// through a broker grant that is already live (an agent or person just used that service). It
/// never asks for one: no window ever pops up.
#[derive(Default)]
struct CreditReader {
    last: Option<Instant>,
    child: Option<std::process::Child>,
}

impl CreditReader {
    fn reap(&mut self) {
        if let Some(c) = &mut self.child {
            match c.try_wait() {
                Ok(None) => {}
                _ => self.child = None,
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn has_child(&self) -> bool {
        self.child.is_some()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn time_until_due(&self, cfg: &Config) -> Option<Duration> {
        // Wait for CHILD_REAP_CAP instead of spinning at MIN_SLEEP while a child is still running.
        if self.child.is_some() {
            return None;
        }
        let every = Duration::from_secs(cfg.credit_read_every_mins * 60);
        let readable = cfg
            .credits
            .iter()
            .any(|(k, c)| tender_core::credits::access(c.reader(k)).is_some());
        if every.is_zero() || !readable {
            return None;
        }
        Some(match self.last {
            Some(t) => every.saturating_sub(t.elapsed()),
            None => Duration::ZERO,
        })
    }

    fn tick(&mut self, cfg: &Config) {
        self.reap();
        if self.child.is_some() {
            return;
        }
        let every = Duration::from_secs(cfg.credit_read_every_mins * 60);
        let readable = cfg
            .credits
            .iter()
            .any(|(k, c)| tender_core::credits::access(c.reader(k)).is_some());
        if every.is_zero() || !readable || self.last.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        self.last = Some(Instant::now());
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        self.child = std::process::Command::new(exe)
            .args(["credits", "read", "--if-granted", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
    }
}

/// Periodically polls configured metered spend services when a broker grant is already live.
#[derive(Default)]
struct SpendReader {
    last: Option<Instant>,
    child: Option<std::process::Child>,
}

impl SpendReader {
    fn reap(&mut self) {
        if let Some(c) = &mut self.child {
            match c.try_wait() {
                Ok(None) => {}
                _ => self.child = None,
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn has_child(&self) -> bool {
        self.child.is_some()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn time_until_due(&self, cfg: &Config, snap: &Snapshot) -> Option<Duration> {
        if self.child.is_some() || !snap.spend.has_polled_services {
            return None;
        }
        let every = Duration::from_secs(cfg.budget.spend_read_every_mins * 60);
        if every.is_zero() {
            return None;
        }
        Some(match self.last {
            Some(t) => every.saturating_sub(t.elapsed()),
            None => Duration::ZERO,
        })
    }

    fn tick(&mut self, cfg: &Config, snap: &Snapshot) {
        self.reap();
        if self.child.is_some() || !snap.spend.has_polled_services {
            return;
        }
        let every = Duration::from_secs(cfg.budget.spend_read_every_mins * 60);
        if every.is_zero() || self.last.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        self.last = Some(Instant::now());
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        self.child = std::process::Command::new(exe)
            .args(["spend", "read", "--if-granted", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn board_exe() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tender-board")))
        .filter(|p| p.is_file())
}

#[cfg(unix)]
pub fn toggle(cmd: &'static str, rest: &[String]) -> Result<i32> {
    use anyhow::Context;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let a = crate::args::Spec {
        cmd,
        values: &[],
        repeatable: &[],
        flags: if cmd == "hide" { &[] } else { &["--center"] },
        max_positional: 0,
    }
    .parse(rest)?;
    let paths = Paths::from_env();
    // A broken config must not stop the drawer, which is where it is explained.
    let cfg = tender_core::config::Config::load(&paths.config_file()).unwrap_or_default();
    let hint = tender_core::waybar::load_layout()
        .unwrap_or_default()
        .hint();
    let anchor = bar_anchor::anchor(&cfg.bar.namespace, hint, a.flag("--center"));
    let msg = serde_json::json!({ "cmd": cmd, "anchor": anchor });

    if let Ok(mut sock) = UnixStream::connect(paths.board_socket()) {
        writeln!(sock, "{msg}")?;
        sock.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut resp = String::new();
        BufReader::new(sock)
            .read_line(&mut resp)
            .context("tender-board is running but not answering (`pkill tender-board`)")?;
        return Ok(0);
    }
    if cmd == "hide" {
        // No drawer process, so nothing to hide.
        return Ok(0);
    }

    let exe = board_exe().unwrap_or_else(|| PathBuf::from("tender-board"));
    std::fs::create_dir_all(&paths.runtime_dir)?;
    let log = std::fs::File::create(paths.board_log())?;
    let mut command = Command::new(&exe);
    if let Some(a) = &anchor {
        command.arg("--anchor").arg(serde_json::to_string(a)?);
    }
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and touches nothing of ours.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .with_context(|| format!("spawning `{}`", exe.display()))?;
    Ok(0)
}

#[cfg(not(unix))]
pub fn toggle(_cmd: &'static str, _rest: &[String]) -> Result<i32> {
    anyhow::bail!("tender-board is only supported on Linux Wayland");
}

#[cfg(unix)]
pub fn open(rest: &[String]) -> Result<i32> {
    use anyhow::Context;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let a = crate::args::Spec {
        cmd: "open",
        values: &[&["--tab"]],
        repeatable: &[],
        flags: &["--demo"],
        max_positional: 0,
    }
    .parse(rest)?;
    let tab = a.value("--tab");
    if let Some(t) = tab
        && !matches!(t, "overview" | "subscriptions" | "renewals" | "ledger")
    {
        return Err(crate::args::usage(format!(
            "unknown tab `{t}` (overview, subscriptions, renewals, ledger)"
        )));
    }
    let paths = Paths::from_env();
    let demo = a.flag("--demo");
    if !demo && let Ok(mut sock) = UnixStream::connect(paths.window_socket()) {
        let msg = serde_json::json!({ "cmd": "present", "tab": tab });
        writeln!(sock, "{msg}")?;
        sock.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut resp = String::new();
        let _ = BufReader::new(sock).read_line(&mut resp);
        return Ok(0);
    }

    let exe = board_exe().unwrap_or_else(|| PathBuf::from("tender-board"));
    std::fs::create_dir_all(&paths.runtime_dir)?;
    let log = std::fs::File::create(paths.window_log())?;
    let mut command = Command::new(&exe);
    command.arg("--window");
    if demo {
        command.arg("--demo");
    }
    if let Some(t) = tab {
        command.args(["--tab", t]);
    }
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and touches nothing of ours.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .with_context(|| format!("spawning `{}`", exe.display()))?;
    Ok(0)
}

#[cfg(not(unix))]
pub fn open(_rest: &[String]) -> Result<i32> {
    anyhow::bail!("tender-board is only supported on Linux Wayland");
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use tender_core::testing::TempDir;

    #[test]
    fn inotify_ignores_stale_rm_watch_events_and_watches_with_no_brains() {
        let dir = TempDir::new("bar-inotify");
        let paths = Paths::rooted(dir.path());
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();

        let mut ino = watch::Inotify::new().unwrap();
        ino.sync(&paths, &[extra], &[]);
        // Rotate out `extra`: its IN_IGNORED must not trigger watches_dirty or state_changed.
        ino.sync(&paths, &[], &[]);
        let ev = ino.drain();
        assert!(!ev.watches_dirty);
        assert!(!ev.state_changed);

        // With no brains/logs, state_dir is still watched and reports state.json writes.
        std::fs::write(paths.state_file(), "{}\n").unwrap();
        let ev = ino.drain();
        assert!(ev.state_changed);
    }

    #[test]
    fn inotify_marks_symlinked_config_retarget_dirty() {
        let dir = TempDir::new("bar-symlink");
        let paths = Paths::rooted(dir.path());
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let target_a = dir.path().join("dot-a/config.toml");
        std::fs::create_dir_all(target_a.parent().unwrap()).unwrap();
        std::fs::write(&target_a, "").unwrap();
        std::os::unix::fs::symlink(&target_a, paths.config_file()).unwrap();

        let mut ino = watch::Inotify::new().unwrap();
        ino.sync(&paths, &[], &[]);
        std::fs::write(&target_a, "low_threshold_pct = 15\n").unwrap();
        let ev = ino.drain();
        assert!(ev.state_changed);
        assert!(ev.watches_dirty);
    }

    #[test]
    fn credit_reader_time_until_due_is_none_while_child_runs() {
        let mut cfg = Config::default();
        cfg.credits
            .insert("suno".into(), tender_core::config::CreditConfig::default());
        let mut reader = CreditReader {
            last: Some(Instant::now() - Duration::from_secs(3600)),
            child: Some(
                std::process::Command::new("sleep")
                    .arg("5")
                    .spawn()
                    .unwrap(),
            ),
        };
        assert_eq!(reader.time_until_due(&cfg), None);
        if let Some(mut c) = reader.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        assert_eq!(reader.time_until_due(&cfg), Some(Duration::ZERO));
    }
}
