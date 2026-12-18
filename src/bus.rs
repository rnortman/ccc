//! The bus: this process's one connection to the usage broker, through
//! `claude-usage-mqtt-client`'s `TreeClient`. It caches the usage tree and the
//! agent tree's account records, and answers every read from that cache. It
//! publishes only with `[bus] enabled`.
//!
//! Nothing here can block or fail a spawn. One background thread owns the
//! client; the rest of `ccc` talks to it through a channel. The connection is
//! opened when the bus is, and `[mqtt] timeout_ms` from then is the deadline
//! for it and for the broker's retained data. The first read waits for that
//! data until the deadline at most; no later read waits. Publishing never
//! waits and never fails; `close` waits at most `flush_timeout_ms`. A
//! connection not up by the deadline marks the bus dead for the rest of the
//! process: publishes are dropped, reads answer "unavailable" at once, and,
//! when this process publishes, one note says so.
//!
//! TODO(agent-tree-session-coordination): nothing in `ccc` reads the sessions
//! other processes publish; coordinating through them needs a policy first.

use std::future::Future;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use claude_usage_mqtt_client::{ClientConfig, Event, TreeClient, TreeClientConfig, TreeError};
use claude_usage_mqtt_core::{
    AccountKind, AccountSpend, AgentTopics, SessionRecord, SessionState, Topics,
};
use jiff::Timestamp;
use tokio::sync::mpsc;

use crate::audit::{EndPayload, Lineage, SpawnPayload, StartPayload};
use crate::budget::Identity;
use crate::config::{ClaudeAuth, Config, EnvSource};
use crate::usage::UsageSource;

/// What a read of the account records found.
#[derive(Debug, Clone, PartialEq)]
pub enum Remote {
    /// This host's ledgers and limits files are the whole picture: the bus is
    /// off and the broker could not be read, or nothing reads the broker.
    Off,
    /// This host publishes and the broker could not be read, for this reason.
    Unavailable(String),
    /// Every publisher's and host's account records.
    Records(Vec<AccountSpend>),
}

/// This process's view of the broker. Every method takes `&self`, so a bus
/// can sit behind the `Sync` context the supervisor's callback captures.
pub trait Bus: Sync {
    /// The publisher and host this bus writes as; `None` unless it publishes.
    fn identity(&self) -> Option<&Identity>;

    /// Publishes or updates this invocation's running record; the client
    /// heartbeats it from then on. Never waits.
    fn put_session(&self, record: SessionRecord);

    /// Publishes the final record on `ended` and withdraws the running one.
    /// Never waits.
    fn end_session(&self, record: SessionRecord);

    /// Publishes this host's level for one account. Never waits.
    fn put_account(&self, spend: AccountSpend);

    /// The usage report from the cache. The first read of the process waits
    /// until the first view is complete or the deadline passes; no later read
    /// waits. `Unavailable` with the reason when the connection never came
    /// up.
    fn usage(&self) -> UsageSource;

    /// Every host's account records from the cache, waiting as `usage` does.
    /// When they cannot be read, a process that publishes answers
    /// `Unavailable`, and one that does not answers `Off`: a bus-off host
    /// without a broker reads budgets from its own files.
    /// The reason a read is unavailable is among the bus's notes.
    fn accounts(&self) -> Remote;

    /// Waits at most `flush_timeout_ms` for what is queued to reach the
    /// broker, then disconnects. Returns every note the bus raised in this
    /// process; none means everything published was acknowledged. Nothing
    /// else reports a note: the caller delivers these, on every exit.
    fn close(&self) -> Vec<String>;
}

/// The bus of a process that neither publishes nor reads the broker.
pub struct NoBus;

impl Bus for NoBus {
    fn identity(&self) -> Option<&Identity> {
        None
    }

    fn put_session(&self, _record: SessionRecord) {}

    fn end_session(&self, _record: SessionRecord) {}

    fn put_account(&self, _spend: AccountSpend) {}

    fn usage(&self) -> UsageSource {
        UsageSource::Unavailable("no broker connection is open".into())
    }

    fn accounts(&self) -> Remote {
        Remote::Off
    }

    fn close(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The publisher and host account records are read as, and published as
/// when the bus is on: `[bus] publisher` and `host`, the host defaulting to
/// the system hostname.
pub fn identity_of(cfg: &Config) -> Identity {
    Identity {
        publisher: cfg.bus.publisher.clone(),
        host: cfg.bus.host.clone().unwrap_or_else(system_host),
    }
}

/// The bus for `cfg`, connecting to the `[mqtt]` broker under `client_id`.
/// It publishes only with `[bus] enabled`. With the bus off and neither
/// profiles nor API keys configured nothing reads the broker, and this is the
/// no-op. Broker settings that cannot be resolved give a bus that is dead
/// from the start.
pub fn open(cfg: &Config, env: &dyn EnvSource, client_id: String) -> Box<dyn Bus> {
    let publishing = cfg.bus.enabled;
    if !publishing && cfg.claude.profiles.is_empty() && cfg.claude.api_keys.is_empty() {
        return Box::new(NoBus);
    }
    let me = identity_of(cfg);
    let timeouts = Timeouts {
        first_read: Duration::from_millis(cfg.mqtt.timeout_ms),
        flush: Duration::from_millis(cfg.bus.flush_timeout_ms),
    };
    match crate::usage::broker_config(&cfg.mqtt, env) {
        Ok(mut broker) => {
            broker.client_id = client_id;
            Box::new(MqttBus::start(broker, me, publishing, timeouts))
        }
        Err(e) => Box::new(MqttBus::dead(
            me,
            publishing,
            timeouts,
            format!("the bus has no broker settings ({e:#})"),
        )),
    }
}

/// The system hostname made topic-safe: every character outside
/// `[A-Za-z0-9._-]` becomes `_`.
pub fn system_host() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at most
    // that many bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    let raw = if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    };
    sanitise_host(&raw)
}

fn sanitise_host(raw: &str) -> String {
    let host: String = raw
        .chars()
        .map(|c| {
            if claude_usage_mqtt_core::is_topic_safe(c.encode_utf8(&mut [0; 4])) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if host.is_empty() {
        "unknown-host".to_string()
    } else {
        host
    }
}

/// This invocation's session record, as last published. Every change goes
/// to the bus at once; with the bus off there is no record and nothing is
/// published.
pub struct Live {
    record: Mutex<Option<SessionRecord>>,
}

impl Live {
    /// No record: the bus is off.
    #[cfg(test)]
    pub const fn off() -> Live {
        Live {
            record: Mutex::new(None),
        }
    }

    /// The record of the invocation `start` opens, before anything is
    /// resolved: `id` the invocation id, `parent` and `root` its lineage,
    /// `title` the first `prompt_chars` characters of the prompt. `None` for
    /// `identity` is the bus off.
    pub fn new(
        identity: Option<&Identity>,
        lineage: &Lineage,
        start: &StartPayload,
        agents_config: &str,
        prompt_chars: usize,
        now: Timestamp,
    ) -> Live {
        let record = identity.map(|me| {
            let mut record = SessionRecord::running(
                lineage.invocation_id.clone(),
                me.publisher.clone(),
                me.host.clone(),
                now,
            );
            record.parent = lineage.parent.clone();
            record.root = Some(lineage.trace_id.clone());
            record.pid = Some(start.pid);
            record.agent = start.agent.clone();
            record.title = start
                .prompt
                .as_deref()
                .filter(|_| prompt_chars > 0)
                .map(|prompt| prompt.chars().take(prompt_chars).collect());
            record.meta.insert("cmd".into(), json(&start.cmd));
            record
                .meta
                .insert("agents_config".into(), agents_config.into());
            record
        });
        Live {
            record: Mutex::new(record),
        }
    }

    /// Applies `change` to the record, stamps it and returns a copy to
    /// publish; `None` when the bus is off.
    fn update(
        &self,
        now: Timestamp,
        change: impl FnOnce(&mut SessionRecord),
    ) -> Option<SessionRecord> {
        let mut guard = self.record.lock().unwrap();
        let record = guard.as_mut()?;
        change(record);
        record.updated_at = now;
        Some(record.clone())
    }

    /// A harness is about to be spawned as `spawn` describes: the record
    /// takes its harness, model, agent, cwd, account and session, and is put.
    pub fn spawned(&self, bus: &dyn Bus, spawn: &SpawnPayload, now: Timestamp) {
        let put = self.update(now, |record| {
            record.harness = Some(spawn.harness.as_str().to_string());
            record.model = Some(spawn.model.clone());
            record.agent = spawn.agent.clone();
            record.cwd = Some(spawn.cwd.clone());
            record.account = spawn.profile.clone();
            record.account_kind = spawn.auth.map(|auth| match auth {
                ClaudeAuth::ApiKey => AccountKind::ApiKey,
                ClaudeAuth::ConfigDir | ClaudeAuth::Token => AccountKind::Subscription,
            });
            if spawn.session.is_some() {
                record.session = spawn.session.clone();
            }
            set_meta(record, "effort", spawn.effort.map(|e| json(&e)));
            set_meta(record, "auth", spawn.auth.map(|a| json(&a)));
        });
        if let Some(record) = put {
            bus.put_session(record);
        }
    }

    /// A turn reported `cost`: it is added to the invocation's `cost_usd`
    /// and the record is put. A negative or non-finite figure is no cost.
    pub fn charged(&self, bus: &dyn Bus, cost: Option<f64>, now: Timestamp) {
        let Some(cost) = cost.filter(|c| c.is_finite() && *c >= 0.0) else {
            return;
        };
        let put = self.update(now, |record| {
            record.cost_usd = Some(record.cost_usd.unwrap_or(0.0) + cost);
        });
        if let Some(record) = put {
            bus.put_session(record);
        }
    }

    /// The invocation ended as `end` records: the final record goes to
    /// `ended` and the running one is withdrawn.
    pub fn ended(&self, bus: &dyn Bus, end: &EndPayload, now: Timestamp) {
        let put = self.update(now, |record| {
            record.state = SessionState::Ended;
            record.ended_at = Some(now);
            record.duration_ms = Some(
                now.duration_since(record.started_at)
                    .as_millis()
                    .try_into()
                    .unwrap_or(0),
            );
            record.ok = Some(end.exit == Some(0));
            if end.session.is_some() {
                record.session = end.session.clone();
            }
            set_meta(record, "exit", end.exit.map(Into::into));
            set_meta(record, "turns", end.turns.map(Into::into));
        });
        if let Some(record) = put {
            bus.end_session(record);
        }
    }

    #[cfg(test)]
    pub fn record(&self) -> Option<SessionRecord> {
        self.record.lock().unwrap().clone()
    }
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

/// Sets `key` under `meta`, or removes it for `None`.
fn set_meta(record: &mut SessionRecord, key: &str, value: Option<serde_json::Value>) {
    match value {
        Some(value) => record.meta.insert(key.into(), value),
        None => record.meta.remove(key),
    };
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// `[mqtt] timeout_ms`: from the open, the most the connection and the
    /// broker's retained data take.
    pub first_read: Duration,
    /// `[bus] flush_timeout_ms`.
    pub flush: Duration,
}

/// The notes a bus has raised, and whether it is dead. Shared by the
/// caller's side and the bus thread.
struct Shared {
    /// Whether this process publishes; the dead note is raised only then.
    publishing: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Why the bus is dead, once it is.
    dead: Option<String>,
    /// Whether the bus thread has connected to the broker.
    connected: bool,
    notes: Vec<String>,
}

impl Shared {
    fn new(publishing: bool) -> Shared {
        Shared {
            publishing,
            state: Mutex::default(),
        }
    }

    /// Records `note`, unless the same note was raised before.
    fn raise(&self, note: String) {
        let mut state = self.state.lock().unwrap();
        if !state.notes.contains(&note) {
            state.notes.push(note);
        }
    }

    /// Marks the bus dead for `reason`, the answer every later read gets.
    /// A process that publishes also gets the note.
    fn die(&self, reason: String) {
        self.state.lock().unwrap().dead = Some(reason.clone());
        if self.publishing {
            self.raise(format!("{reason}; nothing is published by this process"));
        }
    }

    fn dead(&self) -> Option<String> {
        self.state.lock().unwrap().dead.clone()
    }

    fn connected(&self) -> bool {
        self.state.lock().unwrap().connected
    }
}

enum Cmd {
    PutSession(Box<SessionRecord>),
    EndSession(Box<SessionRecord>),
    PutAccount(Box<AccountSpend>),
    Usage(std_mpsc::Sender<UsageSource>),
    Accounts(std_mpsc::Sender<Remote>),
    Close {
        deadline: Instant,
        reply: std_mpsc::Sender<()>,
    },
    #[cfg(test)]
    SignalsBlocked(std_mpsc::Sender<bool>),
}

/// The bus over a real broker connection.
pub struct MqttBus {
    identity: Identity,
    publishing: bool,
    /// When the first read stops waiting for the broker.
    deadline: Instant,
    /// `None` when the bus was dead before a thread was started.
    tx: Option<mpsc::UnboundedSender<Cmd>>,
    shared: Arc<Shared>,
    timeouts: Timeouts,
}

fn tree_config(broker: ClientConfig, me: &Identity, publishing: bool) -> TreeClientConfig {
    let agents = AgentTopics::new(broker.topic_prefix.clone());
    let usage = Topics::new(broker.topic_prefix.clone());
    let mut cfg = TreeClientConfig::new(broker, &me.publisher, &me.host);
    cfg.filters = std::iter::once(agents.accounts_filter())
        .chain(usage.usage_filters())
        .collect();
    cfg.ready_topics = vec![usage.daemon_status()];
    cfg.sync = publishing;
    cfg
}

impl MqttBus {
    /// Starts the bus thread, which connects to `broker` and caches the
    /// account records and the usage tree, reading them as `me`; with
    /// `publishing` it also writes as `me`.
    pub fn start(
        broker: ClientConfig,
        me: Identity,
        publishing: bool,
        timeouts: Timeouts,
    ) -> MqttBus {
        let prefix = broker.topic_prefix.clone();
        let cfg = tree_config(broker, &me, publishing);
        MqttBus::start_with(me, publishing, prefix, timeouts, move || {
            TreeClient::connect(cfg)
        })
    }

    fn dead(me: Identity, publishing: bool, timeouts: Timeouts, reason: String) -> MqttBus {
        let shared = Arc::new(Shared::new(publishing));
        shared.die(reason);
        MqttBus {
            identity: me,
            publishing,
            deadline: Instant::now() + timeouts.first_read,
            tx: None,
            shared,
            timeouts,
        }
    }

    fn start_with<P, F, Fut>(
        me: Identity,
        publishing: bool,
        prefix: String,
        timeouts: Timeouts,
        connect: F,
    ) -> MqttBus
    where
        P: Port + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<P, TreeError>> + 'static,
    {
        let deadline = Instant::now() + timeouts.first_read;
        let shared = Arc::new(Shared::new(publishing));
        let (tx, rx) = mpsc::unbounded_channel();
        let acl = format!("{prefix}/agents/{}/#", me.publisher);
        let thread_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("ccc-bus".into())
            .spawn(move || run(connect, deadline, timeouts, acl, rx, thread_shared));
        let tx = match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                shared.die(format!("the bus thread could not start ({e})"));
                None
            }
        };
        MqttBus {
            identity: me,
            publishing,
            deadline,
            tx,
            shared,
            timeouts,
        }
    }

    /// The channel to a live bus thread, or `None` when the bus is dead.
    fn live(&self) -> Option<&mpsc::UnboundedSender<Cmd>> {
        match self.shared.dead() {
            Some(_) => None,
            None => self.tx.as_ref(),
        }
    }

    /// A read from the bus thread's cache, or the reason there is none.
    /// Waits for the thread until the deadline, plus `flush_timeout_ms` so a
    /// thread that is answering at the deadline still gets through, and only
    /// that long once the deadline has passed.
    fn read<T>(&self, cmd: fn(std_mpsc::Sender<T>) -> Cmd) -> Result<T, String> {
        let Some(tx) = self.live() else {
            return Err(self.shared.dead().unwrap_or_default());
        };
        let (reply, answer) = std_mpsc::channel();
        if tx.send(cmd(reply)).is_err() {
            return Err("the bus thread has stopped".into());
        }
        let wait = self.deadline.saturating_duration_since(Instant::now()) + self.timeouts.flush;
        match answer.recv_timeout(wait) {
            Ok(answer) => Ok(answer),
            Err(_) => Err(self.shared.dead().unwrap_or_else(|| {
                // The bound a read waits at most, so the reason, and the note
                // made from it, is the same on every expiry.
                let most = self.timeouts.first_read + self.timeouts.flush;
                format!("the broker did not answer within {} ms", most.as_millis())
            })),
        }
    }

    /// Hands a publish to a live bus thread; a dead bus, or one that does not
    /// publish, drops it.
    fn send(&self, cmd: Cmd) {
        if !self.publishing {
            return;
        }
        if let Some(tx) = self.live() {
            // A send fails only once the thread has gone, and the bus is
            // then as good as dead: the publish is dropped.
            let _ = tx.send(cmd);
        }
    }

    /// Whether the bus thread has `SIGTERM`, `SIGINT` and `SIGHUP` blocked,
    /// as read from inside it.
    #[cfg(test)]
    fn thread_blocks_signals(&self) -> bool {
        let (reply, answer) = std_mpsc::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(Cmd::SignalsBlocked(reply))
            .unwrap();
        answer.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}

impl Bus for MqttBus {
    fn identity(&self) -> Option<&Identity> {
        self.publishing.then_some(&self.identity)
    }

    fn put_session(&self, record: SessionRecord) {
        self.send(Cmd::PutSession(Box::new(record)));
    }

    fn end_session(&self, record: SessionRecord) {
        self.send(Cmd::EndSession(Box::new(record)));
    }

    fn put_account(&self, spend: AccountSpend) {
        self.send(Cmd::PutAccount(Box::new(spend)));
    }

    fn usage(&self) -> UsageSource {
        self.read(Cmd::Usage)
            .unwrap_or_else(UsageSource::Unavailable)
    }

    fn accounts(&self) -> Remote {
        let remote = self.read(Cmd::Accounts).unwrap_or_else(Remote::Unavailable);
        match remote {
            Remote::Unavailable(why) => {
                // A dead bus's reason was raised when it died, if it
                // publishes.
                if self.shared.dead().as_ref() != Some(&why) {
                    self.shared
                        .raise(format!("account spend not read from the broker: {why}"));
                }
                if self.publishing {
                    Remote::Unavailable(why)
                } else {
                    Remote::Off
                }
            }
            remote => remote,
        }
    }

    fn close(&self) -> Vec<String> {
        // A bus that does not publish has nothing queued to lose: it is
        // waited for only to disconnect a connection it has, and its thread
        // ends on its own once the bus is dropped.
        let wanted = self.publishing || self.shared.connected();
        if let Some(tx) = self.live().filter(|_| wanted) {
            let deadline = Instant::now() + self.timeouts.flush;
            let (reply, answer) = std_mpsc::channel();
            if tx.send(Cmd::Close { deadline, reply }).is_ok() {
                let wait = deadline.saturating_duration_since(Instant::now());
                if answer.recv_timeout(wait).is_err()
                    && self.publishing
                    && self.shared.dead().is_none()
                {
                    self.shared.raise(format!(
                        "the bus did not finish publishing within {} ms; what was still queued is lost",
                        self.timeouts.flush.as_millis()
                    ));
                }
            }
        }
        self.shared.state.lock().unwrap().notes.clone()
    }
}

/// The broker operations the bus thread uses: [`TreeClient`]'s, and a fake's
/// in tests.
trait Port {
    async fn put_session(&self, record: SessionRecord) -> Result<(), TreeError>;
    async fn end_session(&self, record: SessionRecord) -> Result<(), TreeError>;
    async fn put_account(&self, spend: AccountSpend) -> Result<(), TreeError>;
    async fn flush(&self, timeout: Duration) -> Result<(), TreeError>;
    /// Resolves once the cache holds the broker's retained data.
    async fn ready(&self);
    fn usage(&self) -> Vec<Event>;
    fn accounts(&self) -> Vec<AccountSpend>;
    async fn disconnect(&self);
}

impl Port for TreeClient {
    async fn put_session(&self, record: SessionRecord) -> Result<(), TreeError> {
        TreeClient::put_session(self, record).await
    }

    async fn end_session(&self, record: SessionRecord) -> Result<(), TreeError> {
        TreeClient::end_session(self, record).await
    }

    async fn put_account(&self, spend: AccountSpend) -> Result<(), TreeError> {
        TreeClient::put_account(self, spend).await
    }

    async fn flush(&self, timeout: Duration) -> Result<(), TreeError> {
        TreeClient::flush(self, timeout).await
    }

    async fn ready(&self) {
        TreeClient::ready(self).await
    }

    fn usage(&self) -> Vec<Event> {
        TreeClient::usage(self)
    }

    fn accounts(&self) -> Vec<AccountSpend> {
        TreeClient::accounts(self)
    }

    async fn disconnect(&self) {
        TreeClient::disconnect(self).await
    }
}

/// The bus thread: blocks the supervisor's signals, connects by `deadline`,
/// then serves commands until `close` or until every sender is gone.
fn run<P, F, Fut>(
    connect: F,
    deadline: Instant,
    timeouts: Timeouts,
    acl: String,
    rx: mpsc::UnboundedReceiver<Cmd>,
    shared: Arc<Shared>,
) where
    P: Port,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<P, TreeError>>,
{
    // A process-directed signal goes to any thread that has it unblocked; on
    // this one it would take the default action and kill `ccc` past the
    // supervisor. Threads the runtime starts inherit the mask.
    if let Err(e) = crate::supervise::block_signals(true) {
        shared.die(format!("the bus could not block signals ({e:#})"));
        return;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            shared.die(format!("the bus could not start its runtime ({e})"));
            return;
        }
    };
    runtime.block_on(async move {
        let mut rx = rx;
        let deadline = tokio::time::Instant::from_std(deadline);
        let port = match tokio::time::timeout_at(deadline, connect()).await {
            Ok(Ok(port)) => {
                shared.state.lock().unwrap().connected = true;
                port
            }
            Ok(Err(e)) => {
                shared.die(format!("the bus could not connect to the broker ({e})"));
                return drain(&mut rx, &shared).await;
            }
            Err(_) => {
                shared.die(format!(
                    "the bus did not connect to the broker within {} ms",
                    timeouts.first_read.as_millis()
                ));
                return drain(&mut rx, &shared).await;
            }
        };
        serve(port, deadline, timeouts, &mut rx, &shared, &acl).await
    });
}

/// Answers a dead bus's commands: reads are unavailable, publishes dropped.
async fn drain(rx: &mut mpsc::UnboundedReceiver<Cmd>, shared: &Shared) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::PutSession(_) | Cmd::EndSession(_) | Cmd::PutAccount(_) => {}
            Cmd::Usage(reply) => {
                let _ = reply.send(UsageSource::Unavailable(shared.dead().unwrap_or_default()));
            }
            Cmd::Accounts(reply) => {
                let _ = reply.send(Remote::Unavailable(shared.dead().unwrap_or_default()));
            }
            Cmd::Close { reply, .. } => {
                let _ = reply.send(());
                return;
            }
            #[cfg(test)]
            Cmd::SignalsBlocked(reply) => {
                let _ = reply.send(signals_blocked());
            }
        }
    }
}

async fn serve<P: Port>(
    port: P,
    deadline: tokio::time::Instant,
    timeouts: Timeouts,
    rx: &mut mpsc::UnboundedReceiver<Cmd>,
    shared: &Shared,
    acl: &str,
) {
    let flushed = |result: Result<(), TreeError>, timeout: Duration| match result {
        Ok(()) => {}
        Err(TreeError::Refused { reason }) => shared.raise(format!(
            "the broker refused a publish ({reason}); check the ACL for {acl}"
        )),
        Err(TreeError::Timeout) => shared.raise(format!(
            "the broker did not acknowledge every publish within {} ms",
            timeout.as_millis()
        )),
        Err(e) => shared.raise(format!("the bus: {e}")),
    };
    let mut waited = false;
    while let Some(cmd) = rx.recv().await {
        let published = |result: Result<(), TreeError>| {
            if let Err(e) = result {
                shared.raise(format!("the bus could not publish ({e})"));
            }
        };
        if !waited && matches!(cmd, Cmd::Usage(_) | Cmd::Accounts(_)) {
            waited = true;
            if tokio::time::timeout_at(deadline, port.ready())
                .await
                .is_err()
            {
                shared.raise(format!(
                    "the broker's retained data was still arriving after `[mqtt] timeout_ms` ({} ms); reads used what had arrived",
                    timeouts.first_read.as_millis()
                ));
            }
        }
        match cmd {
            Cmd::PutSession(record) => published(port.put_session(*record).await),
            Cmd::EndSession(record) => published(port.end_session(*record).await),
            Cmd::PutAccount(spend) => published(port.put_account(*spend).await),
            Cmd::Usage(reply) => {
                let _ = reply.send(UsageSource::Report(crate::usage::report_from(port.usage())));
            }
            Cmd::Accounts(reply) => {
                let _ = reply.send(Remote::Records(port.accounts()));
            }
            Cmd::Close { deadline, reply } => {
                if shared.publishing {
                    let left = deadline.saturating_duration_since(Instant::now());
                    // Most of what is left for the flush, the rest for the
                    // disconnect, so the reply beats the caller's deadline.
                    let flush_for = left.mul_f64(0.8);
                    flushed(port.flush(flush_for).await, flush_for);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                let _ = tokio::time::timeout(left, port.disconnect()).await;
                let _ = reply.send(());
                return;
            }
            #[cfg(test)]
            Cmd::SignalsBlocked(reply) => {
                let _ = reply.send(signals_blocked());
            }
        }
    }
}

#[cfg(test)]
fn signals_blocked() -> bool {
    // SAFETY: a zeroed sigset_t is valid storage for pthread_sigmask to fill.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        if libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut set) != 0 {
            return false;
        }
        [libc::SIGTERM, libc::SIGINT, libc::SIGHUP]
            .iter()
            .all(|&sig| libc::sigismember(&set, sig) == 1)
    }
}

/// A bus that records what it was asked to do, for tests.
#[cfg(test)]
pub struct RecordingBus {
    /// `None`: a bus that does not publish.
    identity: Option<Identity>,
    /// What `accounts` answers.
    pub remote: Remote,
    /// What `usage` answers.
    pub usage: UsageSource,
    /// What `close` answers.
    pub close_notes: Vec<String>,
    pub calls: Mutex<Vec<Recorded>>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    PutSession(Box<SessionRecord>),
    EndSession(Box<SessionRecord>),
    PutAccount(Box<AccountSpend>),
    Usage,
    Accounts,
    Close,
}

#[cfg(test)]
impl RecordingBus {
    /// A publishing bus writing as `publisher` and `host`.
    pub fn new(publisher: &str, host: &str, remote: Remote) -> RecordingBus {
        RecordingBus {
            identity: Some(Identity {
                publisher: publisher.into(),
                host: host.into(),
            }),
            ..RecordingBus::reading(remote)
        }
    }

    /// A bus that reads the broker and publishes nothing.
    pub fn reading(remote: Remote) -> RecordingBus {
        RecordingBus {
            identity: None,
            remote,
            usage: UsageSource::Unavailable("no usage in this test".into()),
            close_notes: Vec::new(),
            calls: Mutex::default(),
        }
    }

    pub fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }

    /// The levels put, in order.
    pub fn puts(&self) -> Vec<AccountSpend> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Recorded::PutAccount(spend) => Some(*spend),
                _ => None,
            })
            .collect()
    }

    /// The session records put and ended, in order, each with whether it
    /// was the `end_session`.
    pub fn sessions(&self) -> Vec<(bool, SessionRecord)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Recorded::PutSession(r) => Some((false, *r)),
                Recorded::EndSession(r) => Some((true, *r)),
                _ => None,
            })
            .collect()
    }
}

/// A shared test bus, so a test keeps a handle to what it hands out.
#[cfg(test)]
impl<B: Bus + Send + ?Sized> Bus for Arc<B> {
    fn identity(&self) -> Option<&Identity> {
        (**self).identity()
    }

    fn put_session(&self, record: SessionRecord) {
        (**self).put_session(record)
    }

    fn end_session(&self, record: SessionRecord) {
        (**self).end_session(record)
    }

    fn put_account(&self, spend: AccountSpend) {
        (**self).put_account(spend)
    }

    fn usage(&self) -> UsageSource {
        (**self).usage()
    }

    fn accounts(&self) -> Remote {
        (**self).accounts()
    }

    fn close(&self) -> Vec<String> {
        (**self).close()
    }
}

#[cfg(test)]
impl Bus for RecordingBus {
    fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    fn put_session(&self, record: SessionRecord) {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::PutSession(Box::new(record)));
    }

    fn end_session(&self, record: SessionRecord) {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::EndSession(Box::new(record)));
    }

    fn put_account(&self, spend: AccountSpend) {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::PutAccount(Box::new(spend)));
    }

    fn usage(&self) -> UsageSource {
        self.calls.lock().unwrap().push(Recorded::Usage);
        self.usage.clone()
    }

    fn accounts(&self) -> Remote {
        self.calls.lock().unwrap().push(Recorded::Accounts);
        self.remote.clone()
    }

    fn close(&self) -> Vec<String> {
        self.calls.lock().unwrap().push(Recorded::Close);
        self.close_notes.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_usage_mqtt_core::AccountKind;

    fn me() -> Identity {
        Identity {
            publisher: "ccc".into(),
            host: "atlas".into(),
        }
    }

    fn level(account: &str, usd: f64) -> AccountSpend {
        AccountSpend::new(
            account,
            AccountKind::ApiKey,
            "ccc",
            "atlas",
            "2026-11",
            usd,
            "2026-11-10T00:00:00Z".parse().unwrap(),
        )
    }

    fn broker_at(port: u16) -> ClientConfig {
        ClientConfig {
            host: "127.0.0.1".into(),
            port,
            tls: false,
            client_id: "ccc-bus-test".into(),
            ..ClientConfig::default()
        }
    }

    fn timeouts(first_read: Duration, flush: Duration) -> Timeouts {
        Timeouts { first_read, flush }
    }

    /// Waits, at most a bounded number of short sleeps, for the bus to die.
    fn wait_dead(bus: &MqttBus, within: Duration) -> bool {
        let step = Duration::from_millis(20);
        for _ in 0..(within.as_millis() / step.as_millis()).max(1) {
            if bus.shared.dead().is_some() {
                return true;
            }
            std::thread::sleep(step);
        }
        bus.shared.dead().is_some()
    }

    #[test]
    fn hostnames_are_made_topic_safe() {
        assert_eq!(sanitise_host("atlas.lan"), "atlas.lan");
        assert_eq!(sanitise_host("my host/1+x"), "my_host_1_x");
        assert_eq!(sanitise_host("hôte"), "h_te");
        assert_eq!(sanitise_host(""), "unknown-host");
        assert!(claude_usage_mqtt_core::is_topic_safe(&system_host()));
    }

    #[test]
    fn a_refused_connection_kills_the_bus_with_one_note() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let t = timeouts(Duration::from_secs(5), Duration::from_secs(1));
        let bus = MqttBus::start(broker_at(port), me(), true, t);
        assert!(wait_dead(&bus, Duration::from_secs(5)));
        assert!(bus.thread_blocks_signals());

        let started = Instant::now();
        bus.put_account(level("team", 1.0));
        match bus.accounts() {
            Remote::Unavailable(why) => assert!(why.contains("could not connect"), "{why}"),
            other => panic!("{other:?}"),
        }
        match bus.usage() {
            UsageSource::Unavailable(why) => assert!(why.contains("could not connect"), "{why}"),
            UsageSource::Report(_) => panic!("a dead bus has no report"),
        }
        let notes = bus.close();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("nothing is published"), "{notes:?}");
    }

    #[test]
    fn a_dead_connection_that_does_not_publish_raises_no_note_and_reads_off() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let t = timeouts(Duration::from_secs(5), Duration::from_secs(1));
        let bus = MqttBus::start(broker_at(port), me(), false, t);
        assert!(wait_dead(&bus, Duration::from_secs(5)));
        assert_eq!(bus.identity(), None);
        match bus.usage() {
            UsageSource::Unavailable(why) => assert!(why.contains("could not connect"), "{why}"),
            UsageSource::Report(_) => panic!("a dead bus has no report"),
        }
        assert_eq!(bus.accounts(), Remote::Off);
        assert_eq!(bus.close(), Vec::<String>::new());
    }

    #[test]
    fn a_silent_broker_kills_the_bus_at_the_first_read_deadline_and_close_is_bounded() {
        // Bound and kept open, never accepted: the connect gets no ConnAck.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Instant::now();
        let t = timeouts(Duration::from_millis(200), Duration::from_millis(300));
        let bus = MqttBus::start(broker_at(port), me(), true, t);
        assert!(wait_dead(&bus, Duration::from_secs(1)));
        assert!(started.elapsed() < Duration::from_secs(1));
        let notes = bus.close();
        assert!(notes[0].contains("within 200 ms"), "{notes:?}");

        // Closed while still connecting: back within the flush timeout.
        let t = timeouts(Duration::from_secs(3), Duration::from_millis(300));
        let bus = MqttBus::start(broker_at(port), me(), true, t);
        let started = Instant::now();
        let notes = bus.close();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(450), "{took:?}");
        assert!(notes[0].contains("did not finish publishing"), "{notes:?}");
        drop(listener);
    }

    #[test]
    fn a_bus_that_does_not_publish_closes_at_once_while_still_connecting() {
        // Bound and kept open, never accepted: the connect gets no ConnAck.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let t = timeouts(Duration::from_secs(3), Duration::from_millis(500));
        let bus = MqttBus::start(broker_at(port), me(), false, t);
        let started = Instant::now();
        let notes = bus.close();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(200), "{took:?}");
        assert_eq!(notes, Vec::<String>::new());
        drop(bus);
        drop(listener);
    }

    #[test]
    fn reads_sent_while_the_connect_is_pending_get_its_failure() {
        // Bound and kept open, never accepted: the connect gets no ConnAck.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let t = timeouts(Duration::from_millis(200), Duration::from_secs(3));
        for publishing in [true, false] {
            let bus = MqttBus::start(broker_at(port), me(), publishing, t);
            let started = Instant::now();
            // Both reads are queued on the thread before the connect fails.
            let (usage, accounts) = std::thread::scope(|s| {
                let usage = s.spawn(|| bus.usage());
                let accounts = s.spawn(|| bus.accounts());
                (usage.join().unwrap(), accounts.join().unwrap())
            });
            let took = started.elapsed();
            match usage {
                UsageSource::Unavailable(why) => {
                    assert!(
                        why.contains("did not connect to the broker within 200 ms"),
                        "{why}"
                    )
                }
                UsageSource::Report(_) => panic!("a failed connect has no report"),
            }
            assert!(took < Duration::from_millis(1500), "{took:?}");
            let notes = bus.close();
            if publishing {
                match accounts {
                    Remote::Unavailable(why) => assert!(why.contains("within 200 ms"), "{why}"),
                    other => panic!("{other:?}"),
                }
                // The dead note only: the read's answer was the dead reason.
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(notes[0].contains("nothing is published"), "{notes:?}");
            } else {
                assert_eq!(accounts, Remote::Off);
                assert_eq!(notes, Vec::<String>::new());
            }
        }
        drop(listener);
    }

    #[test]
    fn the_connection_caches_accounts_and_usage_and_syncs_only_when_publishing() {
        let broker = ClientConfig {
            topic_prefix: "claude/usage".into(),
            ..broker_at(1883)
        };
        for publishing in [true, false] {
            let cfg = tree_config(broker.clone(), &me(), publishing);
            assert_eq!(
                cfg.filters,
                [
                    "claude/usage/agents/+/+/account/+",
                    "claude/usage/profile/#",
                    "claude/usage/daemon/throttle",
                    "claude/usage/daemon/status",
                ]
            );
            assert_eq!(cfg.ready_topics, ["claude/usage/daemon/status"]);
            assert_eq!(cfg.sync, publishing);
            assert_eq!(
                (cfg.publisher.as_str(), cfg.host.as_str()),
                ("ccc", "atlas")
            );
        }
    }

    type Log = Arc<Mutex<Vec<String>>>;

    /// A broker stand-in behind the real bus thread.
    struct FakePort {
        log: Log,
        refuse: Option<String>,
        /// The cache's account records.
        records: Vec<AccountSpend>,
        /// The cache's usage events.
        events: Vec<Event>,
        /// The first view is complete once this is `true`; a dropped sender
        /// never completes it.
        ready: tokio::sync::watch::Receiver<bool>,
        /// How long every cache read blocks the bus thread.
        stall: Duration,
    }

    impl Port for FakePort {
        async fn put_session(&self, record: SessionRecord) -> Result<(), TreeError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("session {}", record.id));
            Ok(())
        }

        async fn end_session(&self, record: SessionRecord) -> Result<(), TreeError> {
            self.log.lock().unwrap().push(format!("end {}", record.id));
            Ok(())
        }

        async fn put_account(&self, spend: AccountSpend) -> Result<(), TreeError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("put {} {}", spend.account, spend.usd));
            Ok(())
        }

        async fn flush(&self, _: Duration) -> Result<(), TreeError> {
            self.log.lock().unwrap().push("flush".into());
            match &self.refuse {
                Some(reason) => Err(TreeError::Refused {
                    reason: reason.clone(),
                }),
                None => Ok(()),
            }
        }

        async fn ready(&self) {
            let mut ready = self.ready.clone();
            if ready.wait_for(|r| *r).await.is_err() {
                std::future::pending::<()>().await;
            }
        }

        fn usage(&self) -> Vec<Event> {
            self.log.lock().unwrap().push("usage".into());
            std::thread::sleep(self.stall);
            self.events.clone()
        }

        fn accounts(&self) -> Vec<AccountSpend> {
            self.log.lock().unwrap().push("accounts".into());
            std::thread::sleep(self.stall);
            self.records.clone()
        }

        async fn disconnect(&self) {
            self.log.lock().unwrap().push("disconnect".into());
        }
    }

    impl FakePort {
        /// A port whose first view is complete from the start.
        fn new(records: Vec<AccountSpend>) -> (FakePort, Log) {
            let log = Log::default();
            let (tx, ready) = tokio::sync::watch::channel(true);
            // The value stays readable with the sender gone; only a wait for
            // a change would see the drop, and `true` needs none.
            drop(tx);
            let port = FakePort {
                log: Arc::clone(&log),
                refuse: None,
                records,
                events: Vec::new(),
                ready,
                stall: Duration::ZERO,
            };
            (port, log)
        }
    }

    fn start_fake(port: FakePort, publishing: bool, t: Timeouts) -> MqttBus {
        MqttBus::start_with(
            me(),
            publishing,
            "claude/usage".into(),
            t,
            move || async move { Ok::<_, TreeError>(port) },
        )
    }

    fn roomy() -> Timeouts {
        timeouts(Duration::from_secs(5), Duration::from_secs(5))
    }

    fn other_host(usd: f64) -> AccountSpend {
        AccountSpend::new(
            "team",
            AccountKind::ApiKey,
            "ccc",
            "zeus",
            "2026-11",
            usd,
            "2026-11-10T00:00:00Z".parse().unwrap(),
        )
    }

    fn status(text: &str) -> Event {
        Event::DaemonStatus(text.into())
    }

    #[test]
    fn the_first_read_waits_for_the_first_view_and_a_later_read_does_not() {
        let (mut port, _log) = FakePort::new(vec![other_host(40.0)]);
        let (ready, rx) = tokio::sync::watch::channel(false);
        port.ready = rx;
        port.events = vec![status("online")];
        let bus = Arc::new(start_fake(port, true, roomy()));

        let (done, first) = std_mpsc::channel();
        let reader = Arc::clone(&bus);
        std::thread::spawn(move || {
            let _ = done.send(reader.usage());
        });
        assert!(
            first.recv_timeout(Duration::from_millis(200)).is_err(),
            "the first read must wait for the first view"
        );
        ready.send(true).unwrap();
        match first.recv_timeout(Duration::from_secs(2)).unwrap() {
            UsageSource::Report(report) => {
                assert_eq!(report.daemon_status.as_deref(), Some("online"))
            }
            UsageSource::Unavailable(why) => panic!("{why}"),
        }

        // The view is no longer complete, and a later read still answers at
        // once: only the first read waits.
        ready.send(false).unwrap();
        let started = Instant::now();
        assert_eq!(bus.accounts(), Remote::Records(vec![other_host(40.0)]));
        assert!(started.elapsed() < Duration::from_millis(500));
        // A view complete before the deadline raises no note.
        assert_eq!(bus.close(), Vec::<String>::new());
    }

    #[test]
    fn a_view_never_completed_is_read_at_the_deadline_with_one_note() {
        let (mut port, _log) = FakePort::new(vec![other_host(40.0)]);
        let (ready, rx) = tokio::sync::watch::channel(false);
        port.ready = rx;
        let t = timeouts(Duration::from_millis(300), Duration::from_secs(5));
        let opened = Instant::now();
        let bus = start_fake(port, true, t);

        assert_eq!(bus.accounts(), Remote::Records(vec![other_host(40.0)]));
        let took = opened.elapsed();
        assert!(took >= Duration::from_millis(250), "{took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
        let started = Instant::now();
        assert!(matches!(bus.usage(), UsageSource::Report(_)));
        assert!(started.elapsed() < Duration::from_millis(500));

        let notes = bus.close();
        assert_eq!(
            notes,
            ["the broker's retained data was still arriving after `[mqtt] timeout_ms` (300 ms); reads used what had arrived"]
        );
        drop(ready);
    }

    #[test]
    fn a_bus_that_does_not_publish_reads_the_cache_and_sends_nothing() {
        let (mut port, log) = FakePort::new(vec![other_host(40.0)]);
        port.events = vec![status("offline")];
        let bus = start_fake(port, false, roomy());
        assert_eq!(bus.identity(), None);
        bus.put_account(level("team", 1.0));
        bus.put_session(SessionRecord::running("inv-1", "ccc", "atlas", now()));
        assert_eq!(bus.accounts(), Remote::Records(vec![other_host(40.0)]));
        match bus.usage() {
            UsageSource::Report(report) => assert!(!report.daemon_online()),
            UsageSource::Unavailable(why) => panic!("{why}"),
        }
        assert_eq!(bus.close(), Vec::<String>::new());
        assert_eq!(*log.lock().unwrap(), ["accounts", "usage", "disconnect"]);
    }

    #[test]
    fn a_read_the_bus_thread_does_not_answer_in_time_is_one_note() {
        for publishing in [true, false] {
            let (mut port, _log) = FakePort::new(Vec::new());
            port.stall = Duration::from_millis(400);
            let t = timeouts(Duration::from_millis(50), Duration::from_millis(100));
            let bus = start_fake(port, publishing, t);
            for _ in 0..2 {
                let remote = bus.accounts();
                if publishing {
                    match remote {
                        Remote::Unavailable(why) => {
                            assert!(why.starts_with("the broker did not answer within"), "{why}")
                        }
                        other => panic!("{other:?}"),
                    }
                } else {
                    assert_eq!(remote, Remote::Off);
                }
            }
            let notes = bus.close();
            let unread: Vec<_> = notes
                .iter()
                .filter(|n| {
                    n.starts_with(
                        "account spend not read from the broker: the broker did not answer",
                    )
                })
                .collect();
            assert_eq!(unread.len(), 1, "publishing {publishing}: {notes:?}");
        }
    }

    #[test]
    fn publishes_reach_the_client_in_order_and_reads_put_nothing() {
        let (port, log) = FakePort::new(vec![other_host(40.0)]);
        let bus = start_fake(port, true, roomy());
        bus.put_account(level("team", 1.5));
        bus.put_account(level("lab", 0.0));
        assert_eq!(bus.accounts(), Remote::Records(vec![other_host(40.0)]));
        bus.put_account(level("team", 2.0));
        let record = SessionRecord::running("inv-1", "ccc", "atlas", now());
        bus.put_session(record.clone());
        bus.end_session(record);
        assert_eq!(bus.close(), Vec::<String>::new());
        assert_eq!(
            *log.lock().unwrap(),
            [
                "put team 1.5",
                "put lab 0",
                "accounts",
                "put team 2",
                "session inv-1",
                "end inv-1",
                "flush",
                "disconnect"
            ]
        );
    }

    #[test]
    fn a_refused_publish_is_one_acl_note_and_the_read_still_runs() {
        let (mut port, log) = FakePort::new(Vec::new());
        port.refuse = Some("NotAuthorized".into());
        let bus = start_fake(port, true, roomy());
        for _ in 0..2 {
            bus.put_account(level("team", 1.0));
            assert_eq!(bus.accounts(), Remote::Records(Vec::new()));
        }
        let notes = bus.close();
        assert_eq!(
            notes,
            ["the broker refused a publish (NotAuthorized); check the ACL for claude/usage/agents/ccc/#"]
        );
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|l| *l == "accounts")
                .count(),
            2
        );
    }

    fn lineage(trace: &str, parent: Option<&str>) -> Lineage {
        Lineage {
            trace_id: trace.into(),
            invocation_id: "inv-1".into(),
            parent: parent.map(str::to_string),
            index_policy: crate::audit::IndexPolicy::Append,
        }
    }

    fn start(prompt: Option<&str>) -> StartPayload {
        StartPayload {
            cache_ttl_arg: None,
            prior_trace: None,
            prior_inv: None,
            pid: 4242,
            cmd: crate::audit::Command::Resume,
            agent: None,
            session: None,
            cwd_arg: None,
            profile_arg: None,
            harness_arg: None,
            json: false,
            prompt_source: None,
            prompt_file: None,
            prompt: prompt.map(str::to_string),
            passthrough: vec![],
            fork: false,
        }
    }

    fn now() -> Timestamp {
        "2026-11-10T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn the_record_takes_its_tree_from_the_lineage() {
        let me = me();
        let cases = [
            // No inherited lineage: the trace is the invocation's own id.
            (lineage("inv-1", None), Some("inv-1"), None),
            // Trace-only: the grouping comes from outside, no parent.
            (lineage("outside", None), Some("outside"), None),
            // Trace and parent inherited from a parent invocation.
            (lineage("tr", Some("inv-0")), Some("tr"), Some("inv-0")),
        ];
        for (lineage, root, parent) in cases {
            let live = Live::new(Some(&me), &lineage, &start(None), "/a.toml", 0, now());
            let record = live.record().unwrap();
            assert_eq!(record.id, "inv-1");
            assert_eq!(record.root.as_deref(), root);
            assert_eq!(record.parent.as_deref(), parent);
            assert_eq!(record.pid, Some(4242));
            assert_eq!(record.meta["cmd"], "resume");
            assert_eq!(record.meta["agents_config"], "/a.toml");
        }
        let off = Live::new(None, &lineage("inv-1", None), &start(None), "/a", 0, now());
        assert!(off.record().is_none());
    }

    #[test]
    fn the_title_is_the_prompt_cut_on_a_character_boundary_and_absent_at_zero() {
        let title = |prompt: &str, n: usize| {
            Live::new(
                Some(&me()),
                &lineage("t", None),
                &start(Some(prompt)),
                "/a",
                n,
                now(),
            )
            .record()
            .unwrap()
            .title
        };
        assert_eq!(title("résumé the plan", 0), None);
        assert_eq!(title("résumé the plan", 2).as_deref(), Some("ré"));
        assert_eq!(title("日本語のテキスト", 3).as_deref(), Some("日本語"));
        assert_eq!(title("short", 50).as_deref(), Some("short"));
    }

    #[test]
    fn a_spawn_sets_the_resolved_fields_and_drops_the_account_of_a_codex_turn() {
        let bus = RecordingBus::new("ccc", "atlas", Remote::Off);
        let live = Live::new(
            Some(&me()),
            &lineage("t", None),
            &start(None),
            "/a",
            0,
            now(),
        );
        let spawn = |harness, profile: Option<&str>, auth| SpawnPayload {
            cache_ttl: None,
            subagent_cache_ttl: None,
            harness,
            model: "m".into(),
            effort: Some(crate::config::Effort::High),
            profile: profile.map(str::to_string),
            auth,
            sandbox: crate::agents::Sandbox::ReadOnly,
            tools: None,
            disallowed_tools: None,
            allowed_mcp_servers: None,
            agent: Some("explorer".into()),
            cwd: "/work".into(),
            session: Some("s-1".into()),
            selection_notes: vec![],
            goose_policy: None,
        };
        live.spawned(
            &bus,
            &spawn(
                crate::config::Harness::Claude,
                Some("team03"),
                Some(ClaudeAuth::Token),
            ),
            now(),
        );
        live.spawned(
            &bus,
            &spawn(crate::config::Harness::Codex, None, None),
            now(),
        );
        let puts = bus.sessions();
        let (claude, codex) = (&puts[0].1, &puts[1].1);
        assert_eq!(claude.account.as_deref(), Some("team03"));
        assert_eq!(claude.account_kind, Some(AccountKind::Subscription));
        assert_eq!(claude.meta["auth"], "token");
        assert_eq!(claude.meta["effort"], "high");
        assert_eq!(codex.harness.as_deref(), Some("codex"));
        assert_eq!(
            (codex.account.as_ref(), codex.account_kind.as_ref()),
            (None, None)
        );
        assert!(!codex.meta.contains_key("auth"));
        assert_eq!(codex.session.as_deref(), Some("s-1"));

        // No cost reported, or a nonsensical one, leaves cost_usd absent.
        live.charged(&bus, None, now());
        live.charged(&bus, Some(f64::NAN), now());
        assert_eq!(bus.sessions().len(), 2);
        live.charged(&bus, Some(0.5), now());
        live.charged(&bus, Some(0.25), now());
        assert_eq!(bus.sessions().last().unwrap().1.cost_usd, Some(0.75));

        let end = EndPayload {
            exit: Some(3),
            signal: Some(15),
            session: None,
            result: None,
            error: Some("terminated".into()),
            warnings: vec![],
            native: None,
            turns: Some(2),
        };
        let later: Timestamp = "2026-11-10T12:00:01.5Z".parse().unwrap();
        live.ended(&bus, &end, later);
        let (is_end, ended) = bus.sessions().pop().unwrap();
        assert!(is_end);
        assert_eq!(ended.state, SessionState::Ended);
        assert_eq!(ended.ok, Some(false));
        assert_eq!(ended.duration_ms, Some(1500));
        assert_eq!(ended.ended_at, Some(later));
        assert_eq!(ended.session.as_deref(), Some("s-1"));
        assert_eq!(
            (ended.meta["exit"].clone(), ended.meta["turns"].clone()),
            (3.into(), 2.into())
        );
    }

    #[test]
    fn the_no_op_bus_is_off() {
        let bus = NoBus;
        assert!(bus.identity().is_none());
        bus.put_account(level("team", 1.0));
        assert_eq!(bus.accounts(), Remote::Off);
        assert!(matches!(bus.usage(), UsageSource::Unavailable(_)));
        assert!(bus.close().is_empty());
    }

    fn no_home() -> std::collections::BTreeMap<String, String> {
        [("HOME".to_string(), "/nonexistent-home".to_string())]
            .into_iter()
            .collect()
    }

    #[test]
    fn a_bus_off_with_nothing_to_select_is_the_no_op_and_otherwise_reads() {
        let env = no_home();
        let mut cfg = Config::default();
        cfg.bus.host = Some("atlas".into());
        cfg.mqtt.config = Some("/nonexistent/client.toml".into());
        // Nothing reads the broker: no connection at all.
        let bus = open(&cfg, &env, "ccc-x".into());
        match bus.usage() {
            UsageSource::Unavailable(why) => assert_eq!(why, "no broker connection is open"),
            UsageSource::Report(_) => panic!("the no-op has no report"),
        }

        // Profiles, or API keys alone, make a bus that reads and does not
        // publish. These broker settings cannot resolve, so it is dead from
        // the start, says why on a read, reads accounts as off and raises no
        // note.
        let with_profiles = {
            let mut cfg = cfg.clone();
            cfg.claude.profiles = vec!["team01".into()];
            cfg
        };
        let with_keys = {
            let mut cfg = cfg.clone();
            cfg.claude.api_keys.insert(
                "team".into(),
                crate::config::ApiKeyConfig::new("/k", 100.0, &["*"]),
            );
            cfg
        };
        for cfg in [with_profiles, with_keys] {
            let bus = open(&cfg, &env, "ccc-x".into());
            assert!(bus.identity().is_none());
            match bus.usage() {
                UsageSource::Unavailable(why) => {
                    assert!(why.contains("no broker settings"), "{why}")
                }
                UsageSource::Report(_) => panic!("a dead bus has no report"),
            }
            assert_eq!(bus.accounts(), Remote::Off);
            assert_eq!(bus.close(), Vec::<String>::new());
        }
    }

    #[test]
    fn missing_broker_settings_kill_a_publishing_bus_with_one_note() {
        let env = no_home();
        let mut cfg = Config::default();
        cfg.bus.enabled = true;
        cfg.bus.host = Some("atlas".into());
        cfg.mqtt.config = Some("/nonexistent/client.toml".into());
        let bus = open(&cfg, &env, "ccc-x".into());
        assert_eq!(bus.identity(), Some(&me()));
        match bus.accounts() {
            Remote::Unavailable(why) => assert!(why.contains("no broker settings"), "{why}"),
            other => panic!("{other:?}"),
        }
        let notes = bus.close();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("no broker settings"), "{notes:?}");
        assert!(notes[0].contains("nothing is published"), "{notes:?}");
    }

    #[test]
    fn records_are_read_as_the_configured_identity_with_the_bus_on_or_off() {
        let mut cfg = Config::default();
        cfg.bus.publisher = "ccc-lab".into();
        cfg.bus.host = Some("atlas".into());
        for enabled in [false, true] {
            cfg.bus.enabled = enabled;
            assert_eq!(
                identity_of(&cfg),
                Identity {
                    publisher: "ccc-lab".into(),
                    host: "atlas".into()
                }
            );
        }
        cfg.bus.host = None;
        assert_eq!(identity_of(&cfg).host, system_host());
    }
}
