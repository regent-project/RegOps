//! Desired state from regency and work from regency (`[Regency]`
//! `state_source = "Regency"`, `accept_tasks`).
//!
//! - **State:** the agent gateway streams the assignments selecting this
//!   host (`WatchDesiredState`). The last state received is kept on disk
//!   and applied while regency is unreachable; each assignment is a pass of
//!   its own, reported with its assignment and revision.
//!   The runbooks an assignment's attributes name come with it.
//! - **Channel:** regency's tasks (ad hoc runs, schedules, REPL, runbook
//!   runs) come on a long-lived `Channel` with the runbooks they need, run
//!   here as `RegentTask`s, and their reports go through the spool like a
//!   pass's. Work is remembered by key for a day,
//!   so a task sent twice runs once. A task's `From: Runner` runbooks are
//!   asked of the runner that sent it (`RunnerRunbook`), whose answer
//!   (`RunnerRunbookDone`) comes back on the channel; an Apply uses the
//!   remediation counts regency sent with it.
//! - **Raw REPL commands** (`accept_raw`) run on localhost in a PTY, without
//!   the host lock; their output goes back as it comes (`RawOutput`), then
//!   how they ended (`RawDone`). Nothing is spooled: the runner that sent
//!   one builds its report.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regent_sdk::engine::EngineState;
use regent_sdk::hosts::managed_host::ManagedHostBuilder;
use regent_sdk::hosts::raw::{PtySize, RawOptions, RawResult};
use regent_sdk::hosts::transports::{Connection, TargetUser};
use regent_sdk::proto::grpc::reporting::reporting_client::ReportingClient;
use regent_sdk::proto::{
    AgentMessage, DesiredStateUpdate, GatewayMessage, ReporterInfo, RunRaw,
    WatchDesiredStateRequest,
};
use regent_sdk::runbook::{
    RemediationHistory, RunFrom, RunbookReport, RunbookTrigger, RunnerDelegate,
    RunnerRunbookRequest,
};
use regent_sdk::task::{CancellationToken, Mode, RegentTaskReport};
use regent_sdk::{RegentError, Runbook, RunbookCall};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tracing::{debug, error, info, warn};

use crate::config::{RegOpsConfig, RegencyConfig};
use crate::reporting::{Reporter, StateSource, tls};
use crate::run::{TaskRun, log_outcome, run_task_with};

/// How long a task key is remembered after it is done.
const KEY_MEMORY: Duration = Duration::from_secs(24 * 3600);
const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// Runbooks come with their files: over the default 4 MB for a few of them.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Raw output sent in one `RawOutput` at most.
const RAW_CHUNK: usize = 32 * 1024;
/// After an interrupt, how long a raw command has to end.
const RAW_INTERRUPT_GRACE: Duration = Duration::from_secs(5);

/// The desired state regency sent last (`state_file`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredState {
    pub effective_revision: String,
    pub assignments: Vec<StoredAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<StoredPause>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredAssignment {
    pub assignment: String,
    pub revision: String,
    /// `EngineState`, regent-sdk serde JSON.
    pub engine_state: serde_json::Value,
    /// The runbooks its attributes name, regent-sdk serde JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runbooks: Vec<serde_json::Value>,
}

impl StoredAssignment {
    pub fn runbooks(&self) -> Result<Vec<Runbook>, String> {
        self.runbooks
            .iter()
            .map(|runbook| serde_json::from_value(runbook.clone()).map_err(|e| e.to_string()))
            .collect()
    }
}

/// Runbooks sent by regency (`runbooks_json`: none when empty).
fn decode_runbooks(json: &str) -> Result<Vec<Runbook>, String> {
    if json.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(json).map_err(|e| format!("runbooks: {e}"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredPause {
    pub reason: String,
    pub by: String,
    /// Unix seconds; `None`: until resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

impl StoredPause {
    pub fn is_active(&self, now: i64) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

impl StoredState {
    /// The state of an update. An assignment this regent-sdk cannot decode
    /// keeps its previous state (`previous`), if any, and is returned in
    /// the second list with the reason.
    pub fn from_update(
        update: &DesiredStateUpdate,
        previous: Option<&StoredState>,
    ) -> (Self, Vec<(String, String, String)>) {
        let mut assignments = Vec::new();
        let mut not_understood = Vec::new();
        for assignment in update.assignments() {
            let reference = assignment.assignment().to_string();
            let revision = assignment.revision().to_string();
            let json = assignment.engine_state_json().to_string();
            let runbooks_json = assignment.runbooks_json().to_string();
            let decoded = serde_json::from_str::<EngineState>(&json)
                .and_then(|_| serde_json::from_str::<serde_json::Value>(&json))
                .map_err(|e| e.to_string())
                .and_then(|engine_state| {
                    let runbooks = decode_runbooks(&runbooks_json)?
                        .iter()
                        .map(|runbook| serde_json::to_value(runbook).map_err(|e| e.to_string()))
                        .collect::<Result<Vec<_>, String>>()?;
                    Ok((engine_state, runbooks))
                });
            match decoded {
                Ok((engine_state, runbooks)) => assignments.push(StoredAssignment {
                    assignment: reference,
                    revision,
                    engine_state,
                    runbooks,
                }),
                Err(reason) => {
                    if let Some(kept) = previous
                        .into_iter()
                        .flat_map(|p| &p.assignments)
                        .find(|a| a.assignment == reference)
                    {
                        assignments.push(kept.clone());
                    }
                    not_understood.push((reference, revision, reason));
                }
            }
        }
        let pause = update.has_pause().then(|| {
            let pause = update.pause();
            StoredPause {
                reason: pause.reason().to_string(),
                by: pause.by().to_string(),
                until: Some(pause.until()).filter(|until| *until > 0),
            }
        });
        (
            Self {
                effective_revision: update.effective_revision().to_string(),
                assignments,
                pause,
            },
            not_understood,
        )
    }
}

/// The stored state and its file.
pub struct Store {
    path: String,
    current: watch::Sender<Option<StoredState>>,
}

impl Store {
    /// Load the last state (a missing or unreadable file: none yet).
    pub fn open(path: &str) -> Arc<Self> {
        let state = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<StoredState>(&bytes) {
                Ok(state) => Some(state),
                Err(e) => {
                    warn!(path, error = %e, "Unreadable stored desired state ignored");
                    None
                }
            },
            Err(_) => None,
        };
        if let Some(state) = &state {
            info!(
                revision = %state.effective_revision,
                assignments = state.assignments.len(),
                "Applying the last desired state received from regency until it answers"
            );
        }
        Arc::new(Self {
            path: path.to_string(),
            current: watch::channel(state).0,
        })
    }

    pub fn get(&self) -> Option<StoredState> {
        self.current.borrow().clone()
    }

    fn save(&self, state: StoredState) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
        let path = std::path::Path::new(&self.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, path))
            .map_err(|e| format!("Failed to write {}: {e}", self.path))?;
        self.current.send_replace(Some(state));
        Ok(())
    }
}

fn reporter_info() -> ReporterInfo {
    let mut reporter = ReporterInfo::new();
    reporter.set_agent("regops");
    reporter.set_agent_version(env!("CARGO_PKG_VERSION"));
    reporter.set_sdk_version(regent_sdk::VERSION);
    reporter
}

fn backoff(delay: Duration) -> Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_millis()))
        .unwrap_or(0);
    delay + Duration::from_millis(jitter % (delay.as_millis() as u64 / 4 + 1))
}

/// Follow the desired state regency streams, forever.
pub async fn watch_state(
    config: RegencyConfig,
    host_id: String,
    store: Arc<Store>,
    reporter: Arc<Reporter>,
) {
    let mut delay = RECONNECT_MIN;
    loop {
        let started = Instant::now();
        let result = async {
            let identity = tls::client_identity(&config, &host_id).await?;
            let channel = tls::channel_with_timeout(&config, Some(identity), None).await?;
            let mut request = WatchDesiredStateRequest::new();
            if let Some(state) = store.get() {
                request.set_effective_revision(state.effective_revision.as_str());
            }
            let mut reporter_info = reporter_info();
            for (key, value) in &config.labels {
                reporter_info
                    .labels_mut()
                    .insert(key.as_str(), value.as_str());
            }
            request.set_reporter(reporter_info);
            let mut stream = ReportingClient::new(channel)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .watch_desired_state(request)
                .await
                .map_err(|s| format!("{} ({:?})", s.message(), s.code()))?
                .into_inner();
            info!("Following the desired state regency sends");
            while let Some(update) = stream
                .message()
                .await
                .map_err(|s| format!("{} ({:?})", s.message(), s.code()))?
            {
                apply_update(&update, &store, &reporter, &host_id);
            }
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => info!("regency ended the desired state stream; reconnecting"),
            Err(details) => warn!(
                details,
                "Desired state stream from regency lost; reconnecting"
            ),
        }
        if started.elapsed() > RECONNECT_MAX {
            delay = RECONNECT_MIN;
        }
        tokio::time::sleep(backoff(delay)).await;
        delay = (delay * 2).min(RECONNECT_MAX);
    }
}

fn apply_update(update: &DesiredStateUpdate, store: &Store, reporter: &Reporter, host_id: &str) {
    let previous = store.get();
    let (state, not_understood) = StoredState::from_update(update, previous.as_ref());
    for (assignment, revision, reason) in not_understood {
        // shown in regency: this host needs a newer regops
        error!(
            assignment,
            reason, "Desired state not understood by this regops, keeping the previous one"
        );
        let now = chrono::Utc::now();
        let result = RegentTaskReport::from(
            format!("state:{host_id}:{assignment}:{revision}"),
            host_id.to_string(),
            Mode::Assess,
            now,
            now,
            Err(RegentError::StateNotUnderstood(format!(
                "regops {} (regent-sdk {}): {reason}",
                env!("CARGO_PKG_VERSION"),
                regent_sdk::VERSION
            ))),
        );
        let source = StateSource {
            assignment: Some((assignment, revision)),
            ..StateSource::default()
        };
        if let Err(details) = reporter.record(&result, &source, None) {
            warn!(details, "Failed to spool the report");
        }
    }
    info!(
        revision = %state.effective_revision,
        assignments = state.assignments.len(),
        paused = state.pause.is_some(),
        "Desired state received from regency"
    );
    if let Err(details) = store.save(state) {
        error!(details, "Failed to keep the desired state");
    }
}

/// One pass per assignment of the stored state (none yet: nothing to do).
pub async fn regency_pass(
    config: &RegOpsConfig,
    host_id: &str,
    store: &Store,
    reporter: &Reporter,
) -> Result<(), String> {
    let Some(state) = store.get() else {
        info!("No desired state received from regency yet, nothing to apply");
        return Ok(());
    };
    let now = chrono::Utc::now().timestamp();
    let pause = state.pause.as_ref().filter(|p| p.is_active(now));
    for assignment in &state.assignments {
        let engine_state: EngineState = serde_json::from_value(assignment.engine_state.clone())
            .map_err(|e| format!("Stored state of {} unreadable: {e}", assignment.assignment))?;
        let runbooks = assignment.runbooks().map_err(|e| {
            format!(
                "Stored runbooks of {} unreadable: {e}",
                assignment.assignment
            )
        })?;
        let mut run = TaskRun {
            runbooks,
            counts: Some(assignment.assignment.clone()),
            ..TaskRun::pass(config)
        };
        if let Some(pause) = pause
            && run.mode == Mode::Apply
        {
            // like a scheduled Apply on a paused host: only its drift shows
            info!(assignment = %assignment.assignment, reason = %pause.reason, by = %pause.by, "Host paused in regency: assessing only");
            run.mode = Mode::Assess;
        }
        let (result, run_log) =
            run_task_with(config, host_id, engine_state, Some(reporter), run).await;
        log_outcome(&result);
        let source = StateSource {
            assignment: Some((assignment.assignment.clone(), assignment.revision.clone())),
            desired_state_json: Some(assignment.engine_state.to_string()),
            ..StateSource::default()
        };
        reporter.record(&result, &source, run_log.as_ref())?;
    }
    Ok(())
}

/// Work keys in progress and done (a task sent twice runs once).
#[derive(Default)]
struct Memory {
    running: HashMap<String, CancellationToken>,
    done: HashMap<String, Instant>,
    /// Raw commands received (never run twice, never announced as done:
    /// they have no report).
    raw: HashMap<String, Instant>,
}

impl Memory {
    fn forget_old(&mut self) {
        self.done.retain(|_, at| at.elapsed() < KEY_MEMORY);
        self.raw.retain(|_, at| at.elapsed() < KEY_MEMORY);
    }
}

struct Channel {
    config: RegOpsConfig,
    regency: RegencyConfig,
    host_id: String,
    reporter: Arc<Reporter>,
    memory: Mutex<Memory>,
    /// The open channel's sender (`None` between connections: answers then
    /// go with the next `Hello`).
    out: Mutex<Option<mpsc::Sender<AgentMessage>>>,
    slots: Arc<Semaphore>,
    /// `RunnerRunbook`s waiting for their answer, by request id (dropped
    /// with the connection: the runner that would answer is gone).
    asked: Mutex<HashMap<u64, (String, oneshot::Sender<RunbookReport>)>>,
    next_request: AtomicU64,
}

/// Keep the agent channel open, forever.
pub async fn serve_channel(
    config: RegOpsConfig,
    regency: RegencyConfig,
    host_id: String,
    reporter: Arc<Reporter>,
) {
    if regency.accept_raw && !regency.accept_tasks {
        warn!(
            "accept_raw has no effect without accept_tasks: regency sends work only to agents accepting tasks"
        );
    }
    let slots = Arc::new(Semaphore::new(regency.task_concurrency.max(1) as usize));
    let channel = Arc::new(Channel {
        config,
        regency,
        host_id,
        reporter,
        memory: Mutex::default(),
        out: Mutex::default(),
        slots,
        asked: Mutex::default(),
        next_request: AtomicU64::new(1),
    });
    let mut delay = RECONNECT_MIN;
    loop {
        let started = Instant::now();
        match channel.clone().session().await {
            Ok(()) => info!("regency closed the agent channel; reconnecting"),
            Err(details) => warn!(details, "Agent channel to regency lost; reconnecting"),
        }
        *channel.out.lock().expect("out lock") = None;
        channel.asked.lock().expect("asked lock").clear();
        if started.elapsed() > RECONNECT_MAX {
            delay = RECONNECT_MIN;
        }
        tokio::time::sleep(backoff(delay)).await;
        delay = (delay * 2).min(RECONNECT_MAX);
    }
}

/// What a task from regency runs: a desired state, or a runbook on its own
/// (`runbook_json`), with the runbooks either may name.
struct Work {
    state: Option<EngineState>,
    call: Option<RunbookCall>,
    runbooks: Vec<Runbook>,
    history: Option<RemediationHistory>,
}

impl Work {
    fn of(task: regent_sdk::proto::RunTaskView<'_>) -> Result<Self, String> {
        let runbooks = decode_runbooks(&task.runbooks_json().to_string())?;
        let history_json = task.remediation_history_json().to_string();
        let history = match history_json.as_str() {
            "" => None,
            json => {
                Some(serde_json::from_str(json).map_err(|e| format!("remediation counts: {e}"))?)
            }
        };
        let call_json = task.runbook_json().to_string();
        if !call_json.is_empty() {
            let call =
                serde_json::from_str(&call_json).map_err(|e| format!("runbook call: {e}"))?;
            return Ok(Self {
                state: None,
                call: Some(call),
                runbooks,
                history,
            });
        }
        let state = serde_json::from_str(&task.engine_state_json().to_string())
            .map_err(|e| format!("desired state: {e}"))?;
        Ok(Self {
            state: Some(state),
            call: None,
            runbooks,
            history,
        })
    }
}

/// The runner that sent a task, reached back through the channel.
struct ChannelDelegate {
    channel: Arc<Channel>,
    key: String,
    cancel: CancellationToken,
}

impl RunnerDelegate for ChannelDelegate {
    fn run(
        &self,
        request: RunnerRunbookRequest,
    ) -> Pin<Box<dyn Future<Output = RunbookReport> + Send + '_>> {
        Box::pin(self.channel.ask_runner(&self.key, request, &self.cancel))
    }
}

fn accepted(key: &str, already_done: bool) -> AgentMessage {
    let mut accepted = regent_sdk::proto::Accepted::new();
    accepted.set_key(key);
    accepted.set_already_done(already_done);
    let mut message = AgentMessage::new();
    message.set_accepted(accepted);
    message
}

fn refused(key: &str, reason: regent_sdk::proto::refused::Reason, text: &str) -> AgentMessage {
    let mut refused = regent_sdk::proto::Refused::new();
    refused.set_key(key);
    refused.set_reason(reason);
    refused.set_message(text);
    let mut message = AgentMessage::new();
    message.set_refused(refused);
    message
}

fn raw_output(key: &str, seq: u64, data: &[u8]) -> AgentMessage {
    let mut output = regent_sdk::proto::RawOutput::new();
    output.set_key(key);
    output.set_seq(seq);
    output.set_data(data);
    let mut message = AgentMessage::new();
    message.set_raw_output(output);
    message
}

fn raw_done(key: &str, result: &RawResult) -> AgentMessage {
    let mut done = regent_sdk::proto::RawDone::new();
    done.set_key(key);
    done.set_result(result.to_proto());
    let mut message = AgentMessage::new();
    message.set_raw_done(done);
    message
}

/// What a `RunRaw` asks for, as the SDK's options (defaults for what is
/// missing).
fn raw_options(raw: &RunRaw) -> RawOptions {
    let default = RawOptions::default();
    let size = |value: u32, fallback: u16| {
        u16::try_from(value)
            .ok()
            .filter(|v| *v > 0)
            .unwrap_or(fallback)
    };
    RawOptions {
        pty: PtySize {
            cols: size(raw.cols(), default.pty.cols),
            rows: size(raw.rows(), default.pty.rows),
        },
        timeout: match raw.timeout_ms() {
            0 => default.timeout,
            ms => Duration::from_millis(ms),
        },
        interrupt_grace: RAW_INTERRUPT_GRACE,
    }
}

fn done(key: &str) -> AgentMessage {
    let mut done = regent_sdk::proto::Done::new();
    done.set_key(key);
    let mut message = AgentMessage::new();
    message.set_done(done);
    message
}

impl Channel {
    async fn session(self: Arc<Self>) -> Result<(), String> {
        let identity = tls::client_identity(&self.regency, &self.host_id).await?;
        let transport = tls::channel_with_timeout(&self.regency, Some(identity), None).await?;
        let (tx, rx) = mpsc::channel(64);
        let mut hello = regent_sdk::proto::Hello::new();
        hello.set_reporter(reporter_info());
        hello.set_accepts_tasks(self.regency.accept_tasks);
        hello.set_accepts_raw(self.regency.accept_raw);
        hello.set_concurrency(self.regency.task_concurrency);
        {
            let mut memory = self.memory.lock().expect("memory lock");
            memory.forget_old();
            for key in memory.running.keys() {
                hello.in_flight_mut().push(key.as_str());
            }
            for key in memory.done.keys() {
                hello.recently_done_mut().push(key.as_str());
            }
        }
        let mut message = AgentMessage::new();
        message.set_hello(hello);
        tx.send(message).await.map_err(|e| e.to_string())?;
        let mut incoming = ReportingClient::new(transport)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .channel(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .map_err(|s| format!("{} ({:?})", s.message(), s.code()))?
            .into_inner();
        *self.out.lock().expect("out lock") = Some(tx);
        info!(
            accept_tasks = self.regency.accept_tasks,
            accept_raw = self.regency.accept_raw,
            "Agent channel to regency open"
        );
        while let Some(message) = incoming
            .message()
            .await
            .map_err(|s| format!("{} ({:?})", s.message(), s.code()))?
        {
            self.clone().handle(message).await;
        }
        Ok(())
    }

    async fn send(&self, message: AgentMessage) {
        let out = self.out.lock().expect("out lock").clone();
        if let Some(out) = out
            && out.send(message).await.is_err()
        {
            debug!("Agent channel closed, the answer goes with the next Hello");
        }
    }

    /// Ask the runner that sent task `key` to run a `From: Runner` runbook.
    async fn ask_runner(
        &self,
        key: &str,
        request: RunnerRunbookRequest,
        cancel: &CancellationToken,
    ) -> RunbookReport {
        let trigger = match &request.attribute {
            Some(attribute) => RunbookTrigger::Remediation {
                attribute: attribute.name.clone(),
            },
            None => RunbookTrigger::Direct,
        };
        let refuse = |why: &str| {
            RunbookReport::refused(&request.runbook, RunFrom::Runner, trigger.clone(), why)
        };
        let request_json = match serde_json::to_string(&request) {
            Ok(json) => json,
            Err(e) => return refuse(&format!("request not serializable: {e}")),
        };
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.asked
            .lock()
            .expect("asked lock")
            .insert(id, (key.to_string(), tx));
        let mut asked = regent_sdk::proto::RunnerRunbook::new();
        asked.set_key(key);
        asked.set_request_id(id);
        asked.set_request_json(request_json);
        let mut message = AgentMessage::new();
        message.set_runner_runbook(asked);
        let out = self.out.lock().expect("out lock").clone();
        let sent = match out {
            Some(out) => out.send(message).await.is_ok(),
            None => false,
        };
        if !sent {
            self.asked.lock().expect("asked lock").remove(&id);
            return refuse("the agent channel to regency is not open");
        }
        info!(job_id = %key, runbook = %request.runbook, "Runbook asked of the runner");
        // an agent gateway older than regency 0.20.0 drops the request
        tokio::select! {
            answer = rx => match answer {
                Ok(report) => report,
                Err(_) => refuse("the agent channel to regency closed before the runner answered"),
            },
            () = cancel.cancelled() => {
                self.asked.lock().expect("asked lock").remove(&id);
                refuse("the task was cancelled before the runner answered")
            }
        }
    }

    fn runner_answered(&self, answer: regent_sdk::proto::RunnerRunbookDoneView<'_>) {
        let key = answer.key().to_string();
        let mut asked = self.asked.lock().expect("asked lock");
        let Some((asked_key, _)) = asked.get(&answer.request_id()) else {
            debug!(job_id = %key, "Runbook answer for no request in progress");
            return;
        };
        if *asked_key != key {
            warn!(job_id = %key, "Runbook answer naming another task, ignored");
            return;
        }
        let Some((_, tx)) = asked.remove(&answer.request_id()) else {
            return;
        };
        let report = serde_json::from_str(&answer.report_json().to_string()).unwrap_or_else(|e| {
            RunbookReport::refused(
                "",
                RunFrom::Runner,
                RunbookTrigger::Direct,
                format!("unreadable answer of the runner: {e}"),
            )
        });
        let _ = tx.send(report);
    }

    async fn handle(self: Arc<Self>, message: GatewayMessage) {
        use regent_sdk::proto::refused::Reason;
        if message.has_runner_runbook_done() {
            self.runner_answered(message.runner_runbook_done());
            return;
        }
        if message.has_cancel() {
            let key = message.cancel().key().to_string();
            if let Some(token) = self.memory.lock().expect("memory lock").running.get(&key) {
                info!(job_id = %key, "Task cancelled by regency");
                token.cancel();
            }
            return;
        }
        if message.has_run_raw() {
            self.run_raw(message.run_raw().to_owned()).await;
            return;
        }
        if !message.has_run_task() {
            return;
        }
        let task = message.run_task();
        let key = task.key().to_string();
        let (is_done, is_running) = {
            let memory = self.memory.lock().expect("memory lock");
            (
                memory.done.contains_key(&key),
                memory.running.contains_key(&key),
            )
        };
        if is_done {
            self.send(accepted(&key, true)).await;
            self.send(done(&key)).await;
            return;
        }
        if is_running {
            self.send(accepted(&key, false)).await;
            return;
        }
        if !self.regency.accept_tasks {
            self.send(refused(
                &key,
                Reason::NotAllowed,
                "this host does not accept tasks from regency (accept_tasks = false)",
            ))
            .await;
            return;
        }
        let mode = match task.mode().to_string().as_str() {
            "Assess" => Mode::Assess,
            "Apply" => Mode::Apply,
            other => {
                self.send(refused(
                    &key,
                    Reason::Invalid,
                    &format!("unknown mode {other}"),
                ))
                .await;
                return;
            }
        };
        let work = match Work::of(task) {
            Ok(work) => work,
            Err(e) => {
                self.send(refused(
                    &key,
                    Reason::NotUnderstood,
                    &format!(
                        "regops {} (regent-sdk {}) cannot read this task: {e}",
                        env!("CARGO_PKG_VERSION"),
                        regent_sdk::VERSION
                    ),
                ))
                .await;
                return;
            }
        };
        let assignment = Some(task.assignment().to_string())
            .filter(|a| !a.is_empty())
            .map(|a| (a, task.revision().to_string()));
        let live = task.live();
        let cancel = CancellationToken::new();
        self.memory
            .lock()
            .expect("memory lock")
            .running
            .insert(key.clone(), cancel.clone());
        self.send(accepted(&key, false)).await;
        tokio::spawn(async move {
            let _slot = self.slots.clone().acquire_owned().await;
            info!(job_id = %key, ?mode, "Running a task from regency");
            let run = TaskRun {
                mode,
                key: Some(key.clone()),
                cancel: Some(cancel.clone()),
                live,
                runbooks: work.runbooks,
                counts: assignment.as_ref().map(|(name, _revision)| name.clone()),
                call: work.call,
                history: work.history,
                delegate: Some(Arc::new(ChannelDelegate {
                    channel: self.clone(),
                    key: key.clone(),
                    cancel,
                })),
            };
            let state_json = work
                .state
                .as_ref()
                .and_then(|state| serde_json::to_string(state).ok());
            let (result, run_log) = run_task_with(
                &self.config,
                &self.host_id,
                work.state
                    .unwrap_or_else(|| EngineState::Embedded(regent_sdk::DesiredState::new())),
                Some(&self.reporter),
                run,
            )
            .await;
            log_outcome(&result);
            let source = StateSource {
                assignment,
                desired_state_json: state_json,
                ..StateSource::default()
            };
            if let Err(details) = self.reporter.record(&result, &source, run_log.as_ref()) {
                error!(job_id = %key, details, "Failed to spool a task's report");
            }
            // Done = its report is in regency (the runner acks then)
            let retry = Duration::from_secs(self.regency.retry_interval_sec.max(1));
            while let Err(details) = self.reporter.flush().await {
                debug!(job_id = %key, details, "Report not sent yet, retrying");
                tokio::time::sleep(retry).await;
            }
            {
                let mut memory = self.memory.lock().expect("memory lock");
                memory.running.remove(&key);
                memory.done.insert(key.clone(), Instant::now());
            }
            self.send(done(&key)).await;
        });
    }

    /// A raw REPL command (D34): run as typed, in a PTY, without the host
    /// lock (like a person on the host), and without a task slot.
    async fn run_raw(self: Arc<Self>, raw: RunRaw) {
        use regent_sdk::proto::refused::Reason;
        let key = raw.key().to_string();
        {
            let mut memory = self.memory.lock().expect("memory lock");
            memory.forget_old();
            if memory.raw.contains_key(&key) {
                debug!(job_id = %key, "Raw command received twice, run once");
                return;
            }
        }
        if !self.regency.accept_raw {
            self.send(refused(
                &key,
                Reason::NotAllowed,
                "this host does not accept raw commands from regency (accept_raw = false)",
            ))
            .await;
            return;
        }
        let cancel = CancellationToken::new();
        {
            let mut memory = self.memory.lock().expect("memory lock");
            memory.raw.insert(key.clone(), Instant::now());
            memory.running.insert(key.clone(), cancel.clone());
        }
        self.send(accepted(&key, false)).await;
        tokio::spawn(async move {
            info!(job_id = %key, "Running a raw command from regency");
            let result = self.execute_raw(&key, &raw, cancel).await;
            self.memory
                .lock()
                .expect("memory lock")
                .running
                .remove(&key);
            info!(
                job_id = %key,
                outcome = ?result.outcome,
                stopped = ?result.stopped,
                output_bytes = result.output_bytes,
                "Raw command finished"
            );
            self.send(raw_done(&key, &result)).await;
        });
    }

    /// Run `raw` on localhost, its output sent as it comes, up to the
    /// command's output limit (counted beyond it, not sent).
    async fn execute_raw(
        self: &Arc<Self>,
        key: &str,
        raw: &RunRaw,
        cancel: CancellationToken,
    ) -> RawResult {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let limit = match raw.output_max_bytes() {
            0 => u64::MAX,
            limit => limit,
        };
        let forwarder = {
            let channel = self.clone();
            let key = key.to_string();
            tokio::spawn(async move {
                let mut seq = 0u64;
                let mut sent = 0u64;
                while let Some(mut data) = rx.recv().await {
                    while data.len() < RAW_CHUNK {
                        match rx.try_recv() {
                            Ok(more) => data.extend_from_slice(&more),
                            Err(_) => break,
                        }
                    }
                    let room = usize::try_from(limit.saturating_sub(sent)).unwrap_or(usize::MAX);
                    data.truncate(room);
                    if data.is_empty() {
                        continue;
                    }
                    sent += data.len() as u64;
                    seq += 1;
                    channel.send(raw_output(&key, seq, &data)).await;
                }
            })
        };
        let options = raw_options(raw);
        let line = raw.command().to_string();
        let started_at = chrono::Utc::now();
        let builder = ManagedHostBuilder::new(
            &self.host_id,
            "localhost",
            Some(Connection::Localhost(TargetUser::current_user())),
        );
        let result = match builder.build(None).await {
            Ok(mut host) => {
                let result = host
                    .run_raw(
                        &line,
                        &options,
                        &mut |bytes| {
                            let _ = tx.send(bytes.to_vec());
                        },
                        cancel,
                    )
                    .await;
                let _ = host.disconnect().await;
                result
            }
            Err(error) => RawResult {
                host_id: self.host_id.clone(),
                started_at,
                finished_at: chrono::Utc::now(),
                outcome: Err(error),
                stopped: None,
                output_bytes: 0,
                terminal_refused: false,
            },
        };
        drop(tx);
        // every RawOutput goes before the RawDone
        let _ = forwarder.await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(assignments: &[(&str, &str, &str)], pause: Option<i64>) -> DesiredStateUpdate {
        let mut update = DesiredStateUpdate::new();
        update.set_effective_revision("e1");
        for (reference, revision, json) in assignments {
            let mut assignment = regent_sdk::proto::AssignmentState::new();
            assignment.set_assignment(*reference);
            assignment.set_revision(*revision);
            assignment.set_engine_state_json(*json);
            update.assignments_mut().push(assignment);
        }
        if let Some(until) = pause {
            let mut proto = regent_sdk::proto::Pause::new();
            proto.set_reason("hotfix");
            proto.set_by("User::\"alice\"");
            proto.set_until(until);
            update.set_pause(proto);
        }
        update
    }

    const EMPTY: &str = r#"{"Embedded":{"Attributes":[]}}"#;

    #[test]
    fn raw_options_follow_the_request_with_defaults_for_what_is_missing() {
        let mut raw = RunRaw::new();
        let options = raw_options(&raw);
        assert_eq!(options.pty, PtySize::default());
        assert_eq!(options.timeout, RawOptions::default().timeout);
        raw.set_timeout_ms(1500);
        raw.set_rows(50);
        raw.set_cols(200);
        let options = raw_options(&raw);
        assert_eq!(options.timeout, Duration::from_millis(1500));
        assert_eq!(
            options.pty,
            PtySize {
                cols: 200,
                rows: 50
            }
        );
        raw.set_cols(100_000);
        assert_eq!(raw_options(&raw).pty.cols, PtySize::default().cols);
    }

    #[test]
    fn an_assignment_this_regops_cannot_read_keeps_its_last_state() {
        let (first, unknown) = StoredState::from_update(
            &update(&[("git/web", "r1", EMPTY), ("git/db", "d1", EMPTY)], None),
            None,
        );
        assert!(unknown.is_empty());
        assert_eq!(first.assignments.len(), 2);
        let newer = r#"{"Embedded":{"Attributes":[{"Detail":{"FromTheFuture":{}}}]}}"#;
        let (second, unknown) = StoredState::from_update(
            &update(
                &[("git/web", "r2", newer), ("git/db", "d2", EMPTY)],
                Some(0),
            ),
            Some(&first),
        );
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].0, "git/web");
        let revisions: Vec<(&str, &str)> = second
            .assignments
            .iter()
            .map(|a| (a.assignment.as_str(), a.revision.as_str()))
            .collect();
        assert_eq!(revisions, [("git/web", "r1"), ("git/db", "d2")]);
        let pause = second.pause.unwrap();
        assert_eq!(pause.until, None);
        assert!(pause.is_active(i64::MAX));
    }

    const RUNBOOKS: &str =
        r#"[{"Name":"recycle","From":"Host","Actions":[{"Detail":{"Command":{"Cmd":"true"}}}]}]"#;

    #[test]
    fn an_assignment_keeps_the_runbooks_it_names() {
        let with_runbooks = |db_runbooks: &str| {
            let mut update = DesiredStateUpdate::new();
            update.set_effective_revision("e1");
            for (reference, runbooks) in [("git/web", RUNBOOKS), ("git/db", db_runbooks)] {
                let mut assignment = regent_sdk::proto::AssignmentState::new();
                assignment.set_assignment(reference);
                assignment.set_revision("r1");
                assignment.set_engine_state_json(EMPTY);
                assignment.set_runbooks_json(runbooks);
                update.assignments_mut().push(assignment);
            }
            update
        };
        let (state, unknown) = StoredState::from_update(&with_runbooks(""), None);
        assert!(unknown.is_empty());
        let runbooks = state.assignments[0].runbooks().unwrap();
        assert_eq!(runbooks.len(), 1);
        assert_eq!(runbooks[0].name, "recycle");
        assert!(state.assignments[1].runbooks().unwrap().is_empty());
        let stored: StoredState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(stored, state);
        let (next, unknown) =
            StoredState::from_update(&with_runbooks(r#"[{"Name":"no actions"}]"#), Some(&state));
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].0, "git/db");
        assert_eq!(next.assignments[1], state.assignments[1]);
    }

    #[test]
    fn a_task_runs_a_state_or_a_runbook_with_the_runbooks_sent() {
        let mut task = regent_sdk::proto::RunTask::new();
        task.set_engine_state_json(EMPTY);
        task.set_runbooks_json(RUNBOOKS);
        let work = Work::of(task.as_view()).unwrap();
        assert!(work.state.is_some() && work.call.is_none());
        assert_eq!(work.runbooks.len(), 1);
        let mut task = regent_sdk::proto::RunTask::new();
        task.set_runbook_json(r#"{"Name":"recycle"}"#);
        task.set_runbooks_json(RUNBOOKS);
        let work = Work::of(task.as_view()).unwrap();
        assert!(work.state.is_none());
        assert_eq!(work.call.unwrap().name, "recycle");
        task.set_runbooks_json("{");
        assert!(
            Work::of(task.as_view())
                .err()
                .unwrap()
                .starts_with("runbooks:")
        );
    }

    #[test]
    fn a_task_carries_regencys_remediation_counts() {
        let mut task = regent_sdk::proto::RunTask::new();
        task.set_engine_state_json(EMPTY);
        assert!(Work::of(task.as_view()).unwrap().history.is_none());
        let mut sent = RemediationHistory::new();
        sent.failed("web", chrono::Utc::now());
        sent.failed("web", chrono::Utc::now());
        task.set_remediation_history_json(serde_json::to_string(&sent).unwrap());
        let history = Work::of(task.as_view()).unwrap().history.unwrap();
        assert_eq!(history.get("web").unwrap().failures, 2);
    }

    #[tokio::test]
    async fn a_runner_runbook_is_asked_and_answered_on_the_channel() {
        let dir = std::env::temp_dir().join(format!("regops-asked-{}", std::process::id()));
        let regency: RegencyConfig = toml::from_str(&format!(
            "endpoint = \"https://gw:9443\"\nca_cert_path = \"ca.pem\"\nspool_dir = \"{}\"\n",
            dir.display()
        ))
        .unwrap();
        let config: RegOpsConfig = toml::from_str(
            "[Git]\nbranch = \"main\"\nlocal_path = \"/tmp\"\ndesired_state_path = \"x.yaml\"\n[SystemIntegration]\nlog_level = \"Info\"\nlog_format = \"Raw\"\n[Behavior]\nmode = \"Apply\"\ninterval_sec = 30\n",
        )
        .unwrap();
        let channel = Arc::new(Channel {
            reporter: Reporter::new(&regency, "web-01").unwrap(),
            config,
            regency,
            host_id: "web-01".to_string(),
            memory: Mutex::default(),
            out: Mutex::default(),
            slots: Arc::new(Semaphore::new(1)),
            asked: Mutex::default(),
            next_request: AtomicU64::new(1),
        });
        let request = RunnerRunbookRequest {
            run_id: "k1".to_string(),
            runbook: "drain".to_string(),
            attribute: None,
            check_output: None,
        };
        let refused = channel
            .ask_runner("k1", request.clone(), &CancellationToken::new())
            .await;
        assert!(refused.refused.unwrap().contains("not open"));

        let (tx, mut rx) = mpsc::channel(4);
        *channel.out.lock().unwrap() = Some(tx);
        let delegate = ChannelDelegate {
            channel: channel.clone(),
            key: "k1".to_string(),
            cancel: CancellationToken::new(),
        };
        let asking = tokio::spawn(async move { delegate.run(request).await });
        let message = rx.recv().await.unwrap();
        let asked = message.runner_runbook();
        assert_eq!(asked.key(), "k1");
        let id = asked.request_id();
        let sent: RunnerRunbookRequest =
            serde_json::from_str(&asked.request_json().to_string()).unwrap();
        assert_eq!(sent.runbook, "drain");

        let mut report =
            RunbookReport::refused("drain", RunFrom::Runner, RunbookTrigger::Direct, "");
        report.refused = None;
        report.exit_code = 0;
        let answer = |key: &str, id: u64| {
            let mut done = regent_sdk::proto::RunnerRunbookDone::new();
            done.set_key(key);
            done.set_request_id(id);
            done.set_report_json(serde_json::to_string(&report).unwrap());
            done
        };
        channel.runner_answered(answer("other", id).as_view());
        channel.runner_answered(answer("k1", id + 1).as_view());
        assert!(!asking.is_finished());
        channel.runner_answered(answer("k1", id).as_view());
        let got = asking.await.unwrap();
        assert!(got.refused.is_none());
        assert_eq!(got.runbook, "drain");
        assert!(channel.asked.lock().unwrap().is_empty());

        let cancel = CancellationToken::new();
        let delegate = ChannelDelegate {
            channel: channel.clone(),
            key: "k1".to_string(),
            cancel: cancel.clone(),
        };
        let request = sent;
        let asking = tokio::spawn(async move { delegate.run(request).await });
        rx.recv().await.unwrap();
        cancel.cancel();
        assert!(asking.await.unwrap().refused.unwrap().contains("cancelled"));
        assert!(channel.asked.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_state_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("regops-state-{}", std::process::id()));
        let path = dir.join("state.json").to_string_lossy().to_string();
        let store = Store::open(&path);
        assert!(store.get().is_none());
        let (state, _) =
            StoredState::from_update(&update(&[("git/web", "r1", EMPTY)], Some(10)), None);
        store.save(state.clone()).unwrap();
        assert_eq!(Store::open(&path).get(), Some(state));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
