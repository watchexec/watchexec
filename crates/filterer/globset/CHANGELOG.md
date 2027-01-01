# Changelog

## Next (YYYY-MM-DD)
## v8.1.0 (2027-01-01)
## Next (YYYY-MM-DD)
- Filters which name a folder now also match everything inside it ([#188](https://github.com/watchexec/watchexec/issues/188))
- Add `GlobsetFilterer::legacy_match()`, to warn when a filter like `*/file` matches `file` in the project origin, which will stop working ([#258](https://github.com/watchexec/watchexec/issues/258))
- Implement `Filterer::precheck_event`, so unwanted filesystem events are never queued.
- Fix: ignore files are read like Git reads them. Rules that couldn't be read are no longer an error. Filter and ignore globs don't change.
- Fix: the ignore files of Mercurial, Bazaar, Darcs, and Fossil are read in their own syntax.

## v8.0.9 (2026-12-28)
## v8.0.8 (2026-12-10)
## v8.0.7 (2026-12-09)
## v8.0.6 (2026-10-05)
## v8.0.5 (2026-10-02)
## v8.0.4 (2026-09-15)
## v8.0.3 (2026-09-03)
## v8.0.2 (2026-08-24)
- Add source-directory filtering from ignore files and ignore globs, with top-down ancestor semantics suitable for pruning recursive walks.
- Keep positive filters, extension filters, and exact-path whitelists event-only so they do not prune possible matching descendants.

## v8.0.1 (2026-08-22)

## v8.0.0 (2025-05-15)

## v7.0.0 (2025-02-09)

## v6.0.0 (2024-10-14)

- Deps: watchexec 5

## v5.0.0 (2024-10-13)

- Add whitelist parameter.

## v4.0.1 (2024-04-28)

- Hide fmt::Debug spew from ignore crate, use `full_debug` feature to restore.

## v4.0.0 (2024-04-20)

- Deps: watchexec 4

## v3.0.0 (2024-01-01)

- Deps: `watchexec-filterer-ignore` and `ignore-files`

## v2.0.1 (2023-12-09)

- Depend on `watchexec-events` instead of the `watchexec` re-export.

## v1.2.0 (2023-03-18)

- Ditch MSRV policy. The `rust-version` indication will remain, for the minimum estimated Rust version for the code features used in the crate's own code, but dependencies may have already moved on. From now on, only latest stable is assumed and tested for. ([#510](https://github.com/watchexec/watchexec/pull/510))

## v1.1.0 (2023-01-09)

- MSRV: bump to 1.61.0

## v1.0.1 (2022-09-07)

- Deps: update miette to 5.3.0

## v1.0.0 (2022-06-23)

- Initial release as a separate crate.
