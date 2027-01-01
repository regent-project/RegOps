# Release v0.28.0

## What's Changed

### Lighter passes (regent-sdk 0.38.0)

The read-only commands of most attributes now run together, in one shell
instead of one per command. Same verdicts, same live view.

With sudo, its log shows one `sh -s` line for a group of commands; each command
stays in the log of the pass.

### Fixed

- **`Service` with `Enabled: false`** disabled the service, then enabled it
  again, at every Apply.
- `LineInFile` gets 5 seconds by default (was 1).
