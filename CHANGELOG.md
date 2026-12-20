# Release v0.21.0

## What's Changed

### Raw shell commands of regency's REPL

With `accept_raw = true` in `[Regency]` (off by default; needs
`accept_tasks = true` too, a warning is logged otherwise), RegOps runs the
raw shell commands of regency's REPL that come on its agent channel: each
line as typed, in a terminal (PTY), as the user RegOps runs as, without the
host lock. Its output goes back to regency as it comes, then how it ended
(exit status, time limit, interrupt). Nothing is spooled: a raw command
sent twice runs once, and one that cannot be answered is never run later.
Before, every raw command was refused whatever `accept_raw` said.

Updated to regent-sdk v0.32.0 (from v0.31.2): the agent channel's
`RawDone` message.
