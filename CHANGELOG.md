# Release v0.27.2

## What's Changed

### Package checks (regent-sdk 0.37.1)

The next Assess may report hosts that were wrongly compliant.

- **Fedora 41 and later:** a missing package no longer passes as installed.
- **Debian, Ubuntu:** nor does a package removed but not purged.
- **`Alloy` and `FluentBit`** can be compliant on Debian 12 and later without
  `/etc/apt/sources.list`; `FluentBit` installs `gnupg` and `NodeExporter`
  installs `tar` when missing.
- Package installs get 10 minutes by default (was 1), full upgrades 30
  (was 5).
