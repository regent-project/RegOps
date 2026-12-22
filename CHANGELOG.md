# Release v0.24.0

## What's Changed

### `From: Runner` runbooks through regency (regent-sdk 0.35.0)

Updated to regent-sdk v0.35.0 (from v0.34.0). Needs regency 0.20.0 or later.

- **`From: Runner` runbooks run on the runner** (`accept_tasks`): when a
  task sent by regency names a runbook that must run from the runner
  (an attribute's remediation, or a runbook run on its own), regops asks
  the runner that sent the task over the agent channel and waits for its
  answer; the runner decides what runs from the task it sent. The answer
  is in the task's report like any runbook's. With an older regency the
  request goes unanswered until the task is cancelled; a closed channel
  gives a refused runbook.
- `From: Runner` runbooks of passes (the repository's state, or the state
  received from regency) stay refused: no runner sent them.
- **Remediation counts from regency:** an Apply sent by regency uses the
  counts regency sent with it (regency keeps them from the reports) instead
  of the local `remediations.json`, which stays for passes.
