//! Sending reports to regency (`Reporting = "Regency"`).
//!
//! Each compliance pass records its `RegentTaskReport` in an on-disk spool
//! ([`Reporter::record`], fast and local: never blocks the compliance loop). A
//! separate task ([`Reporter::run_sender`]) pushes spooled reports to the
//! endpoint over mTLS and deletes each one only once the agent gateway accepted it;
//! after a failure it retries the same message (same idempotency key) later.
//! While a pass runs, its live view is streamed to the agent gateway ([`live`]) and
//! its log is spooled with the report.

pub mod live;
mod spool;
pub mod tls;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use regent_sdk::hosts::live::{LiveSink, RunLog};
use regent_sdk::proto::grpc::reporting::reporting_client::ReportingClient;
use regent_sdk::proto::runtime::{Parse, Serialize};
use regent_sdk::proto::{ReportRunRequest, ReporterInfo};
use regent_sdk::task::RegentTaskReport;
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use crate::config::RegencyConfig;
use spool::Spool;

/// Where the desired state of a pass comes from, sent with its report
/// (regency compares it with its Git sources and the host's assignment).
#[derive(Debug, Default, Clone)]
pub struct StateSource {
    /// Commit of the local copy.
    pub revision: Option<String>,
    pub repo: String,
    pub branch: String,
    /// The desired state file, in the repository.
    pub path: String,
    /// The applied `DesiredState`, serde JSON.
    pub desired_state_json: Option<String>,
    /// D51: the regency assignment the pass checked, and its revision.
    pub assignment: Option<(String, String)>,
}

pub struct Reporter {
    config: RegencyConfig,
    host_id: String,
    spool: Spool,
    wake: Notify,
}

impl Reporter {
    pub fn new(config: &RegencyConfig, host_id: &str) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            spool: Spool::new(&config.spool_dir, config.spool_max_entries)?,
            config: config.clone(),
            host_id: host_id.to_string(),
            wake: Notify::new(),
        }))
    }

    /// The live view of a pass: give the sink to the task, then
    /// [`live::LivePass::finish`] it once the task is over.
    pub fn start_live(&self) -> (LiveSink, live::LivePass) {
        live::LivePass::start(&self.config, &self.host_id)
    }

    /// Spool one report (with the pass's log, if kept) for sending.
    pub fn record(
        &self,
        result: &RegentTaskReport,
        source: &StateSource,
        run_log: Option<&RunLog>,
    ) -> Result<(), String> {
        let mut reporter = ReporterInfo::new();
        reporter.set_agent("regops");
        reporter.set_agent_version(env!("CARGO_PKG_VERSION"));
        reporter.set_sdk_version(regent_sdk::VERSION);
        if let Some(revision) = &source.revision {
            reporter.set_source_revision(revision.as_str());
        }
        reporter.set_source_repo(source.repo.as_str());
        reporter.set_source_branch(source.branch.as_str());
        reporter.set_source_path(source.path.as_str());
        if let Some(state) = &source.desired_state_json {
            reporter.set_desired_state_json(state.as_str());
        }
        if let Some((assignment, revision)) = &source.assignment {
            reporter.set_assignment(assignment.as_str());
            reporter.set_assignment_revision(revision.as_str());
        }
        for (key, value) in &self.config.labels {
            reporter.labels_mut().insert(key.as_str(), value.as_str());
        }
        let mut request = ReportRunRequest::new();
        request.set_report(result.to_proto());
        request.set_reporter(reporter);
        if let Some(run_log) = run_log.filter(|log| !log.updates().is_empty() || log.is_truncated())
        {
            request.set_run_log(run_log.to_proto());
        }
        let bytes = request
            .serialize()
            .map_err(|e| format!("Failed to serialize the report: {:?}", e))?;
        self.spool.push(
            result.finished_at().timestamp_micros(),
            result.idempotency_key(),
            &bytes,
        )?;
        self.wake.notify_one();
        Ok(())
    }

    /// Push spooled reports forever: right after each record, and every
    /// `retry_interval_sec` while the agent gateway cannot be reached.
    pub async fn run_sender(self: Arc<Self>) {
        let retry = Duration::from_secs(self.config.retry_interval_sec);
        loop {
            match self.flush().await {
                Ok(()) => {
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = tokio::time::sleep(retry) => {}
                    }
                }
                Err(details) => {
                    warn!(details, "Failed to send reports to regency; will retry");
                    tokio::time::sleep(retry).await;
                }
            }
        }
    }

    /// Send every spooled report, oldest first. Stops at the first error that is
    /// not specific to one report.
    pub async fn flush(&self) -> Result<(), String> {
        let entries = self.spool.entries()?;
        if entries.is_empty() {
            return Ok(());
        }
        let identity = tls::client_identity(&self.config, &self.host_id).await?;
        let mut client = ReportingClient::new(tls::channel(&self.config, Some(identity)).await?);

        for path in entries {
            let request = match std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| ReportRunRequest::parse(&bytes).map_err(|e| format!("{e:?}")))
            {
                Ok(request) => request,
                Err(details) => {
                    error!(details, path = %path.display(), "Unreadable spooled report, set aside");
                    self.spool.reject(&path);
                    continue;
                }
            };
            match client.report_run(request).await {
                Ok(_) => {
                    debug!(path = %file_name(&path), "Report reported");
                    self.spool.remove(&path);
                }
                Err(status) if status.code() == tonic::Code::InvalidArgument => {
                    error!(
                        reason = status.message(),
                        path = %file_name(&path),
                        "Report refused by regency, set aside in the spool's rejected/ directory"
                    );
                    self.spool.reject(&path);
                }
                Err(status) => {
                    return Err(format!("{} ({:?})", status.message(), status.code()));
                }
            }
        }
        info!("Spooled reports reported to regency");
        Ok(())
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    //! A local mTLS collector (test CA, client certificates required except for
    //! Enroll) receiving reports from a Reporter.

    use super::*;
    use std::sync::Mutex;

    use regent_sdk::proto::grpc::reporting::reporting_server::{Reporting, ReportingServer};
    use regent_sdk::proto::{
        EnrollRequest, EnrollResponse, RenewCertificateRequest, RenewCertificateResponse,
        ReportLiveRequest, ReportLiveResponse, ReportRunResponse,
    };
    use regent_sdk::state::compliance::ManagedHostStatus;
    use regent_sdk::task::Mode;
    use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
    use tonic::{Request, Response, Status};

    use crate::common::TlsMode;

    struct Ca(rcgen::CertifiedIssuer<'static, rcgen::KeyPair>);

    impl Ca {
        fn new() -> Self {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "regops test CA");
            Self(
                rcgen::CertifiedIssuer::self_signed(params, rcgen::KeyPair::generate().unwrap())
                    .unwrap(),
            )
        }

        fn leaf(&self, name: &str) -> (String, String) {
            let key = rcgen::KeyPair::generate().unwrap();
            let params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
            (
                params.signed_by(&key, &self.0).unwrap().pem(),
                key.serialize_pem(),
            )
        }

        fn sign_csr(&self, csr_der: &[u8]) -> String {
            let der = rustls::pki_types::CertificateSigningRequestDer::from(csr_der.to_vec());
            let csr = rcgen::CertificateSigningRequestParams::from_der(&der).unwrap();
            csr.signed_by(&self.0).unwrap().pem()
        }
    }

    #[derive(Default)]
    struct Calls {
        reported: Vec<String>,
        /// assignment of each report (empty: none)
        assignments: Vec<String>,
        /// what came on the agent channel: "kind:key"
        answers: Vec<String>,
        /// output of raw commands, in order
        raw_output: Vec<u8>,
        /// how each raw command ended
        raw_ends: Vec<regent_sdk::hosts::raw::RawResult>,
        /// (host_id, seq) of each live update received
        live: Vec<(String, u64)>,
        /// number of updates in the run log of each report
        run_logs: Vec<usize>,
        /// (labels, source repo) of each report's reporter
        reporters: Vec<(Vec<(String, String)>, String)>,
        enrolled: usize,
        renewed: usize,
    }

    struct Collector {
        ca: Arc<Ca>,
        calls: Arc<Mutex<Calls>>,
    }

    type Stream<T> = std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<T, Status>> + Send>>;

    #[tonic::async_trait]
    impl Reporting for Collector {
        type WatchDesiredStateStream = Stream<regent_sdk::proto::DesiredStateUpdate>;
        type ChannelStream = Stream<regent_sdk::proto::GatewayMessage>;

        async fn watch_desired_state(
            &self,
            request: Request<regent_sdk::proto::WatchDesiredStateRequest>,
        ) -> Result<Response<Self::WatchDesiredStateStream>, Status> {
            if request.peer_certs().is_none_or(|certs| certs.is_empty()) {
                return Err(Status::unauthenticated("client certificate required"));
            }
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            if request.get_ref().effective_revision() != "e1" {
                let mut assignment = regent_sdk::proto::AssignmentState::new();
                assignment.set_assignment("git/web");
                assignment.set_revision("r1");
                assignment.set_engine_state_json(r#"{"Embedded":{"Attributes":[]}}"#);
                let mut update = regent_sdk::proto::DesiredStateUpdate::new();
                update.set_effective_revision("e1");
                update.assignments_mut().push(assignment);
                tx.send(Ok(update)).await.unwrap();
            }
            tokio::spawn(async move { tx.closed().await });
            Ok(Response::new(Box::pin(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            )))
        }

        async fn channel(
            &self,
            request: Request<tonic::Streaming<regent_sdk::proto::AgentMessage>>,
        ) -> Result<Response<Self::ChannelStream>, Status> {
            if request.peer_certs().is_none_or(|certs| certs.is_empty()) {
                return Err(Status::unauthenticated("client certificate required"));
            }
            let mut incoming = request.into_inner();
            let hello = incoming.message().await?.filter(|m| m.has_hello());
            let Some(hello) = hello else {
                return Err(Status::invalid_argument("Hello first"));
            };
            assert!(hello.hello().accepts_tasks());
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            // the same task twice: it runs once
            for _ in 0..2 {
                let mut task = regent_sdk::proto::RunTask::new();
                task.set_key("run:c1:web-01:git/web");
                task.set_mode("Assess");
                task.set_assignment("git/web");
                task.set_revision("r1");
                task.set_engine_state_json(r#"{"Embedded":{"Attributes":[]}}"#);
                let mut message = regent_sdk::proto::GatewayMessage::new();
                message.set_run_task(task);
                tx.send(Ok(message)).await.unwrap();
            }
            let raw = hello.hello().accepts_raw();
            // a raw command twice: it runs once
            for _ in 0..u8::from(raw) * 2 {
                let mut command = regent_sdk::proto::RunRaw::new();
                command.set_key("repl:s1:c2:web-01");
                command.set_command("printf 'hi from %s' raw; exit 3");
                command.set_timeout_ms(20_000);
                let mut message = regent_sdk::proto::GatewayMessage::new();
                message.set_run_raw(command);
                tx.send(Ok(message)).await.unwrap();
            }
            let calls = self.calls.clone();
            tokio::spawn(async move {
                let mut dones = 0;
                let mut raw_dones = 0;
                while let Ok(Some(message)) = incoming.message().await {
                    let (kind, key) = if message.has_accepted() {
                        ("accepted", message.accepted().key().to_string())
                    } else if message.has_done() {
                        dones += 1;
                        ("done", message.done().key().to_string())
                    } else if message.has_raw_output() {
                        let output = message.raw_output();
                        calls
                            .lock()
                            .unwrap()
                            .raw_output
                            .extend_from_slice(output.data());
                        ("raw_output", output.key().to_string())
                    } else if message.has_raw_done() {
                        raw_dones += 1;
                        let end = message.raw_done();
                        let result =
                            regent_sdk::hosts::raw::RawResult::from_proto(&end.result().to_owned())
                                .unwrap();
                        calls.lock().unwrap().raw_ends.push(result);
                        ("raw_done", end.key().to_string())
                    } else if message.has_refused() {
                        ("refused", message.refused().key().to_string())
                    } else {
                        ("other", String::new())
                    };
                    if kind != "raw_output" {
                        calls.lock().unwrap().answers.push(format!("{kind}:{key}"));
                    }
                    if dones == 1 && raw_dones == usize::from(raw) {
                        break;
                    }
                }
                drop(tx);
            });
            Ok(Response::new(Box::pin(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            )))
        }

        async fn report_run(
            &self,
            request: Request<ReportRunRequest>,
        ) -> Result<Response<ReportRunResponse>, Status> {
            if request.peer_certs().is_none_or(|certs| certs.is_empty()) {
                return Err(Status::unauthenticated("client certificate required"));
            }
            let host_id = request.get_ref().report().host_id().to_string();
            if host_id != "web-01" {
                return Err(Status::invalid_argument(
                    "host_id differs from the identity",
                ));
            }
            let mut calls = self.calls.lock().unwrap();
            calls.reported.push(host_id);
            calls
                .assignments
                .push(request.get_ref().reporter().assignment().to_string());
            let reporter = request.get_ref().reporter();
            let mut labels: Vec<(String, String)> = reporter
                .labels()
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            labels.sort();
            calls
                .reporters
                .push((labels, reporter.source_repo().to_string()));
            if request.get_ref().has_run_log() {
                calls
                    .run_logs
                    .push(request.get_ref().run_log().updates().len());
            }
            Ok(Response::new(ReportRunResponse::new()))
        }

        async fn report_live(
            &self,
            request: Request<tonic::Streaming<ReportLiveRequest>>,
        ) -> Result<Response<ReportLiveResponse>, Status> {
            if request.peer_certs().is_none_or(|certs| certs.is_empty()) {
                return Err(Status::unauthenticated("client certificate required"));
            }
            let mut stream = request.into_inner();
            let mut accepted = 0;
            while let Some(batch) = stream.message().await? {
                for update in batch.updates() {
                    self.calls
                        .lock()
                        .unwrap()
                        .live
                        .push((update.host_id().to_string(), update.seq()));
                    accepted += 1;
                }
            }
            let mut response = ReportLiveResponse::new();
            response.set_accepted(accepted);
            Ok(Response::new(response))
        }

        async fn enroll(
            &self,
            request: Request<EnrollRequest>,
        ) -> Result<Response<EnrollResponse>, Status> {
            if request.get_ref().enrollment_token() != "token-web-01" {
                return Err(Status::permission_denied("bad token"));
            }
            self.calls.lock().unwrap().enrolled += 1;
            let mut response = EnrollResponse::new();
            response.set_certificate_chain_pem(self.ca.sign_csr(request.get_ref().csr_der()));
            Ok(Response::new(response))
        }

        async fn renew_certificate(
            &self,
            request: Request<RenewCertificateRequest>,
        ) -> Result<Response<RenewCertificateResponse>, Status> {
            if request.peer_certs().is_none_or(|certs| certs.is_empty()) {
                return Err(Status::unauthenticated("client certificate required"));
            }
            self.calls.lock().unwrap().renewed += 1;
            let mut response = RenewCertificateResponse::new();
            response.set_certificate_chain_pem(self.ca.sign_csr(request.get_ref().csr_der()));
            Ok(Response::new(response))
        }
    }

    struct Setup {
        dir: std::path::PathBuf,
        config: RegencyConfig,
        ca: Arc<Ca>,
        calls: Arc<Mutex<Calls>>,
    }

    async fn setup(name: &str, tls_mode: TlsMode) -> Setup {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!(
            "regops-report-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ca = Arc::new(Ca::new());
        std::fs::write(dir.join("ca.pem"), ca.0.pem()).unwrap();
        let (server_cert, server_key) = ca.leaf("localhost");
        let calls = Arc::new(Mutex::new(Calls::default()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tls = ServerTlsConfig::new()
            .identity(Identity::from_pem(server_cert, server_key))
            .client_ca_root(Certificate::from_pem(ca.0.pem()))
            .client_auth_optional(true);
        let collector = Collector {
            ca: ca.clone(),
            calls: calls.clone(),
        };
        tokio::spawn(
            Server::builder()
                .tls_config(tls)
                .unwrap()
                .add_service(ReportingServer::new(collector))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );

        let path = |file: &str| dir.join(file).to_string_lossy().to_string();
        let config = RegencyConfig {
            endpoint: format!("https://127.0.0.1:{port}"),
            host_id: Some("web-01".to_string()),
            server_name: Some("localhost".to_string()),
            ca_cert_path: path("ca.pem"),
            tls_mode,
            cert_path: path("tls/client.pem"),
            key_path: path("tls/client.key"),
            enrollment_token_path: Some(path("enrollment.token")),
            renew_before_sec: 3600,
            spool_dir: path("spool"),
            spool_max_entries: 10,
            retry_interval_sec: 1,
            request_timeout_sec: 5,
            live: true,
            run_log_max_bytes: 1024 * 1024,
            labels: [("env".to_string(), "prod".to_string())].into(),
            host_vars: Default::default(),
            state_source: crate::config::StateSourceKind::Git,
            state_file: path("state.json"),
            accept_tasks: false,
            accept_raw: false,
            task_concurrency: 1,
        };
        Setup {
            dir,
            config,
            ca,
            calls,
        }
    }

    fn result(host_id: &str, key: &str) -> RegentTaskReport {
        let now = chrono::Utc::now();
        RegentTaskReport::from(
            key.to_string(),
            host_id.to_string(),
            Mode::Assess,
            now,
            now,
            Ok(ManagedHostStatus::compliant()),
        )
    }

    #[tokio::test]
    async fn external_ca_reports_and_sets_refused_outcomes_aside() {
        let setup = setup("external", TlsMode::ExternalCa).await;
        let (cert, key) = setup.ca.leaf("web-01");
        std::fs::create_dir_all(setup.dir.join("tls")).unwrap();
        std::fs::write(&setup.config.cert_path, cert).unwrap();
        std::fs::write(&setup.config.key_path, key).unwrap();

        let reporter = Reporter::new(&setup.config, "web-01").unwrap();
        reporter
            .record(
                &result("web-01", "k1"),
                &StateSource {
                    revision: Some("abc123".to_string()),
                    repo: "https://git.example/infra.git".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        reporter
            .record(&result("someone-else", "k2"), &StateSource::default(), None)
            .unwrap();
        reporter.flush().await.unwrap();

        assert_eq!(
            setup.calls.lock().unwrap().reported,
            vec!["web-01".to_string()]
        );
        assert_eq!(
            setup.calls.lock().unwrap().reporters[0],
            (
                vec![("env".to_string(), "prod".to_string())],
                "https://git.example/infra.git".to_string()
            )
        );
        assert!(reporter.spool.entries().unwrap().is_empty());
        assert_eq!(
            setup.dir.join("spool/rejected").read_dir().unwrap().count(),
            1
        );
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    #[tokio::test]
    async fn built_in_ca_enrolls_then_renews() {
        let mut setup = setup("builtin", TlsMode::BuiltInCa).await;
        std::fs::write(setup.dir.join("enrollment.token"), "token-web-01\n").unwrap();

        // no certificate yet: enrollment with the token, then the report
        let reporter = Reporter::new(&setup.config, "web-01").unwrap();
        reporter
            .record(&result("web-01", "k1"), &StateSource::default(), None)
            .unwrap();
        reporter.flush().await.unwrap();
        {
            let calls = setup.calls.lock().unwrap();
            assert_eq!(
                (calls.enrolled, calls.renewed, calls.reported.len()),
                (1, 0, 1)
            );
        }

        // certificate inside the renewal window: renewed over mTLS
        // (the test CA issues certificates valid until 4096: use the widest window)
        setup.config.renew_before_sec = u64::MAX;
        let reporter = Reporter::new(&setup.config, "web-01").unwrap();
        reporter
            .record(&result("web-01", "k2"), &StateSource::default(), None)
            .unwrap();
        reporter.flush().await.unwrap();
        let calls = setup.calls.lock().unwrap();
        assert_eq!(
            (calls.enrolled, calls.renewed, calls.reported.len()),
            (1, 1, 2)
        );
        drop(calls);
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    #[tokio::test]
    async fn a_pass_streams_its_live_view_and_reports_its_log() {
        use regent_sdk::DesiredState;
        use regent_sdk::hosts::managed_host::ManagedHostBuilder;
        use regent_sdk::hosts::transports::{Connection, TargetUser};
        use regent_sdk::task::RegentTask;

        let setup = setup("live", TlsMode::ExternalCa).await;
        let (cert, key) = setup.ca.leaf("web-01");
        std::fs::create_dir_all(setup.dir.join("tls")).unwrap();
        std::fs::write(&setup.config.cert_path, cert).unwrap();
        std::fs::write(&setup.config.key_path, key).unwrap();
        let reporter = Reporter::new(&setup.config, "web-01").unwrap();

        let mut builder = ManagedHostBuilder::new(
            "web-01",
            "localhost",
            Some(Connection::Localhost(TargetUser::current_user())),
        );
        builder.set_host_lock(None);
        let state = DesiredState::from_raw_yaml(
            "Attributes:\n  - Name: echo\n    Become: !None\n    Detail: !CommandCheck\n      Cmd: \"echo hello\"\n",
        )
        .unwrap();
        let mut task = RegentTask::from(builder, state, Mode::Assess);
        let (sink, live) = reporter.start_live();
        task.enable_live(Some(sink));
        let result = task.run(None).await;
        task.disable_live();
        let log = live.finish().await;
        assert!(!log.updates().is_empty());
        reporter
            .record(&result, &StateSource::default(), Some(&log))
            .unwrap();
        reporter.flush().await.unwrap();

        let calls = setup.calls.lock().unwrap();
        assert_eq!(
            calls.live.len(),
            log.updates().len(),
            "every update streamed"
        );
        assert!(calls.live.iter().all(|(host, _)| host == "web-01"));
        assert_eq!(calls.run_logs, vec![log.updates().len()]);
        drop(calls);
        let _ = std::fs::remove_dir_all(&setup.dir);
    }

    #[tokio::test]
    async fn the_state_and_the_tasks_come_from_regency() {
        let setup = setup("agent", TlsMode::ExternalCa).await;
        let (cert, key) = setup.ca.leaf("web-01");
        std::fs::create_dir_all(setup.dir.join("tls")).unwrap();
        std::fs::write(&setup.config.cert_path, cert).unwrap();
        std::fs::write(&setup.config.key_path, key).unwrap();
        let mut regency = setup.config.clone();
        regency.state_source = crate::config::StateSourceKind::Regency;
        regency.accept_tasks = true;
        regency.accept_raw = true;
        let toml = format!(
            "Reporting = \"Regency\"\n[Git]\nbranch = \"main\"\nlocal_path = \"{dir}/repo\"\ndesired_state_path = \"x.yaml\"\n[SystemIntegration]\nlog_level = \"Info\"\nlog_format = \"Raw\"\n[Behavior]\nmode = \"Assess\"\ninterval_sec = 30\n[HostLock]\nenabled = false\n",
            dir = setup.dir.display()
        );
        let mut config: crate::config::RegOpsConfig = toml::from_str(&toml).unwrap();
        config.regency = Some(regency.clone());
        let reporter = Reporter::new(&regency, "web-01").unwrap();

        // the state: received, kept on disk, one pass per assignment
        let store = crate::agent::Store::open(&regency.state_file);
        let watch = tokio::spawn(crate::agent::watch_state(
            regency.clone(),
            "web-01".into(),
            store.clone(),
            reporter.clone(),
        ));
        for _ in 0..100 {
            if store.get().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        watch.abort();
        let state = store.get().expect("state received");
        assert_eq!(state.effective_revision, "e1");
        assert_eq!(
            crate::agent::Store::open(&regency.state_file).get(),
            Some(state)
        );
        crate::agent::regency_pass(&config, "web-01", &store, &reporter)
            .await
            .unwrap();
        reporter.flush().await.unwrap();

        // a task sent twice runs once, its report goes first, then Done; a
        // raw command sent twice runs once, its output then its end
        let channel = tokio::spawn(crate::agent::serve_channel(
            config.clone(),
            regency.clone(),
            "web-01".into(),
            reporter.clone(),
        ));
        for _ in 0..200 {
            if setup
                .calls
                .lock()
                .unwrap()
                .answers
                .iter()
                .filter(|a| a.starts_with("done:") || a.starts_with("raw_done:"))
                .count()
                == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        channel.abort();
        let calls = setup.calls.lock().unwrap();
        let key = "run:c1:web-01:git/web";
        let raw_key = "repl:s1:c2:web-01";
        let of = |key: &str| -> Vec<String> {
            calls
                .answers
                .iter()
                .filter(|a| a.ends_with(&format!(":{key}")))
                .cloned()
                .collect()
        };
        assert_eq!(
            of(raw_key),
            [format!("accepted:{raw_key}"), format!("raw_done:{raw_key}")]
        );
        assert_eq!(String::from_utf8_lossy(&calls.raw_output), "hi from raw");
        assert_eq!(calls.raw_ends.len(), 1);
        assert_eq!(
            calls.raw_ends[0].outcome.clone().unwrap(),
            regent_sdk::hosts::raw::RawExit::Status(3)
        );
        assert_eq!(calls.raw_ends[0].output_bytes, 11);
        assert_eq!(
            of(key),
            [
                format!("accepted:{key}"),
                format!("accepted:{key}"),
                format!("done:{key}")
            ]
        );
        assert_eq!(calls.assignments, ["git/web", "git/web"]);
        assert_eq!(calls.reported.len(), 2);
        drop(calls);
        let _ = std::fs::remove_dir_all(&setup.dir);
    }
}
