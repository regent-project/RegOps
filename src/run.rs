use regent_sdk::RegentError;
use regent_sdk::engine::EngineState;
use regent_sdk::hosts::live::RunLog;
use regent_sdk::hosts::managed_host::ManagedHostBuilder;
use regent_sdk::hosts::transports::{Connection, TargetUser};
use regent_sdk::state::compliance::HostStatus;
use regent_sdk::task::CancellationToken;
use regent_sdk::task::{Mode, RegentTask, RegentTaskReport};
use tracing::{error, info, span, warn};

use crate::common::{GitAuthentication, RunningMode, init_tracing};
use crate::config::{RegOpsConfig, load_config};
use crate::git::{clone_fresh, git_pull, head_commit, local_repo_matches_expected};
use crate::reporting::{Reporter, StateSource};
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

    let host_id = config.host_id(&hostname);
    let reporter = match config.regency_reporting() {
        Some(regency) => Some(Reporter::new(regency, &host_id)?),
        None => None,
    };

    let source = state_source(&config, &repo_state, revision);
    let (result, run_log) = run_task(&config, &host_id, desired_state, reporter.as_deref()).await;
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

    let source = state_source(config, &repo_state, revision);
    let (result, run_log) = run_task(config, host_id, desired_state, reporter).await;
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
}

impl TaskRun {
    pub fn pass(config: &RegOpsConfig) -> Self {
        Self {
            mode: configured_mode(config),
            key: None,
            cancel: None,
            live: true,
        }
    }
}

async fn run_task(
    config: &RegOpsConfig,
    host_id: &str,
    desired_state: EngineState,
    reporter: Option<&Reporter>,
) -> (RegentTaskReport, Option<RunLog>) {
    run_task_with(
        config,
        host_id,
        desired_state,
        reporter,
        TaskRun::pass(config),
    )
    .await
}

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
    let mut task = RegentTask::from(managed_host_builder, desired_state, run.mode);
    if let Some(key) = run.key {
        task = task.with_idempotency_key(key);
    }
    task.set_engine_settings(config.ansible.engine_settings());
    let secrets = config.ansible.secret_providers();
    let cancel = run.cancel.unwrap_or_default();
    let Some(reporter) = reporter else {
        return (task.run_with_cancellation(secrets, cancel).await, None);
    };
    let live = run.live.then(|| {
        let (sink, live) = reporter.start_live();
        task.enable_live(Some(sink));
        live
    });
    let result = task.run_with_cancellation(secrets, cancel).await;
    task.disable_live(); // drops the sink: the collector ends
    let run_log = match live {
        Some(live) => Some(live.finish().await),
        None => None,
    };
    (result, run_log)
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
