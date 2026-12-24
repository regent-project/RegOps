use crate::common::{
    GitAuthentication, LogFormat, LogLevel, PackageFormat, Reporting, RunningMode, TlsMode,
};
use regent_sdk::HostLockSettings;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RegOpsConfig {
    /// Where reports go: nowhere (standalone, default) or to regency. A top-level
    /// key: in the TOML file it must come before the first `[Section]`.
    #[serde(default)]
    pub reporting: Reporting,
    pub git: GitConfig,
    pub behavior: BehaviorConfig,
    pub system_integration: SystemIntegrationConfig,
    pub auto_update: Option<AutoUpdateConfig>,
    #[serde(default)]
    pub host_lock: HostLockConfig,
    /// Required when `Reporting = "Regency"`.
    pub regency: Option<RegencyConfig>,
    /// Running Ansible desired states (all optional).
    #[serde(default, skip_serializing_if = "AnsibleConfig::is_default")]
    pub ansible: AnsibleConfig,
}

/// `[Ansible]`: where regent-sdk's Ansible engine runs from and keeps its
/// cache. No Galaxy rules: pinning and signatures are left to the
/// repository's `requirements.yml`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AnsibleConfig {
    /// Folder of `ansible-playbook` / `ansible-galaxy` (default: `PATH`).
    #[serde(default)]
    pub program_dir: Option<String>,
    /// Mirror of the repository and prepared revisions (roles, collections
    /// of `requirements.yml`).
    #[serde(default = "default_ansible_cache")]
    pub cache_dir: String,
    /// Prepared revisions kept.
    #[serde(default = "default_cache_revisions")]
    pub cache_revisions: usize,
    /// How long a stopped pass may take to finish its current task.
    #[serde(default = "default_cancel_grace")]
    pub cancel_grace_sec: u64,
    /// Ansible Vault password of the repository's encrypted files and
    /// strings, as a reference: `{ SecRef = "/etc/regops/vault-password" }`
    /// (a file, the default provider) or `{ SecRef = "VAULT_PASS", Provider =
    /// "env" }`. Handed to `ansible-playbook` through its environment, never
    /// written to disk, logged or reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_password: Option<regent_sdk::secrets::SecretReference>,
}

fn default_ansible_cache() -> String {
    "/var/lib/regops/ansible-cache".to_string()
}

fn default_cache_revisions() -> usize {
    4
}

fn default_cancel_grace() -> u64 {
    30
}

impl Default for AnsibleConfig {
    fn default() -> Self {
        Self {
            program_dir: None,
            cache_dir: default_ansible_cache(),
            cache_revisions: default_cache_revisions(),
            cancel_grace_sec: default_cancel_grace(),
            vault_password: None,
        }
    }
}

impl AnsibleConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn engine_settings(&self) -> regent_sdk::engine::EngineSettings {
        regent_sdk::engine::EngineSettings {
            ansible: regent_sdk::engine::ansible::AnsibleSettings {
                program_dir: self.program_dir.as_ref().map(std::path::PathBuf::from),
                cache_dir: std::path::PathBuf::from(&self.cache_dir),
                cache_revisions: self.cache_revisions,
                cancel_grace: Duration::from_secs(self.cancel_grace_sec),
                vault_password: self.vault_password.clone(),
                ..Default::default()
            },
        }
    }
}

impl AnsibleConfig {
    /// The secret providers a pass needs: a file (default, `files`) or an
    /// environment variable (`env`) for the vault password; `None` without
    /// one.
    pub fn secret_providers(&self) -> Option<regent_sdk::secrets::SecretProvidersPool> {
        self.vault_password.as_ref()?;
        let files = regent_sdk::SecretProvider::files("files");
        regent_sdk::SecretProvidersPoolBuilder::new()
            .add_provider(&regent_sdk::SecretProvider::env_var("env"))
            .with_default_provider(&files)
            .build()
            .ok()
    }
}

impl RegOpsConfig {
    /// Host lock settings for the regent-sdk managed host (`None`: locking disabled).
    pub fn host_lock_settings(&self) -> Option<HostLockSettings> {
        if !self.host_lock.enabled {
            return None;
        }
        let mut settings = HostLockSettings::default();
        if let Some(path) = &self.host_lock.path {
            settings.path = path.clone();
        }
        if let Some(seconds) = self.host_lock.shared_timeout_sec {
            settings.shared_timeout = Duration::from_secs(seconds);
        }
        if let Some(seconds) = self.host_lock.exclusive_timeout_sec {
            settings.exclusive_timeout = Duration::from_secs(seconds);
        }
        Some(settings)
    }

    /// Id of this host for regent-sdk and regency: `[Regency] host_id`, else the
    /// hostname. It must equal the host's id in regency inventories when the host is
    /// also managed by remote runners.
    pub fn host_id(&self, hostname: &str) -> String {
        self.regency
            .as_ref()
            .and_then(|regency| regency.host_id.clone())
            .unwrap_or_else(|| hostname.to_string())
    }

    /// The `[Regency]` section when the desired state comes from regency.
    pub fn regency_state(&self) -> Option<&RegencyConfig> {
        self.regency_reporting()
            .filter(|regency| regency.state_source == StateSourceKind::Regency)
    }

    /// The `[Regency]` section when reporting to regency is enabled.
    pub fn regency_reporting(&self) -> Option<&RegencyConfig> {
        match self.reporting {
            Reporting::None => None,
            Reporting::Regency => self.regency.as_ref(),
        }
    }

    pub fn authentication_mode(&self) -> GitAuthentication {
        if let Some(authentication_config) = &self.git.auth {
            if let Some(token_value) = &authentication_config.token {
                return GitAuthentication::WithToken(token_value.clone());
            }
        }
        GitAuthentication::None
    }

    /// Validate cross-section constraints.
    /// Returns Err with a human-readable message if the config is inconsistent.
    pub fn validate(&self) -> Result<(), String> {
        if self.behavior.auto_update && self.auto_update.is_none() {
            return Err(
                "behavior.auto_update is true but no [AutoUpdate] section is present".to_string(),
            );
        }
        if self.reporting == Reporting::Regency {
            let Some(regency) = &self.regency else {
                return Err(
                    "Reporting is \"Regency\" but no [Regency] section is present".to_string(),
                );
            };
            regency.validate()?;
        }
        if let Some(auto_update) = &self.auto_update {
            if auto_update.github_api_url.trim().is_empty() {
                return Err("auto_update.github_api_url must not be empty".to_string());
            }
            if auto_update.check_interval_sec == 0 {
                return Err("auto_update.check_interval_sec must be greater than 0".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GitConfig {
    pub repo: Option<String>,
    pub branch: String,
    pub local_path: String,
    pub desired_state_path: String,
    /// Folder of the repository holding runbooks (`*.yaml`), named by
    /// attributes' `Remediate: !Runbook` or `OnFailure: !Runbook`; a missing
    /// folder means none.
    #[serde(default = "default_runbooks_path")]
    pub runbooks_path: String,
    /// Folder of the repository the runbooks' script paths are relative to
    /// (`.` = its root); unset, each runbook's own folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scripts_path: Option<String>,
    pub auth: Option<AuthMode>,
}

fn default_runbooks_path() -> String {
    "runbooks".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthMode {
    pub token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BehaviorConfig {
    pub mode: RunningMode,
    pub interval_sec: u64,
    #[serde(default)]
    pub auto_update: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SystemIntegrationConfig {
    pub log_level: LogLevel,
    pub log_format: LogFormat,
}

/// Host lock shared with every other Regent process working on this host (e.g.
/// remote runners): assessments run in parallel, a remediation runs alone.
/// Unset fields take regent-sdk's defaults; the path must match the other processes'.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HostLockConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub path: Option<String>,
    pub shared_timeout_sec: Option<u64>,
    pub exclusive_timeout_sec: Option<u64>,
}

impl Default for HostLockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            shared_timeout_sec: None,
            exclusive_timeout_sec: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Sending reports to regency's agent gateway (gRPC over mTLS).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RegencyConfig {
    /// Endpoint URL, e.g. "https://regency.example.com:8443".
    pub endpoint: String,
    /// Host id; default: the hostname.
    pub host_id: Option<String>,
    /// TLS name expected in the agent gateway's certificate; default: the URL's host.
    pub server_name: Option<String>,
    /// CA certificate(s), PEM, that signed the agent gateway's server certificate.
    pub ca_cert_path: String,
    /// How this host gets its client certificate.
    #[serde(default)]
    pub tls_mode: TlsMode,
    /// Client certificate (PEM). ExternalCa: provided by your PKI; BuiltInCa and
    /// SelfSigned: written by regops.
    #[serde(default = "default_cert_path")]
    pub cert_path: String,
    /// Client private key (PEM), same rules as `cert_path`.
    #[serde(default = "default_key_path")]
    pub key_path: String,
    /// BuiltInCa: file holding the enrollment token generated by a regency admin,
    /// used once to obtain the first certificate.
    pub enrollment_token_path: Option<String>,
    /// BuiltInCa: renew the certificate when it expires within this delay.
    #[serde(default = "default_renew_before_sec")]
    pub renew_before_sec: u64,
    /// Reports are kept here until the agent gateway accepted them.
    #[serde(default = "default_spool_dir")]
    pub spool_dir: String,
    /// Bound of the spool: beyond it, the oldest unsent reports are dropped.
    #[serde(default = "default_spool_max_entries")]
    pub spool_max_entries: usize,
    /// Delay before retrying after the agent gateway could not be reached.
    #[serde(default = "default_retry_interval_sec")]
    pub retry_interval_sec: u64,
    /// Timeout of one call to the agent gateway.
    #[serde(default = "default_request_timeout_sec")]
    pub request_timeout_sec: u64,
    /// Stream the live view of each pass to the agent gateway while it runs (best
    /// effort, never slows the pass down).
    #[serde(default = "default_live")]
    pub live: bool,
    /// Size limit (bytes, estimate) of the log of a pass sent with its report;
    /// 0 = no log. regency may crop it further to its own setting.
    #[serde(default = "default_run_log_max_bytes")]
    pub run_log_max_bytes: u64,
    /// Labels of this host, sent with every report: regency puts the host in
    /// the inventories (and assignments) they select.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    /// Variables of this host for the desired state's templates (`{{ name }}`),
    /// like a regency host definition's: a state taken from regency (or a
    /// task it sends) is written for every host it selects.
    #[serde(default)]
    pub host_vars: std::collections::HashMap<String, String>,
    /// Where the desired state comes from: "Git" (the `[Git]` repository)
    /// or "Regency" (the assignments selecting this host, streamed by the
    /// agent gateway; the last one received is kept in `state_file` and
    /// applied while regency is unreachable).
    #[serde(default)]
    pub state_source: StateSourceKind,
    /// Last desired state received from regency.
    #[serde(default = "default_state_file")]
    pub state_file: String,
    /// Run the tasks regency sends (ad hoc runs, schedules, Regent / Ansible
    /// REPL commands) through the agent channel.
    #[serde(default)]
    pub accept_tasks: bool,
    /// Run the raw shell commands of regency's REPL (as the user regops runs
    /// as, in a PTY, without the host lock). Only reaches this host with
    /// `accept_tasks` too: regency routes work to agents that accept tasks.
    #[serde(default)]
    pub accept_raw: bool,
    /// Tasks from regency run at once (they also wait for the host lock).
    #[serde(default = "default_task_concurrency")]
    pub task_concurrency: u32,
}

/// Where an agent's desired state comes from.
#[derive(Debug, Default, Deserialize, Serialize, Copy, Clone, PartialEq, Eq)]
pub enum StateSourceKind {
    #[default]
    Git,
    Regency,
}

fn default_state_file() -> String {
    crate::common::state_dir()
        .join("state.json")
        .to_string_lossy()
        .to_string()
}

fn default_task_concurrency() -> u32 {
    4
}

impl RegencyConfig {
    fn validate(&self) -> Result<(), String> {
        if !self.endpoint.starts_with("https://") {
            return Err("regency.endpoint must be an https:// URL".to_string());
        }
        if self.ca_cert_path.trim().is_empty() {
            return Err("regency.ca_cert_path must not be empty".to_string());
        }
        if self
            .host_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err("regency.host_id must not be empty when set".to_string());
        }
        for key in self.labels.keys() {
            let mut chars = key.chars();
            let valid = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid || key == "host" || key == "source" {
                return Err(format!(
                    "regency.labels: invalid key {key:?} ([a-zA-Z_][a-zA-Z0-9_]*, not host or source)"
                ));
            }
        }
        if self.spool_max_entries == 0 {
            return Err("regency.spool_max_entries must be greater than 0".to_string());
        }
        if self.retry_interval_sec == 0 || self.request_timeout_sec == 0 {
            return Err(
                "regency.retry_interval_sec and regency.request_timeout_sec must be greater than 0"
                    .to_string(),
            );
        }
        Ok(())
    }
}

fn default_cert_path() -> String {
    crate::common::state_dir()
        .join("regency")
        .join("client.pem")
        .to_string_lossy()
        .to_string()
}

fn default_key_path() -> String {
    crate::common::state_dir()
        .join("regency")
        .join("client.key")
        .to_string_lossy()
        .to_string()
}

fn default_renew_before_sec() -> u64 {
    7 * 24 * 3600
}

fn default_spool_dir() -> String {
    crate::common::state_dir()
        .join("spool")
        .to_string_lossy()
        .to_string()
}

fn default_spool_max_entries() -> usize {
    1000
}

fn default_retry_interval_sec() -> u64 {
    30
}

fn default_request_timeout_sec() -> u64 {
    10
}

fn default_live() -> bool {
    true
}

fn default_run_log_max_bytes() -> u64 {
    1024 * 1024
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AutoUpdateConfig {
    /// GitHub API endpoint for the latest release, e.g.
    /// "https://api.github.com/repos/regent-project/regops/releases/latest"
    pub github_api_url: String,
    /// How often to check for a new release, in seconds.
    pub check_interval_sec: u64,
    /// Package format to download and install.
    #[serde(default)]
    pub package_format: PackageFormat,
}

pub fn load_config(path: &str) -> Result<RegOpsConfig, String> {
    let mut configuration_file = match File::open(path) {
        Ok(file) => file,
        Err(details) => return Err(format!("Failed to open '{}': {}", path, details)),
    };

    let mut file_content: Vec<u8> = Vec::new();
    match configuration_file.read_to_end(&mut file_content) {
        Ok(_size) => {}
        Err(details) => return Err(format!("Failed to read '{}': {}", path, details)),
    }

    match toml::from_slice::<RegOpsConfig>(&file_content) {
        Ok(config) => match config.validate() {
            Ok(()) => Ok(config),
            Err(details) => Err(format!("Invalid configuration in '{}': {}", path, details)),
        },
        Err(details) => Err(format!("Failed to parse '{}': {}", path, details)),
    }
}
