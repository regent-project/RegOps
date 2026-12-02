# Release v0.18.0

## What's Changed

### Breaking: standard terminology

regops now uses the vocabulary of Kubernetes, PowerShell DSC, Ansible and
Puppet. Old names are **not** accepted any more: update your configuration
and your Git repository before upgrading.

- Configuration: `expected_state_path` is now `desired_state_path` (in the
  `[Git]` section). Its default file is `desired_state.yaml` (was
  `expected_state.yaml`).
- CLI: `--expected-state-path` is now `--desired-state-path`, and
  `--mode enforce` is now `--mode apply`.
- Configuration: `mode = "Enforce"` is now `mode = "Apply"`.
- Desired-state YAML follows regent-sdk 0.27.0: `Privilege: !WithSudo` is now
  `Become: !Sudo` (`!WithSudoRs` is now `!SudoRs`). See the regent-sdk
  release notes for the other renamed types.
- Reporting to regency now uses the `ReportRun` RPC (was `ReportOutcome`), so
  it needs regency 0.9.0 or later. Outcomes already in the spool are still sent:
  the wire encoding did not change.

### Other changes

- Updated to regent-sdk v0.27.0.
