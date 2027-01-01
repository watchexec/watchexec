# Changelog

## Next (YYYY-MM-DD)
## v6.0.3 (2027-01-01)
## Next (YYYY-MM-DD)
- Fix: a graceful stop or restart now waits for everything in the command's process group or session, and kills what's left after the grace period. Before, it only waited for the shell, which often stops before what it runs ([#716](https://github.com/watchexec/watchexec/issues/716))
- Fix: `Job::try_restart_with_signal()` no longer runs the command a second time if it had to be killed after the grace period.
## v6.0.2 (2026-12-28)
- Fix: on macOS, commands were sometimes killed before they started, when spawned as Watchexec was starting up ([#1030](https://github.com/watchexec/watchexec/issues/1030))

## v6.0.1 (2026-12-09)
## v6.0.0 (2026-10-05)
## v5.4.1 (2026-10-02)
## v5.4.0 (2026-09-03)
- Add a child spawn function for supervising processes created by external launchers.

## v5.3.1 (2026-08-24)
## v5.3.0 (2026-08-22)

- Fix: exec-replace safe shell commands to fix restart racing the old process
- Feat: add "quoted" option to allow opting in to or out of quoting of command and arguments to allow Windows shells such as cmd and PowerShell to work correctly while also allowing git-bash and Nushell to work on Windows
- Deps: nix 0.31 ([#1016](https://github.com/watchexec/watchexec/pull/1016))
- Docs: opt into 3 targets for docsrs

## v5.2.0 (2026-03-09)

- Add the ability to use `spawn_with` from process-wrap (#1013)

## v5.1.0 (2026-02-22)

- Add `is_running()` and clarify what `is_dead()` is measuring

## v5.0.2 (2026-01-20)

- Deps: process-wrap 9
- Fix: handle graceful stop when job handle dropped (#981, #982)

## v5.0.1 (2025-05-15)

## v5.0.0 (2025-05-15)

- Deps: process-wrap 8.2.1

## v4.0.0 (2025-02-09)

## v3.0.0 (2024-10-14)

- Deps: nix 0.29

## v2.0.0 (2024-04-20)

- Deps: replace command-group with process-wrap
- Deps: nix 0.28

## v1.0.3 (2023-12-19)

- Fix Start executing even when the job is running.
- Add kill-on-drop to guarantee no two processes run at the same time.

## v1.0.2 (2023-12-09)

- Add `trace`-level logging to Job task.

## v1.0.1 (2023-11-29)

- Deps: watchexec-events 2.0.1
- Deps: watchexec-signals 2.0.0

## v1.0.0 (2023-11-26)

- Initial release as a separate crate.
