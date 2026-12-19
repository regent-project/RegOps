# Release v0.20.1

## What's Changed

Updated to regent-sdk v0.31.2 (from v0.31.1):

- `Apt` `SystemUpToDate`: an assessment lists the packages an Apply would
  upgrade, in the "Not compliant" log line ("Upgrade 4 package(s): dpkg,
  login, perl-base, passwd") and in the report sent to regency.
- `Apt` `SystemUpToDate` now checks for updates with the attribute's
  `Become`: the assessment failed with "Permission denied" unless regops
  ran as root.
- Attributes that read the host without `Become` while their remediation
  wrote with it are fixed: `LineInFile` on a file only root can read (never
  compliant, the line appended again at every pass), `Cron` (the crontab
  of the wrong user read: rewritten at every pass), `AptRepo` / `DnfRepo`
  with a repository file only root can read, `Ollama`, `Onnx`.
- `AptRepo` writes `/etc/apt/sources.list.d/<Filename>.list` or
  `.sources` as documented (it wrote a file named `Filename` in the working
  directory, never read by apt). Switching a repository's format removes
  the other file; `Absent` removes both. `CacheUpToDate: true` no longer
  keeps it non-compliant. A `Filename` with the extension, or `Present`
  without `Format`, is now refused.
- When sudo refuses to run a command, attributes report sudo's own message
  instead of a missing command ("Service management commands (systemctl)
  are not available").

After upgrading, a host where an `AptRepo` attribute already ran keeps the
stray file `Filename` in regops' working directory (`/home/regops` for the
service): remove it.
