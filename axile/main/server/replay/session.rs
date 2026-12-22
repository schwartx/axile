//! Read ownership, admission and settlement are shared with transfer maintenance.
use axile_replay::{ReadBudget, ReplayIndex};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{reject, unavailable, Result};

const LEASE: Duration = Duration::from_secs(90);
const WINDOW_BYTES: u64 = 32 << 20;
const WINDOW_STEPS: usize = 2_000_000;

#[derive(Default, Clone, Copy)]
struct Usage {
    bytes: u64,
    steps: usize,
    index_bytes: u64,
    raw_bytes: u64,
}

impl Usage {
    fn settle(&mut self, credit: u64, usage: Self) {
        self.bytes = self.bytes - credit + usage.bytes;
        self.steps += usage.steps;
        self.index_bytes += usage.index_bytes;
        self.raw_bytes += usage.raw_bytes;
    }
}

#[derive(Default)]
struct Account {
    windows: BTreeMap<u64, Usage>,
    controls: BTreeMap<u64, usize>,
    active: usize,
    usage: Usage,
}

#[derive(PartialEq, Clone, Copy)]
enum Profile {
    Point,
    Interval,
}

impl Profile {
    fn parse(request: &Value) -> Result<Self> {
        match request.get("profile") {
            None => Ok(Self::Point),
            Some(v) if v == "point" => Ok(Self::Point),
            Some(v) if v == "interval" => Ok(Self::Interval),
            _ => Err(reject("ROOT_PROFILE", 422)),
        }
    }
    fn limits(self) -> (u64, usize, Duration) {
        match self {
            Self::Point => (8 << 20, 8_000_000, Duration::from_secs(60)),
            Self::Interval => (128 << 20, 16_000_000, Duration::from_secs(120)),
        }
    }
}

struct Root {
    profile: Profile,
    deadline: Instant,
    attempt: u64,
    canceled: u64,
    sealed: bool,
    active: Option<Arc<ReadBudget>>,
    usage: Usage,
    pins: HashMap<String, File>,
}

impl Root {
    fn new(profile: Profile) -> Self {
        Self {
            profile,
            deadline: Instant::now() + profile.limits().2,
            attempt: 0,
            canceled: 0,
            sealed: false,
            active: None,
            usage: Usage::default(),
            pins: HashMap::new(),
        }
    }

    fn seal(&mut self) {
        self.sealed = true;
        if let Some(budget) = &self.active {
            budget.cancel();
        }
    }

    fn attempt(&mut self, request: &Value) -> Result<()> {
        let attempt = request["attempt"].as_u64().unwrap_or(0);
        if self.sealed || attempt <= self.canceled {
            return Err(reject("ATTEMPT_RETIRED", 409));
        }
        if self.attempt != attempt {
            if self.active.is_some()
                || self.attempt.checked_add(1) != Some(attempt)
                || self.attempt > self.canceled
            {
                return Err(reject("ATTEMPT_INVALID", 409));
            }
            self.attempt = attempt;
        }
        if self.deadline <= Instant::now() {
            return Err(reject("ROOT_DEADLINE", 408));
        }
        Ok(())
    }
}

struct Session {
    account: u64,
    execution: String,
    expires: Instant,
    ack: u64,
    root: Option<Root>,
    usage: Usage,
}

impl Session {
    fn matches(&self, account: u64, execution: &str) -> bool {
        self.account == account && self.execution == execution
    }

    fn root(&mut self, request: &Value) -> Result<&mut Root> {
        if request["root_seq"].as_u64() != self.ack.checked_add(1) || self.ack == u64::MAX {
            return Err(reject("ROOT_RETIRED", 409));
        }
        let profile = Profile::parse(request)?;
        let root = self.root.get_or_insert_with(|| Root::new(profile));
        if profile != root.profile {
            return Err(reject("ROOT_PROFILE", 422));
        }
        Ok(root)
    }

    fn control(&mut self, account: Usage, request: &Value) -> Result<Value> {
        let op = request["operation"].as_str().unwrap_or("");
        if op == "renew" {
            if Instant::now() >= self.expires {
                return Err(reject("READER_EXPIRED", 409));
            }
            self.expires = Instant::now() + LEASE;
            if let Some(root) = &self.root {
                if let Some(budget) = &root.active {
                    budget.renew(root.deadline.min(self.expires));
                }
            }
            return Ok(json!({"renewed":true}));
        }
        let seq = request["root_seq"]
            .as_u64()
            .filter(|&v| v > 0)
            .ok_or_else(|| reject("ROOT_INVALID", 422))?;
        if seq <= self.ack {
            return Ok(json!({"state":"retired","ack_through":self.ack}));
        }
        let session = self.usage;
        let root = self.root(request)?;
        match op {
            "cancel" => {
                let attempt = request["attempt"]
                    .as_u64()
                    .filter(|&v| v > 0 && v <= root.attempt.saturating_add(1))
                    .ok_or_else(|| reject("ATTEMPT_INVALID", 422))?;
                root.canceled = root.canceled.max(attempt);
                root.attempt = root.attempt.max(attempt);
                if let Some(budget) = &root.active {
                    if root.attempt <= root.canceled {
                        budget.cancel();
                    }
                }
            }
            "seal" | "ack" => root.seal(),
            "status" => {}
            _ => return Err(reject("CONTROL_INVALID", 422)),
        }
        let stopped = root.active.is_none();
        let state = if !stopped {
            "stopping"
        } else if root.sealed {
            "settled"
        } else {
            "stopped"
        };
        let usage = root.usage;
        let out = json!({"state":state,"root_seq":seq,"canceled_through":root.canceled,
            "bytes":usage.bytes,"index_steps":usage.steps,"index_bytes":usage.index_bytes,
            "session_index_bytes":session.index_bytes,"account_index_bytes":account.index_bytes,
            "session_bytes":session.bytes,"account_bytes":account.bytes,
            "raw_bytes":usage.raw_bytes,"session_raw_bytes":session.raw_bytes,"account_raw_bytes":account.raw_bytes});
        if op == "ack" && stopped {
            self.ack = seq;
            self.root = None;
        }
        Ok(out)
    }
}

struct Owner {
    _guard: File,
    root: PathBuf,
    secret: [u8; 32],
}

impl Owner {
    fn claim(root: &Path) -> Result<Self> {
        let error = || reject("READ_OWNER_UNAVAILABLE", 503);
        fs::create_dir_all(root).map_err(|_| error())?;
        let root = root.canonicalize().map_err(|_| error())?;
        let guard = ReplayIndex::claim_owner(&root).map_err(|_| error())?;
        let path = axile_replay::child_file(&root, ".read-proof-v2").map_err(|_| unavailable())?;
        let mut create = OpenOptions::new();
        create.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create.mode(0o600);
        }
        let mut secret = [0u8; 32];
        match create.open(&path) {
            Ok(mut file) => {
                getrandom::fill(&mut secret).map_err(|_| unavailable())?;
                file.write_all(&secret)
                    .and_then(|_| file.sync_all())
                    .map_err(|_| unavailable())?;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let mut buf = Vec::new();
                super::open_file(&path)?
                    .take(65)
                    .read_to_end(&mut buf)
                    .map_err(|_| unavailable())?;
                // Old Windows Python builds wrote LF bytes in text mode.
                if buf.len() > 32 {
                    let mut bytes = Vec::new();
                    for byte in buf {
                        if byte == b'\n' && bytes.pop() != Some(b'\r') {
                            return Err(reject("STOP_PROOF", 409));
                        }
                        bytes.push(byte);
                    }
                    buf = bytes;
                }
                secret = buf.try_into().map_err(|_| reject("STOP_PROOF", 409))?;
            }
            Err(_) => return Err(unavailable()),
        }
        Ok(Self {
            root,
            _guard: guard,
            secret,
        })
    }

    fn proof(&self, account: u64, execution: &str, epoch: &str, sid: &str) -> String {
        use std::fmt::Write;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("fixed key size");
        // Preserve Python's ASCII JSON representation for leases issued before an upgrade.
        let raw = json!([account, execution, epoch, sid]).to_string();
        let mut text = String::with_capacity(raw.len());
        for ch in raw.encode_utf16() {
            if ch < 127 {
                text.push(ch as u8 as char);
            } else {
                write!(text, "\\u{ch:04x}").unwrap();
            }
        }
        mac.update(text.as_bytes());
        format!("{:x}", mac.finalize().into_bytes())
    }
}

struct State {
    epoch: String,
    owner: Option<Owner>,
    sessions: HashMap<String, Session>,
    accounts: HashMap<u64, Account>,
    recovered: HashMap<(String, String, u64), Instant>,
    maintaining: bool,
    started: Instant,
}

impl Default for State {
    fn default() -> Self {
        Self {
            epoch: token(),
            owner: None,
            sessions: HashMap::new(),
            accounts: HashMap::new(),
            recovered: HashMap::new(),
            maintaining: false,
            started: Instant::now(),
        }
    }
}

fn token() -> String {
    Uuid::new_v4().simple().to_string()
}

impl State {
    fn expire(&mut self, now: Instant) {
        self.sessions.retain(|_, session| {
            if now < session.expires {
                return true;
            }
            if let Some(root) = &mut session.root {
                root.seal();
                return root.active.is_some();
            }
            false
        });
    }

    fn verify(&self, account: u64, execution: &str, request: &Value) -> Result<()> {
        let invalid = || reject("STOP_PROOF", 409);
        let owner = self.owner.as_ref().ok_or_else(invalid)?;
        let proof = owner.proof(
            account,
            execution,
            request["reader_epoch"].as_str().ok_or_else(invalid)?,
            request["session"].as_str().ok_or_else(invalid)?,
        );
        let provided = request["session_proof"].as_str().ok_or_else(invalid)?;
        if !bool::from(proof.as_bytes().ct_eq(provided.as_bytes())) {
            return Err(invalid());
        }
        Ok(())
    }

    fn recover(&mut self, session: &mut Session, request: &Value) -> Result<()> {
        self.verify(session.account, &session.execution, request)?;
        let epoch = request["reader_epoch"].as_str().unwrap();
        let sid = request["session"].as_str().unwrap();
        let seq = request["root_seq"]
            .as_u64()
            .ok_or_else(|| reject("RECOVERY_RETIRED", 409))?;
        let previous = self.sessions.get(sid).filter(|_| epoch == self.epoch);
        let previous = if let Some(old) = previous {
            if old.root.as_ref().is_some_and(|r| r.active.is_some()) {
                return Err(reject("RECOVERY_STOPPING", 429));
            }
            let root = old
                .root
                .as_ref()
                .filter(|r| !r.sealed && old.ack.checked_add(1) == Some(seq))
                .ok_or_else(|| reject("RECOVERY_RETIRED", 409))?;
            Some((old, root))
        } else {
            None
        };
        let now = Instant::now();
        self.recovered.retain(|_, end| *end > now);
        let key = (epoch.to_owned(), sid.to_owned(), seq);
        if self.recovered.contains_key(&key) || self.recovered.len() >= 64 {
            return Err(reject("RECOVERY_RETIRED", 409));
        }
        let mut root = Root::new(Profile::parse(request)?);
        let (limit, steps, seconds) = root.profile.limits();
        let invalid = || reject("RECOVERY_BUDGET", 422);
        let attempt = request["attempt"]
            .as_u64()
            .filter(|a| (2..=3).contains(a))
            .ok_or_else(invalid)?;
        let elapsed = request["elapsed_ms"]
            .as_f64()
            .filter(|&v| v >= 0. && v < seconds.as_secs_f64() * 1000.)
            .ok_or_else(invalid)?;
        root.usage.bytes = request["spent_bytes"]
            .as_u64()
            .filter(|&v| v <= limit)
            .ok_or_else(invalid)?;
        root.usage.steps = request["spent_steps"]
            .as_u64()
            .filter(|&v| v <= steps as u64)
            .ok_or_else(invalid)? as usize;
        session.usage.bytes = request["total_bytes"]
            .as_u64()
            .filter(|&v| v >= root.usage.bytes && v <= 9_007_199_254_740_991)
            .ok_or_else(invalid)?;
        session.usage.steps = root.usage.steps;
        root.attempt = attempt - 1;
        root.canceled = root.attempt;
        root.deadline -= Duration::from_secs_f64(elapsed / 1000.);
        if let Some((old, prior)) = previous {
            if root.attempt != prior.attempt || root.profile != prior.profile {
                return Err(invalid());
            }
            root.usage.bytes = root.usage.bytes.max(prior.usage.bytes);
            root.usage.steps = root.usage.steps.max(prior.usage.steps);
            root.deadline = root.deadline.min(prior.deadline);
            root.usage.raw_bytes = prior.usage.raw_bytes;
            root.usage.index_bytes = prior.usage.index_bytes;
            session.usage = Usage {
                bytes: session.usage.bytes.max(old.usage.bytes),
                ..old.usage
            };
            self.sessions.remove(sid);
        }
        session.root = Some(root);
        self.recovered.insert(key, now + seconds);
        Ok(())
    }
}

#[derive(Default, Clone)]
pub(in crate::supervisor::server) struct Readers {
    state: Arc<Mutex<State>>,
    idle: Arc<Notify>,
}

struct Maintenance(Readers);
impl Drop for Maintenance {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().maintaining = false;
    }
}

impl Readers {
    pub(in crate::supervisor::server) async fn maintenance(&self) -> Result<impl Send + 'static> {
        {
            let mut state = self.state.lock().unwrap();
            if state.maintaining {
                return Err(reject("READ_WAIT", 429));
            }
            state.maintaining = true;
            for session in state.sessions.values_mut() {
                if let Some(root) = &mut session.root {
                    root.seal();
                }
            }
        }
        let guard = Maintenance(self.clone());
        tokio::time::timeout(Duration::from_secs(4), async {
            while self
                .state
                .lock()
                .unwrap()
                .accounts
                .values()
                .any(|a| a.active > 0)
            {
                self.idle.notified().await;
            }
        })
        .await
        .map_err(|_| reject("RECOVERY_STOPPING", 409))?;
        let mut state = self.state.lock().unwrap();
        state.sessions.clear();
        state.owner = None;
        state.epoch = token();
        Ok(guard)
    }

    pub(super) fn open(
        &self,
        path: &Path,
        account: u64,
        execution: String,
        resume: &Value,
    ) -> Result<Value> {
        let mut state = self.state.lock().unwrap();
        if state.maintaining {
            return Err(reject("READ_WAIT", 429));
        }
        if let Some(owner) = &state.owner {
            if owner.root != path.canonicalize().map_err(|_| unavailable())? {
                return Err(reject("OWNER_ROOT_CHANGED", 409));
            }
        } else {
            state.owner = Some(Owner::claim(path)?);
        }
        state.expire(Instant::now());
        if state.sessions.len() >= 64
            || state
                .sessions
                .values()
                .filter(|s| s.account == account)
                .count()
                >= 4
            || (!state.accounts.contains_key(&account) && state.accounts.len() >= 64)
        {
            return Err(reject("READER_CAPACITY", 429));
        }
        let sid = token();
        let mut session = Session {
            account,
            execution,
            expires: Instant::now() + LEASE,
            ack: 0,
            root: None,
            usage: Usage::default(),
        };
        if !resume.is_null() {
            state.recover(&mut session, resume)?;
        }
        let proof =
            state
                .owner
                .as_ref()
                .unwrap()
                .proof(account, &session.execution, &state.epoch, &sid);
        state.sessions.insert(sid.clone(), session);
        state.accounts.entry(account).or_default();
        Ok(
            json!({"reader_epoch":state.epoch,"session":sid,"session_proof":proof,"lease_seconds":LEASE.as_secs()}),
        )
    }

    pub(super) fn control(&self, account: u64, execution: &str, request: &Value) -> Result<Value> {
        let mut state = self.state.lock().unwrap();
        if request["reader_epoch"] != state.epoch {
            state.verify(account, execution, request)?;
            return Ok(json!({"state":"retired","estimated":true,"old_owner_stopped":true}));
        }
        let slot = state.started.elapsed().as_secs();
        let usage = if let Some(owner) = state.accounts.get_mut(&account) {
            owner.controls.retain(|s, _| slot - *s < 2);
            if owner.controls.values().sum::<usize>() >= 256 {
                return Err(reject("CONTROL_RATE", 429));
            }
            *owner.controls.entry(slot).or_default() += 1;
            owner.usage
        } else {
            Usage::default()
        };
        let sid = request["session"].as_str().unwrap_or("");
        let Some(session) = state.sessions.get_mut(sid) else {
            state.verify(account, execution, request)?;
            return Ok(json!({"state":"retired","estimated":true}));
        };
        if !session.matches(account, execution) {
            return Err(reject("READER_SESSION", 409));
        }
        session.control(usage, request)
    }

    pub(super) fn admit(
        &self,
        account: u64,
        execution: &str,
        request: &Value,
        credit: u64,
    ) -> Result<Claim> {
        let mut state = self.state.lock().unwrap();
        if state.maintaining {
            return Err(reject("READ_WAIT", 429));
        }
        state.expire(Instant::now());
        if request["reader_epoch"] != state.epoch {
            return Err(reject("READER_EPOCH", 409));
        }
        let sid = request["session"].as_str().unwrap_or("");
        let slot = state.started.elapsed().as_secs();
        let State {
            sessions, accounts, ..
        } = &mut *state;
        let session = sessions
            .get_mut(sid)
            .filter(|s| s.matches(account, execution))
            .ok_or_else(|| reject("READER_SESSION", 409))?;
        let expires = session.expires;
        if expires <= Instant::now() {
            return Err(reject("READER_EXPIRED", 409));
        }
        let root = session.root(request)?;
        root.attempt(request)?;
        if accounts.values().map(|a| a.active).sum::<usize>() >= 4 {
            return Err(reject("READ_WAIT", 429));
        }
        let owner = accounts.get_mut(&account).expect("session account");
        if owner.active >= 2 {
            return Err(reject("READ_WAIT", 429));
        }
        owner.windows.retain(|s, _| slot - *s < 11);
        if owner.windows.values().map(|w| w.bytes).sum::<u64>() + credit > WINDOW_BYTES {
            return Err(reject("READ_RATE", 429));
        }
        let (limit, steps, _) = root.profile.limits();
        let remaining = steps.saturating_sub(root.usage.steps);
        let reserve = ReadBudget::STEPS.min(remaining);
        if owner.windows.values().map(|w| w.steps).sum::<usize>() + reserve > WINDOW_STEPS {
            return Err(reject("INDEX_RATE", 429));
        }
        if root.usage.bytes + credit > limit || reserve < 100 {
            return Err(reject("ROOT_BUDGET", 413));
        }
        if root.active.is_some() {
            return Err(reject("READ_CONCURRENCY", 429));
        }
        let budget = ReadBudget::new(remaining, root.deadline.min(expires));
        root.active = Some(budget.clone());
        root.usage.bytes += credit;
        session.usage.bytes += credit;
        owner.usage.bytes += credit;
        owner.active += 1;
        let bucket = owner.windows.entry(slot).or_default();
        bucket.bytes += credit;
        bucket.steps += reserve;
        Ok(Claim {
            readers: self.clone(),
            sid: sid.to_owned(),
            slot,
            credit,
            reserve,
            budget,
            bytes: 0,
            raw: 0,
        })
    }
}

pub(super) struct Claim {
    readers: Readers,
    sid: String,
    slot: u64,
    credit: u64,
    reserve: usize,
    pub budget: Arc<ReadBudget>,
    pub bytes: u64,
    pub raw: u64,
}

impl Claim {
    pub fn pin(&self, path: &Path, recording: &Value) -> Result<()> {
        let mut state = self.readers.state.lock().unwrap();
        if !state
            .owner
            .as_ref()
            .is_some_and(|o| path.canonicalize().is_ok_and(|p| o.root == p))
        {
            return Err(reject("READ_OWNER_REQUIRED", 503));
        }
        if recording.is_null() {
            return Ok(());
        }
        let id = recording.as_str().unwrap_or("");
        axile_replay::identifier(id).map_err(|_| reject("SOURCE_VIEW", 422))?;
        let total = state
            .sessions
            .values()
            .filter_map(|s| s.root.as_ref())
            .map(|r| r.pins.len())
            .sum::<usize>();
        let session = state.sessions.get_mut(&self.sid).expect("active read");
        let root = session.root.as_mut().expect("active root");
        if !root.pins.contains_key(id) {
            if root.pins.len() >= 64 || total >= 128 {
                return Err(reject("SOURCE_VIEW_BUDGET", 413));
            }
            let file = ReplayIndex::pin(path, session.account, id).map_err(|_| unavailable())?;
            root.pins.insert(id.to_owned(), file);
        }
        Ok(())
    }

    fn cost(&self) -> Usage {
        let (steps, index_bytes) = self.budget.usage();
        Usage {
            bytes: self.bytes + index_bytes as u64,
            steps,
            index_bytes: index_bytes as u64,
            raw_bytes: self.raw,
        }
    }

    pub fn receipt(&self) -> String {
        let state = self.readers.state.lock().unwrap();
        let session = &state.sessions[&self.sid];
        let usage = session.root.as_ref().expect("active root").usage;
        let cost = self.cost();
        json!({"bytes":usage.bytes-self.credit+cost.bytes,"index_steps":usage.steps+cost.steps,
            "session_bytes":session.usage.bytes-self.credit+cost.bytes})
        .to_string()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let cost = self.cost();
        let mut state = self.readers.state.lock().unwrap();
        let State {
            sessions, accounts, ..
        } = &mut *state;
        let session = sessions.get_mut(&self.sid).expect("active read");
        let root = session.root.as_mut().expect("active root");
        root.active = None;
        root.usage.settle(self.credit, cost);
        session.usage.settle(self.credit, cost);
        let owner = accounts.get_mut(&session.account).expect("active account");
        owner.active -= 1;
        owner.usage.settle(self.credit, cost);
        if let Some(bucket) = owner.windows.get_mut(&self.slot) {
            bucket.steps -= self.reserve;
            bucket.settle(self.credit, cost);
        }
        self.readers.idle.notify_one();
    }
}
