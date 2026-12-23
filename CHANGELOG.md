# Release v0.25.0

## What's Changed

### Runbook inputs: a default, or required (regent-sdk 0.36.0)

Updated to regent-sdk v0.36.0 (from v0.35.0).

- **Changed behaviour:** a runbook input without a `Default` is now required:
  a run missing it is refused before anything runs. It used to be left unset
  unless it said `Required: true`. Give it a `Default` (e.g. `''`) to keep it
  optional.
- `Required` in a runbook is accepted and ignored: existing files still load.
