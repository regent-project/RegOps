# Release v0.19.0

## What's Changed

### Ansible desired states

The desired state file can now hold an Ansible role stack instead of
regent-sdk attributes; the engine follows the file (built on regent-sdk
0.28.x's automation engines):

```yaml
!Ansible
Path: ansible          # folder holding roles/ and requirements.yml (default: the repository's root)
Stack:
  - Role: baseline
    Vars: { ntp_servers: [ntp1.example.com] }
  - Role: nginx
```

- Each pass runs the play on localhost with `ansible-playbook`, from the
  local clone at the commit just pulled (no second download, no
  credentials passed on): `Assess` in check mode, `Apply` as a normal run.
  Roles run in stack order, vars merge shallow, last wins (as Ansible does);
  facts are always gathered.
- A check-mode pass that found nothing to change but could not check every
  task (`command`, `shell`) is reported as *partially assessed*, never
  compliant.
- `requirements.yml` is installed once per commit into the cache; no
  Galaxy rules are enforced (left to the repository).
- New optional `[Ansible]` section: `program_dir`, `cache_dir` (default
  `/var/lib/regops/ansible-cache`), `cache_revisions`, `cancel_grace_sec`.
- Reports carry the engine that ran; to regency, the applied state is sent
  as the role stack.
- Packages recommend `ansible-core` (2.15 or later), needed only for
  Ansible states.

### Other changes

- regent-sdk 0.28.2 (0.28.0 could not prepare a second commit of the
  repository for Ansible). Regent desired states and the configuration are
  unchanged.
