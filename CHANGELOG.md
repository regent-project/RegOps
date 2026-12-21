# Release v0.23.0

## What's Changed

### Runbooks from regency (regent-sdk 0.34.0)

Updated to regent-sdk v0.34.0 (from v0.33.0). Needs regency 0.18.0 or later
for runbooks; older regency instances simply send none.

- **States from regency carry their runbooks:** each assignment received
  (`StateSource = "Regency"`) comes with the runbooks its attributes name;
  they are kept with it in `state.json` and used by its passes, also while
  regency is unreachable. An assignment whose runbooks this regops cannot
  read keeps its previous state and is reported as not understood, like an
  unreadable desired state.
- **Tasks from regency carry their runbooks** (`accept_tasks`): ad hoc runs
  and schedules whose attributes name runbooks remediate with them.
- **Runbook runs from regency:** a runbook run on its own (regency's
  Runbooks page, `regencyctl run apply --runbook`) runs here as an Apply
  under the exclusive host lock, with its inputs; its report says whether
  the runbook succeeded. `From: Runner` runbooks stay refused.
- Remediation counts are unchanged: kept per assignment in
  `remediations.json`; runbook runs on their own do not touch them.

### Checks, runbooks and remediation limits (regent-sdk 0.33.0; v0.22.0 was never released)

Updated to regent-sdk v0.33.0 (from v0.32.0): desired states hold attributes
only; an Apply re-checks what it remediates; new checks (`HttpCheck`,
`TcpCheck`, `CommandCheck`, `ProbeCheck`), `Liveness`, `RestartOn` /
`ReloadOn`, and on Windows `IisAppPool`, `IisSite`, `WindowsFeature`.
**Breaking** (as regent-sdk's clean break): desired states with actions
(`Action:`, `OnChange`, `Always`, …) or `Exec` are refused; use a check plus
a runbook, or `RestartOn` / `ReloadOn`.

- **Runbooks from the repository:** YAML files of the `runbooks/` folder
  (`runbooks_path` in `[Git]`, a missing folder means none), named by
  attributes (`Remediate: !Runbook`, `OnFailure: !Runbook`). A runbook
  that cannot be read fails the pass.
- **`From: Runner` runbooks are refused** (regops has no runner): the
  attribute is left non-compliant with the reason in its report.
- **Remediation counts** of `RemediationLimit` kept between Applies in
  `remediations.json` of regops' state directory (`/var/lib/regops`,
  `%ProgramData%\regops`), per desired state (the repository's, or each
  assignment received from regency).
