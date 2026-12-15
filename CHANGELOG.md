# Changes

## S3 - Switch while typing

- Ctrl+P opens Workspace. Run sessions concurrently, keep separate drafts and return to the same trace selection.
- Distinguish unread answers from failures needing action. Seen markers survive restart.
- Added a PTY capacity ladder and drain the baseline's setup terminal before closing it.
- Back up before upgrading: older builds refuse logs containing multi-session events.

## S2 - Inspect a live reply

- Open Ctrl+O to follow committed chunks or inspect their timing and JSON after restart.
- Replay a recorded attempt offline at original speed or 10×. Missing settlement stays interrupted.

## S1 - Leave a reply running

- Start or attach to a private daemon. Type immediately, detach during an answer and return.
- Stream OpenRouter chat after explicit enablement, with editable configuration and system prompt.
- Keep committed chunks and interrupted attempts in SQLite. Retry an interrupted request explicitly.
