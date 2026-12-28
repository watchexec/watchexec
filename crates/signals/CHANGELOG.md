# Changelog

## Next (YYYY-MM-DD)
## v5.1.3 (2026-12-28)
## Next (YYYY-MM-DD)
## v5.1.2 (2026-12-09)
## v5.1.1 (2026-08-24)
## v5.1.0 (2026-08-22)

- propagate Unix job-control signals
- add first-class SIGSTOP etc
- adopt release-plz
- upgrade to nix 0.31 ([#1016](https://github.com/watchexec/watchexec/pull/1016))
- opt some crates into 3 targets for docsrs

## v5.0.1 (2026-01-20)

## v5.0.0 (2025-05-15)

- Deps: nix 0.30

## v4.0.1 (2025-02-09)

## v4.0.0 (2024-10-14)

 - Deps: nix 0.29

## v3.0.0 (2024-04-20)

- Deps: miette 7
- Deps: nix 0.28

## v2.1.0 (2023-12-09)

- Derive `Hash` for `Signal`.
- Add `Continue`, `Suspend`, and `TerminalSuspend` as first-class signals.

## v2.0.0 (2023-11-29)

- Deps: upgrade nix to 0.27

## v1.0.1 (2023-11-26)

Same as 2.0.0, but yanked.

## v1.0.0 (2023-03-18)

- Split off new `watchexec-signals` crate (this one), to have a lightweight library that can parse
  and represent signals as handled by Watchexec.
