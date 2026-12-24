use regent_sdk::engine::EngineState;
use regent_sdk::hosts::live::RunLog;
use regent_sdk::hosts::managed_host::ManagedHostBuilder;
use regent_sdk::hosts::transports::{Connection, TargetUser};
use regent_sdk::runbook::{RemediationHistory, RunnerDelegate};
use regent_sdk::state::compliance::HostStatus;
use regent_sdk::task::CancellationToken;
use regent_sdk::task::{Mode, RegentTask, RegentTaskReport};
use regent_sdk::{RegentError, Runbook, RunbookCall};
use std::sync::Arc;
use tracing::{error, info, span, warn};

use crate::common::{GitAuthentication, RunningMode, init_tracing};
use crate::config::{RegOpsConfig, load_config};
use crate::git::{clone_fresh, git_pull, head_commit, local_repo_matches_expected};
use crate::reporting::{Reporter, StateSource};
use crate::runbooks::{self, Counts};
use crate::state::RepoState;

pub async fn run_once(config_path: &str) -> Result<(), String> {
    let config = match load_config(config_path) {
        Ok(config) => config,
        Err(details) => return Err(format!("Failed to load configuration: {}", details)),
    };

    init_tracing(&config.system_integration);

    let hostname = match hostname::get() {
        Ok(value) => value.to_string_lossy().to_string(),
        Err(details) => {
            warn!(%details, "Failed to get hostname");
            "localhost".to_string()
        }
    };
    let global_span = span!(tracing::Level::INFO, "RegOps Once", ?hostname);
    let _guard = global_span.enter();

    let repo = match &config.git.repo {
        Some(repo) => repo.clone(),
        None => {
            warn!("No repository url set yet");
            return Err("No git repository configured (git.repo is unset)".to_string());
        }
    };

    info!("Git repository : {}", repo);
    info!("Running mode : {:?}", config.behavior.mode);

    let auth = config.authentication_mode();

    if !local_repo_matches_expected(&config.git.local_path, &repo, &config.git.branch) {
        match clone_fresh(&config.git.local_path, &repo, &config.git.branch, &auth) {
            Ok(()) => {}
            Err(details) => return Err(format!("Failed initial cloning: {}", details)),
        }
    }

    match git_pull(&config.git.local_path, &auth) {
        Ok(()) => {}
        Err(details) => {
            warn!(
                details,
                "Failed to pull git repository, wiping local copy and re-cloning"
            );
            match clone_fresh(&config.git.local_path, &repo, &config.git.branch, &auth) {
                Ok(()) => {}
                Err(recovery_details) => {
                    error!(recovery_details, "Failed to recover local git repository");
                    return Err(recovery_details);
                }
            }
        }
    }

    let desired_state_description = match std::fs::read_to_string(format!(
        "{}/{}",
        config.git.local_path, config.git.desired_state_path
    )) {
        Ok(content) => content,
        Err(details) => {
            error!(?details, "Failed to get file content");
            return Err(format!("Failed to read desired state file: {}", details));
        }
    };

    let repo_state = match RepoState::parse(&desired_state_description) {
        Ok(state) => state,
        Err(error_detail) => {
            error!("Wrong yaml content : {}", error_detail);
            return Err(format!("Invalid desired state YAML: {}", error_detail));
        }
    };
    let revision = head_commit(&config.git.local_path);
    let desired_state = repo_state.engine_state(&config.git.local_path, revision.as_deref())?;
    let runbooks = repo_runbooks(&config)?;

    let host_id = config.host_id(&hostname);
    let reporter = match config.regency_reporting() {
        Some(regency) => Some(Reporter::new(regency, &host_id)?),
        None => None,
    };

    let source = state_source(&config, &repo_state, revision);
    let (result, run_log) = run_task(
        &config,
        &host_id,
        desired_state,
        runbooks,
        reporter.as_deref(),
    )
    .await;
    log_outcome(&result);
    if let Some(reporter) = &reporter {
        reporter.record(&result, &source, run_log.as_ref())?;
        // Best effort: what cannot be sent now stays spooled for the service
        if let Err(details) = reporter.flush().await {
            warn!(details, "Report spooled but not reported yet");
        }
    }

    info!("On-demand automation pass completed");
    Ok(())
}

/// One pass: sync the repository, run the desired state as a `RegentTask` on
/// localhost (so the report is the same `RegentTaskReport` remote runners
/// produce), log it and hand it to the reporter if any.
pub async fn perform_compliance_pass(
    config: &RegOpsConfig,
    auth: &GitAuthentication,
    repo: &str,
    host_id: &str,
    reporter: Option<&Reporter>,
) -> Result<(), String> {
    if !local_repo_matches_expected(&config.git.local_path, repo, &config.git.branch) {
        match clone_fresh(&config.git.local_path, repo, &config.git.branch, auth) {
            Ok(()) => {}
            Err(details) => return Err(format!("Failed initial cloning: {}", details)),
        }
    }

    match git_pull(&config.git.local_path, auth) {
        Ok(()) => {}
        Err(details) => {
            warn!(
                details,
                "Failed to pull git repository, wiping local copy and re-cloning"
            );
            match clone_fresh(&config.git.local_path, repo, &config.git.branch, auth) {
                Ok(()) => {}
                Err(recovery_details) => {
                    error!(
                        recovery_details,
                        "Failed to recover local git repository, will retry next cycle"
                    );
                    return Err(recovery_details);
                }
            }
        }
    }

    let desired_state_description = match std::fs::read_to_string(format!(
        "{}/{}",
        config.git.local_path, config.git.desired_state_path
    )) {
        Ok(content) => content,
        Err(details) => {
            error!(?details, "Failed to get file content");
            return Err(format!("Failed to read desired state file: {}", details));
        }
    };

    let repo_state = match RepoState::parse(&desired_state_description) {
        Ok(state) => state,
        Err(error_detail) => {
            error!("Wrong yaml content : {}", error_detail);
            return Err(format!("Invalid desired state YAML: {}", error_detail));
        }
    };
    let revision = head_commit(&config.git.local_path);
    let desired_state = repo_state.engine_state(&config.git.local_path, revision.as_deref())?;
    let runbooks = repo_runbooks(config)?;

    let source = state_source(config, &repo_state, revision);
    let (result, run_log) = run_task(config, host_id, desired_state, runbooks, reporter).await;
    log_outcome(&result);
    if let Some(reporter) = reporter {
        reporter.record(&result, &source, run_log.as_ref())?;
    }

    Ok(())
}

/// The mode of this agent's own passes.
pub fn configured_mode(config: &RegOpsConfig) -> Mode {
    match config.behavior.mode {
        RunningMode::Assess => Mode::Assess,
        RunningMode::Apply => Mode::Apply,
    }
}

/// How one task runs: its mode, its key (regency's, for a task it sent; a
/// random one for a pass) and what stops it.
pub struct TaskRun {
    pub mode: Mode,
    pub key: Option<String>,
    pub cancel: Option<CancellationToken>,
    pub live: bool,
    /// The runbooks its attributes may name.
    pub runbooks: Vec<Runbook>,
    /// Under which name its remediation counts are kept (`git`, an
    /// assignment), if they are.
    pub counts: Option<String>,
    /// A runbook run on its own instead of the desired state.
    pub call: Option<RunbookCall>,
    /// Regency's counts for this Apply: used instead of the local ones,
    /// and not kept here (regency records what the report says).
    pub history: Option<RemediationHistory>,
    /// Who runs its `From: Runner` runbooks (refused without one).
    pub delegate: Option<Arc<dyn RunnerDelegate>>,
}

impl TaskRun {
    pub fn pass(config: &RegOpsConfig) -> Self {
        Self {
            mode: configured_mode(config),
            key: None,
            cancel: None,
            live: true,
            runbooks: Vec::new(),
            counts: None,
            call: None,
            history: None,
            delegate: None,
        }
    }
}

/// The runbooks of the repository's `runbooks_path` folder.
fn repo_runbooks(config: &RegOpsConfig) -> Result<Vec<Runbook>, String> {
    let repo = std::path::Path::new(&config.git.local_path);
    let scripts = config.git.scripts_path.as_ref().map(|path| repo.join(path));
    runbooks::load(&repo.join(&config.git.runbooks_path), scripts.as_deref()).map_err(|details| {
        error!(details, "Invalid runbook");
        format!("Invalid runbook: {details}")
    })
}

async fn run_task(
    config: &RegOpsConfig,
    host_id: &str,
    desired_state: EngineState,
    runbooks: Vec<Runbook>,
    reporter: Option<&Reporter>,
) -> (RegentTaskReport, Option<RunLog>) {
    let run = TaskRun {
        runbooks,
        counts: Some(GIT_COUNTS.to_string()),
        ..TaskRun::pass(config)
    };
    run_task_with(config, host_id, desired_state, reporter, run).await
}

/// Name of the repository's state in the remediation counts.
const GIT_COUNTS: &str = "git";

/// Run the desired state on localhost as a `RegentTask`. Always returns a
/// result: failures (host busy, connection, …) are inside it. With a reporter,
/// the pass runs live (streamed to regency) and its log is returned too.
pub async fn run_task_with(
    config: &RegOpsConfig,
    host_id: &str,
    desired_state: EngineState,
    reporter: Option<&Reporter>,
    run: TaskRun,
) -> (RegentTaskReport, Option<RunLog>) {
    // We expect the user which runs Regops to have required permissions with
    // non-interactive sudo capability.
    let mut managed_host_builder = ManagedHostBuilder::new(
        host_id,
        "localhost",
        Some(Connection::Localhost(TargetUser::current_user())),
    );
    managed_host_builder.set_host_lock(config.host_lock_settings());
    if let Some(regency) = config.regency.as_ref().filter(|r| !r.host_vars.is_empty()) {
        managed_host_builder.set_host_vars(Some(regency.host_vars.clone()));
    }
    let mut task = match run.call {
        Some(call) => RegentTask::runbook(managed_host_builder, call, run.runbooks),
        None => RegentTask::from(managed_host_builder, desired_state, run.mode)
            .with_runbooks(run.runbooks),
    };
    match run.delegate {
        Some(delegate) => task.delegate_runner_runbooks(delegate),
        None => task.refuse_runner_runbooks(),
    }
    if let Some(key) = run.key {
        task = task.with_idempotency_key(key);
    }
    let counted = task.mode() == Mode::Apply && task.runbook_run().is_none();
    let mut counts = None;
    match run.history.filter(|_| counted) {
        Some(history) => task = task.with_remediation_history(history),
        None => {
            counts = run
                .counts
                .filter(|_| counted)
                .map(|name| (Counts::in_state_dir(), name));
            if let Some((store, name)) = &counts {
                task = task.with_remediation_history(store.get(name));
            }
        }
    }
    task.set_engine_settings(config.ansible.engine_settings());
    let secrets = config.ansible.secret_providers();
    let cancel = run.cancel.unwrap_or_default();
    let Some(reporter) = reporter else {
        let result = task.run_with_cancellation(secrets, cancel).await;
        keep_counts(&result, counts.as_ref());
        return (result, None);
    };
    let live = run.live.then(|| {
        let (sink, live) = reporter.start_live();
        task.enable_live(Some(sink));
        live
    });
    let result = task.run_with_cancellation(secrets, cancel).await;
    keep_counts(&result, counts.as_ref());
    task.disable_live(); // drops the sink: the collector ends
    let run_log = match live {
        Some(live) => Some(live.finish().await),
        None => None,
    };
    (result, run_log)
}

/// Keep the counts an Apply returned for the next one.
fn keep_counts(result: &RegentTaskReport, counts: Option<&(Counts, String)>) {
    let (Some((store, name)), Ok(status)) = (counts, result.outcome()) else {
        return;
    };
    if let Some(history) = status.remediation_history()
        && let Err(details) = store.keep(name, history)
    {
        error!(details, "Failed to keep the remediation counts");
    }
}

pub fn log_outcome(result: &RegentTaskReport) {
    match result.outcome() {
        Ok(status) => match status.state {
            HostStatus::Compliant => info!("Already compliant"),
            HostStatus::NonCompliant => {
                warn!(remediations = ?status.all_remediations(), "Not compliant")
            }
            HostStatus::Remediated => info!("Desired state applied"),
            HostStatus::Failed => warn!("Failed to apply the desired state"),
            HostStatus::Cancelled => warn!("Pass cancelled"),
            HostStatus::PartiallyAssessed => warn!(
                unchecked = ?status.unchecked(),
                "Nothing to change found, but some tasks could not be checked (check mode)"
            ),
        },
        Err(RegentError::HostBusy(details)) => {
            info!(
                details,
                "Host busy with another Regent operation, skipping this pass"
            )
        }
        Err(details) => warn!(%details, "Compliance pass failed"),
    }
}

/// What regency is told about the desired state of a pass (D28): the
/// repository, branch, file and commit it comes from, and its content.
fn state_source(config: &RegOpsConfig, state: &RepoState, revision: Option<String>) -> StateSource {
    StateSource {
        revision,
        repo: config
            .git
            .repo
            .clone()
            .map(|r| redact_url(&r))
            .unwrap_or_default(),
        branch: config.git.branch.clone(),
        path: config.git.desired_state_path.clone(),
        desired_state_json: state.to_json(),
        assignment: None,
    }
}

/// A repository URL without credentials (`https://user:token@host/…`).
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{}", &rest[end..]),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod source_tests {
    use super::redact_url;

    #[test]
    fn credentials_never_leave_the_host() {
        assert_eq!(
            redact_url("https://bot:secret@git.example/infra.git"),
            "https://git.example/infra.git"
        );
        assert_eq!(
            redact_url("https://git.example/infra.git"),
            "https://git.example/infra.git"
        );
        assert_eq!(
            redact_url("https://git.example/a@b/infra.git"),
            "https://git.example/a@b/infra.git"
        );
    }
}

#[cfg(test)]
mod runbook_tests {
    use super::*;
    use regent_sdk::DesiredState;

    fn config(dir: &std::path::Path) -> RegOpsConfig {
        toml::from_str(&format!(
            "[Git]\nbranch = \"main\"\nlocal_path = \"{dir}\"\ndesired_state_path = \"x.yaml\"\n[SystemIntegration]\nlog_level = \"Info\"\nlog_format = \"Raw\"\n[Behavior]\nmode = \"Apply\"\ninterval_sec = 30\n[HostLock]\nenabled = false\n",
            dir = dir.display()
        ))
        .unwrap()
    }

    struct FakeRunner(std::sync::Mutex<Vec<String>>);

    impl RunnerDelegate for FakeRunner {
        fn run(
            &self,
            request: regent_sdk::runbook::RunnerRunbookRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = regent_sdk::runbook::RunbookReport> + Send + '_>,
        > {
            let attribute = request.attribute.as_ref().map(|a| a.name.clone());
            self.0
                .lock()
                .unwrap()
                .push(attribute.clone().unwrap_or_default());
            let mut report = regent_sdk::runbook::RunbookReport::refused(
                &request.runbook,
                regent_sdk::runbook::RunFrom::Runner,
                regent_sdk::runbook::RunbookTrigger::Remediation {
                    attribute: attribute.unwrap_or_default(),
                },
                "",
            );
            report.refused = None;
            Box::pin(async move { report })
        }
    }

    #[tokio::test]
    async fn runner_runbooks_go_to_the_delegate_and_regency_counts_win() {
        let dir =
            std::env::temp_dir().join(format!("regops-runbook-delegate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("fixed");
        let runbooks = vec![
            Runbook::from_yaml(&format!(
                "Name: fix\nFrom: Host\nActions:\n  - Detail: !Command {{ Cmd: 'touch {}' }}\n",
                marker.display()
            ))
            .unwrap(),
            Runbook::from_yaml(
                "Name: drain\nFrom: Runner\nActions:\n  - Detail: !Command { Cmd: 'true' }\n",
            )
            .unwrap(),
        ];
        let state = DesiredState::from_raw_yaml(&format!(
            "Attributes:\n  - Name: fixed\n    Become: !None\n    Detail: !CommandCheck {{ Cmd: 'test -e {marker}' }}\n    Remediate: !Runbook {{ Name: fix }}\n  - Name: drained\n    Become: !None\n    Detail: !CommandCheck {{ Cmd: 'false' }}\n    Remediate: !Runbook {{ Name: drain }}\n",
            marker = marker.display()
        ))
        .unwrap();
        let mut history = RemediationHistory::new();
        for _ in 0..3 {
            history.failed("fixed", chrono::Utc::now());
        }
        let runner = Arc::new(FakeRunner(std::sync::Mutex::default()));
        let config = config(&dir);
        let run = TaskRun {
            runbooks,
            history: Some(history),
            delegate: Some(runner.clone()),
            ..TaskRun::pass(&config)
        };
        let (result, _log) =
            run_task_with(&config, "local", EngineState::Embedded(state), None, run).await;
        let status = result.outcome().as_ref().unwrap();
        let reports = status.attributes();
        let fixed = reports.iter().find(|a| a.name == "fixed").unwrap();
        assert!(fixed.remediation_limit_reached.is_some(), "{fixed:?}");
        assert!(!marker.exists());
        let drained = reports.iter().find(|a| a.name == "drained").unwrap();
        assert!(drained.refused.is_none(), "{drained:?}");
        assert!(drained.runbook.as_ref().unwrap().refused.is_none());
        assert_eq!(*runner.0.lock().unwrap(), vec!["drained".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repository_runbooks_remediate_and_runner_ones_are_refused() {
        let dir = std::env::temp_dir().join(format!("regops-runbook-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("runbooks/lib")).unwrap();
        let marker = dir.join("fixed");
        std::fs::write(
            dir.join("runbooks/fix.yaml"),
            format!(
                "Name: fix\nGuide: for people\nFrom: Host\nActions:\n  - Detail: !Script {{ Interpreter: Sh, Entrypoint: fix.sh, Include: ['lib/*.sh'], Args: ['{}'] }}\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("runbooks/fix.sh"),
            ". \"$(dirname \"$0\")/lib/mark.sh\"\nmark \"$1\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("runbooks/lib/mark.sh"),
            "mark() { touch \"$1\"; }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("runbooks/drain.yaml"),
            "Name: drain\nFrom: Runner\nActions:\n  - Detail: !Command { Cmd: 'true' }\n",
        )
        .unwrap();
        let config = config(&dir);
        let runbooks = repo_runbooks(&config).unwrap();
        assert_eq!(runbooks.len(), 2);
        let state = DesiredState::from_raw_yaml(&format!(
            "Attributes:\n  - Name: fixed\n    Become: !None\n    Detail: !CommandCheck {{ Cmd: 'test -e {marker}' }}\n    Remediate: !Runbook {{ Name: fix }}\n  - Name: drained\n    Become: !None\n    Detail: !CommandCheck {{ Cmd: 'false' }}\n    Remediate: !Runbook {{ Name: drain }}\n",
            marker = marker.display()
        ))
        .unwrap();
        let run = TaskRun {
            runbooks,
            ..TaskRun::pass(&config)
        };
        let (result, _log) =
            run_task_with(&config, "local", EngineState::Embedded(state), None, run).await;
        let status = result.outcome().as_ref().unwrap();
        assert!(marker.exists());
        let reports = status.attributes();
        let fixed = reports.iter().find(|a| a.name == "fixed").unwrap();
        assert!(fixed.runbook.as_ref().unwrap().succeeded());
        let drained = reports.iter().find(|a| a.name == "drained").unwrap();
        assert!(
            drained
                .refused
                .as_deref()
                .unwrap()
                .contains("needs a runner")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_runbook_runs_on_its_own_and_a_runner_one_is_refused() {
        let dir = std::env::temp_dir().join(format!("regops-runbook-alone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marked");
        let runbooks = vec![
            Runbook::from_yaml(&format!(
                "Name: mark\nFrom: Host\nInputs:\n  tag:\n    Type: String\nActions:\n  - Detail: !Command {{ Cmd: 'echo \"$REGENT_INPUT_TAG\" > {}' }}\n",
                marker.display()
            ))
            .unwrap(),
            Runbook::from_yaml(
                "Name: drain\nFrom: Runner\nActions:\n  - Detail: !Command { Cmd: 'true' }\n",
            )
            .unwrap(),
        ];
        let config = config(&dir);
        let call: RunbookCall =
            serde_json::from_str(r#"{"Name":"mark","Inputs":{"tag":"from-regency"}}"#).unwrap();
        let run = TaskRun {
            runbooks: runbooks.clone(),
            call: Some(call),
            counts: Some("git/web".to_string()),
            ..TaskRun::pass(&config)
        };
        let empty = EngineState::Embedded(DesiredState::new());
        let (result, _log) = run_task_with(&config, "local", empty.clone(), None, run).await;
        let status = result.outcome().as_ref().unwrap();
        assert!(status.is_remediated(), "{status:?}");
        assert!(status.runbook().unwrap().succeeded());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "from-regency"
        );
        let run = TaskRun {
            runbooks,
            call: Some(RunbookCall::new("drain")),
            ..TaskRun::pass(&config)
        };
        let (result, _log) = run_task_with(&config, "local", empty, None, run).await;
        assert!(
            result.error().unwrap().to_string().contains("From: Runner"),
            "{:?}",
            result.outcome()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
