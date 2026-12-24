# Release v0.27.0

## What's Changed

### Runbooks use scripts from anywhere in the repository

- New optional setting `scripts_path` in `[Git]`: the folder of the
  repository that `Entrypoint`, `Include` and `Exclude` are relative to, for
  every runbook. `"."` is the repository's root, so
  `runbooks/purge-logs.yaml` can run `tools/purge.sh` where it is.
- Unset, nothing changes: paths are relative to each runbook's own folder.
- Errors about a runbook name its file.
