# Release v0.20.0

## What's Changed

### Desired state from regency

regops can take its desired state from regency instead of a Git repository,
and run the tasks regency sends:

```toml
[Regency]
state_source = "Regency"   # "Git" (default) | "Regency"
accept_tasks = true        # default false
task_concurrency = 4
```

- With `state_source = "Regency"`, the agent gateway streams the assignments
  whose label selectors match the host, as soon as they change. `[Git]` is not
  needed then.
- The last state received is kept in `state_file`
  (`/var/lib/regops/state.json`) and applied while regency is unreachable.
- Each assignment runs as a pass of its own. Its report carries the assignment
  and its revision, so regency colours each assignment of the host.
- While regency pauses the host, `Apply` passes only assess.
- An assignment this version cannot read (written for a newer regent-sdk)
  keeps its previous state and is reported as *not understood*.
- With `accept_tasks = true`, the host opens an agent channel to regency over
  its existing mTLS connection. It runs the ad hoc runs, schedules and Regent /
  Ansible REPL commands regency sends, `task_concurrency` at a time, and
  reports them through the spool. A task sent twice runs once. Cancelling the
  job in regency stops it between attributes.
- Raw shell commands of regency's REPL are refused for now (`accept_raw` is
  read but not honoured yet).
- `host_vars = { name = "value" }` in `[Regency]`: the host's variables for
  the templates of its desired state (`{{ name }}`), like a regency host
  definition's.

### Ansible: playbooks, inventories, Vault

- The state file's `!Ansible` can name a `Playbook` of the repository (run
  against this host only, with extra `Vars`) instead of a role `Stack`.
- `Inventory`: the repository's Ansible inventory. Its groups, `group_vars`
  and `host_vars` apply to this host, named by its host id.
- `[Ansible] vault_password`: the Ansible Vault password, as a file
  (`{ SecRef = "/etc/regops/vault-password" }`) or an environment variable
  (`{ SecRef = "VAULT_PASSWORD", Provider = "env" }`). It is handed to
  `ansible-playbook` without being written to disk or logged.

### Breaking: `Command` is an action (regent-sdk 0.31.0)

A desired state holds **attributes** (checked, they make the compliance
state) and **actions** (side effects with no check, like Puppet's `exec` or
Ansible's handlers). `Command` is now an action:

```yaml
- Name: reload nginx       # runs when an earlier attribute was remediated
  Action: !Service
    Name: nginx
    Do: Reload
- Name: uptime             # runs at every Apply
  Always: true
  Action: !Command
    Cmd: uptime
```

A state file with `Detail: !Command` is refused and the error says what to
write instead. For a command guarded by a check, use the new `Exec` attribute
(`Detail: !Exec { Cmd: ..., Unless: ... }` or `Creates: <path>`). A failed
action never changes the compliance state; reports list it.

### Other changes

- regent-sdk 0.31.1 (from 0.28.2).
- Fix: a `LineInFile` `!Absent` removing a line from the middle of a file
  no longer reports a failed remediation although the line was deleted
  (regent-sdk 0.31.1).
