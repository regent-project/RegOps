# Release v0.22.0

## What's Changed

### Checks, runbooks and remediation limits (regent-sdk 0.33.0)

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
- States and tasks received from regency carry no runbooks yet.
