# RegOps

A lightweight GitOps agent written in Rust and built on top of the `regent-sdk` crate, designed for automated and reliable local configuration management.

## Features

* **Decentralized Configuration Management:** Hosts independently manage and apply their own configurations, combining autonomous local execution with the control, version history, and auditability of a central Git repository.
* **System Service Native:** Full systemd integration for seamless background execution, enabling easy startup, shutdown, and persistence (`systemctl start regops`).
* **Standardized Logging:** Automatic log capture via systemd (`journalctl -u regops`), removing the need for manual file management.
* **Two automation engines:** the desired state file holds regent-sdk attributes (Regent) or an Ansible role stack, run on localhost by `ansible-playbook` (see below).
* **Self-Update:** Optional auto-update from GitHub releases. When enabled, the agent periodically checks for new releases, downloads the appropriate package (.deb or .rpm), installs it, and restarts automatically.

## The reconciliation loop (dead simple)

```mermaid
graph TD
    Start([Start Agent Loop]) --> Pull[Pull Desired State YAML from Remote Git Repo]
    Pull --> Apply[Assess or Apply the Desired State on Localhost]
    Apply --> Sleep[Sleep for X Seconds]
    Sleep --> Start
```
## The CLI

### Running the Service

```bash
# Run the RegOps service permanently
regops run

# or just once
regops run-once
```

### Configuration Management

```bash
# Get current configuration
regops config get

# Initialize a new configuration file
regops config init \
  --repo https://github.com/your-org/your-repo.git \
  --branch main \
  --local-path /home/regops/repo \
  --desired-state-path desired_state.yaml \
  --mode apply \
  --interval-sec 60 \
  --log-level info \
  --log-format raw

# Validate configuration file
regops config validate
```

### Self-Update (Auto-Update)

RegOps can update itself from GitHub releases. Enable it in the configuration file:

```toml
[Behavior]
mode = "Assess"
interval_sec = 30
auto_update = true

[AutoUpdate]
github_api_url = "https://api.github.com/repos/regent-project/regops/releases/latest"
check_interval_sec = 3600
package_format = "Auto"   # Auto, Deb, or Rpm
```

Or via the CLI:

```bash
regops config init \
  --repo https://github.com/your-org/your-repo.git \
  --auto-update \
  --github-api-url "https://api.github.com/repos/regent-project/regops/releases/latest" \
  --auto-update-check-interval-sec 3600 \
  --package-format auto
```

When `auto_update` is `true`, an `[AutoUpdate]` section is required. The agent checks the GitHub API at the configured interval, compares the latest release tag with its own version, and if a newer version exists, downloads the matching package asset and installs it via `dpkg` or `rpm` (using the service's sudo privileges). The process then exits and systemd restarts it on the new binary.

`auto_update` defaults to `false` when omitted, so existing configurations are unaffected.


### Ansible desired states

The file at `desired_state_path` holds either regent-sdk attributes (as before)
or an Ansible role stack; the engine follows the file:

```yaml
# desired_state.yaml
!Ansible
Path: ansible          # folder holding roles/ and requirements.yml (default: the repository's root)
Stack:                 # roles run in this order; vars merged shallow, last wins (as Ansible does)
  - Role: baseline
    Vars: { ntp_servers: [ntp1.example.com] }
  - Role: nginx
    Vars: { nginx_port: 8080 }
```

Or a playbook of the repository, run against this host only, optionally with
the repository's inventory (its groups, `group_vars` and `host_vars` then apply
to this host, named by its host id):

```yaml
!Ansible
Playbook: site.yml
Inventory: inventory/hosts.ini
Vars: { release: "2.4" }   # extra vars
```

Each pass runs the play on localhost from the local clone, at the commit just
pulled: `Assess` in check mode (`--check --diff`; tasks check mode cannot run,
such as `command` / `shell`, make the pass *partially assessed*), `Apply` as a
normal run. Facts are always gathered; roles declare their own `become:`
(the regops user needs non-interactive sudo, as for Regent states).
`requirements.yml` is installed once per commit; pinning and signatures are up
to the repository. It needs `ansible-core` (2.15 or later) on the host (a
recommended package of the deb and rpm). Optional settings:

```toml
[Ansible]
# program_dir = "/usr/bin"                    # default: PATH
cache_dir = "/var/lib/regops/ansible-cache"   # mirror of the clone, prepared commits
cache_revisions = 4
cancel_grace_sec = 30
# Ansible Vault password (never written to disk or logged): a file, or
# { SecRef = "VAULT_PASSWORD", Provider = "env" } for an environment variable
vault_password = { SecRef = "/etc/regops/vault-password" }
```

### Checks and runbooks

A desired state holds attributes only (regent-sdk 0.33.0). An Apply
re-checks each attribute it remediates. A check (`HttpCheck`, `TcpCheck`,
`CommandCheck`, `ProbeCheck`) or any attribute can name a **runbook** as its
remediation; the runbooks are YAML files of the repository's `runbooks/`
folder (`runbooks_path` in `[Git]`), with their script files next to them or below:

```yaml
# desired_state.yaml
Attributes:
  - Name: myapp answers
    Become: !None
    Detail: !ProbeCheck
      AnyOf:
        - !Http { Url: 'http://localhost:8080/api/ping?db=sales', Status: [200] }
        - !Http { Url: 'http://localhost:8080/api/ping?db=stock', Status: [200] }
    Remediate: !Runbook { Name: restart-myapp }
    RemediationLimit: 3

# runbooks/restart-myapp.yaml
Name: restart-myapp
From: Host
Actions:
  - Become: !Sudo
    Detail: !Service { Name: myapp, Do: Restart }
```

An existing script runs unchanged, with the files it needs:

```yaml
# runbooks/purge-logs.yaml
Name: purge-logs
Description: Delete old application logs
RunbookUrl: https://wiki.example.com/purge-logs   # for people: never run
From: Host
Actions:
  - Detail: !Script
      Interpreter: Bash               # Sh, Python, Pwsh, !Other { Program: perl }...
      Entrypoint: purge.sh
      Include: ['lib/**', 'config/*.txt']
      Exclude: ['*_test.sh']
      Args: ['--days', '7']
      StopOnError: false              # the script's own exit code decides
```

Paths are relative to the runbook's folder and cannot leave it (no `..`).
When the scripts live elsewhere in the repository, set `scripts_path` in
`[Git]`: the paths of every runbook are then relative to that folder (`"."` =
the repository's root, so `Entrypoint: tools/purge.sh`). Symbolic links are refused, and an `Include` matching
nothing is an error. The host needs the interpreter: nothing is installed.

In its passes regops runs `From: Host` runbooks only: an attribute naming a
`From: Runner` runbook is left non-compliant, with the reason in the report. After
`RemediationLimit` failed remediations in a row (default 3), later Applies
stop remediating the attribute until it is compliant again; the counts are
kept in `/var/lib/regops/remediations.json` (`%ProgramData%\regops\…` on
Windows). A runbook file that cannot be read fails the pass, like an invalid
desired state.

States received from regency (`StateSource = "Regency"`) come with the
runbooks their attributes name (regency 0.18.0 or later), kept with the last
state in `state.json`; the repository's `runbooks/` folder is then not read.
With `accept_tasks`, regency can also run a runbook on its own on this host
(an ad hoc runbook run, an Apply under the host lock). In tasks sent by
regency (0.20.0 or later), `From: Runner` runbooks run on the runner that
sent the task, asked over the agent channel, and an Apply uses the
remediation counts regency sends instead of `remediations.json`.

### Reporting to regency

By default RegOps is standalone: reports are only logged. To report every pass to
[regency](https://github.com/regent-project)'s endpoint, set the top-level
`Reporting` key (before the first `[Section]` of the file) and add a `[Regency]`
section:

```toml
Reporting = "Regency"

[Regency]
endpoint = "https://regency.example.com:8443"
ca_cert_path = "/etc/regops/regency-ca.pem"   # CA of the agent gateway's server certificate
# host_id = "web-01"         # default: hostname; must equal the host's id in regency inventories
tls_mode = "ExternalCa"      # ExternalCa | BuiltInCa | SelfSigned
```

Each pass runs the desired state as a regent-sdk `RegentTask`, so the report is
the same `RegentTaskReport` regency's runners produce. It is written to an on-disk
spool (`/var/lib/regops/spool` by default) and pushed over gRPC/mTLS by a separate
task: the compliance loop never waits for the network, and a report is deleted
only once the agent gateway accepted it (retried with the same idempotency key).
Reports the agent gateway refuses for good go to `spool/rejected/`.

Live view: while a pass runs, RegOps streams what it does (attributes, commands and
their output, secrets redacted) to the agent gateway (`live = true`, default), so regency
shows it as it happens. This is best effort: nothing is retried, and the pass never
waits for it. The log of the pass (up to `run_log_max_bytes`, 1 MiB by default) is
sent with its report, through the spool, for regency's history.

Fleet model: each report also carries the host's labels (`labels = { env =
"prod", role = "web" }` in `[Regency]`), which put it in regency's inventories and
assignments, and where its desired state comes from (repository URL without
credentials, branch, file, commit) with the state itself. regency shows whether the
host runs the latest commit of its repository (when that repository is one of
regency's Git sources) and whether its state matches the one its assignment gives.

Desired state from regency (`state_source = "Regency"` in `[Regency]`, instead of
`"Git"`): the host takes the assignments whose label selectors match it, streamed
by the agent gateway as soon as they change; `[Git]` is not needed then. The last
state received is kept in `state_file` (`/var/lib/regops/state.json`) and applied
while regency is unreachable. Each assignment is a pass of its own, reported with
its assignment, so regency colours each of them. While regency pauses the host,
`Apply` passes only assess. An assignment this RegOps cannot read (written for a
newer regent-sdk) keeps its previous state and is reported as not understood.
Templates in those states (`{{ name }}`) take the host's variables from
`host_vars = { name = "value" }` in `[Regency]`, as a regency host definition does.

Tasks from regency (`accept_tasks = true`, off by default): ad hoc runs,
schedules and Regent / Ansible REPL commands that regency sends to the host over
the same mTLS connection, `task_concurrency` at a time. A task sent twice runs
once.

Raw shell commands of regency's REPL (`accept_raw = true`, off by default, needs
`accept_tasks` too): each line runs on the host as typed, in a terminal (PTY), as
the user RegOps runs as (`regops` with the packaged unit; `sudo` only as far as
its sudoers rules allow), without the host lock,
like a person logged on the host. Its output goes back to regency as it comes,
then its exit status; nothing is spooled (a command is never run twice, nor
later). Who may type them is decided in regency (Cedar action `repl.raw`).

Client certificate (`tls_mode`):

- `ExternalCa` (default): issued by your PKI; set `cert_path` / `key_path`.
- `BuiltInCa`: put the enrollment token generated by a regency admin in the file
  named by `enrollment_token_path`; RegOps obtains its certificate once, then renews
  it automatically (`renew_before_sec`).
- `SelfSigned`: RegOps generates its certificate and logs its SHA-256 fingerprint;
  approve it in regency.

The host id must be a valid DNS name (it is the certificate's subject alternative
name). See [default_config/config.toml](default_config/config.toml) for every key.

## Contributing

We welcome contributions and feedback ! This project needs help with:

- **Linux distributions integration** : Right now we only ship for Debian-based distributions. We want to extend our CI to Fedora/CentOS/RHEL ecosystem, and others as well !
- **Git authentication systems** : Right now we expect the git repository to be fully accessible. We want to handle modern git authentication mechanisms.

**Join the conversation** [Regent Discord](https://discord.gg/2gxAW7uzsx)


## License

RegOps is licensed under the [Apache License, Version 2.0](LICENSE).