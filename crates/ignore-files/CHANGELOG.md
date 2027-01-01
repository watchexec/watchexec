# Changelog

## Next (YYYY-MM-DD)
## v3.1.0 (2027-01-01)
## Next (YYYY-MM-DD)

- Fix: in `IgnoreFilter::new()`, earlier ignore files now override later ones in the same scope, instead of precedence depending on the order their reads finish.
- Fix: order discovered ignore files by precedence (explicit `--ignore-file` flags with later flags winning, `.ignore` over `.gitignore` over `.git/info/exclude`, and app-specific ignores over global git ignores).
- Fix: find the ignore files in directories which are ignored by one ignore file, but un-ignored by another that's nearer.
- Fix: when looking for ignore files, decide which directories to enter by the same precedence as the result, so that a `.ignore` can un-ignore what a `.gitignore` ignores.
- Perf: finding ignore files no longer slows down quadratically in folders with many ignored subfolders.
- **Breaking:** read ignore files with `gix-ignore` instead of `ignore`, to agree with Git. `Match` and `Glob` are now types of this crate, and `Error::Glob` has a boxed error.
- Fix: rules that `ignore` couldn't read, such as `foo{` or `foo\`, and files that aren't UTF-8 are no longer an error. Like for Git, they don't stop the other rules from working.
- Fix: braces in ignore files are only braces, as in Git. `*.{js,css}` doesn't match `a.js`.
- Fix: `IgnoreFilter::match_path()` no longer panics if a folder next to the path, whose name is the start of the path's, has rules.
- Fix: read the ignore files of Mercurial, Bazaar, Darcs, and Fossil in their own syntax, instead of as if they were Git's. This goes by `IgnoreFile::applies_to`.
- Fix: only find the `.hgignore` in the project origin and in the root of Mercurial repositories, like Mercurial. Those in other folders aren't used any more.
- Also find the file that is set with `darcs setpref boringfile` ([#898](https://github.com/watchexec/watchexec/issues/898)).

## v3.0.10 (2026-12-28)
## v3.0.9 (2026-12-09)
## v3.0.8 (2026-10-02)
## v3.0.7 (2026-08-24)
- Add `IgnoreFilter::match_path_or_ancestors` and `IgnoreFilter::check_dir` for top-down recursive source filtering. An ignored ancestor prunes its subtree; a descendant negation cannot reopen it.
- Expose `VCS_DIR_NAMES` so ignore discovery and clients can share the same metadata-directory list.

## v3.0.6 (2026-08-22)

- Deps: gix-config 0.59

## v3.0.5 (2026-01-20)

- Deps: gix-config 0.50
- Deps: radix-trie 0.3
- Fix: match git's behaviour for finding ignores

## v3.0.4 (2025-05-15)

- Calls to `add_globs()` and `add_file()` dynamically create a new ignore entry if there isn't one at the location of `applies_in` param. This allows users to e.g. add globs to a path that previously has no ignore files in. ([#908](https://github.com/watchexec/watchexec/pull/908))
- Deps: gix-config 0.45

## v3.0.3 (2025-02-09)

- Deps: gix-config 0.43

## v3.0.2 (2024-10-14)

- Deps: gix-config 0.40

## v3.0.1 (2024-04-28)

- Hide fmt::Debug spew from ignore crate, use `full_debug` feature to restore.

## v3.0.0 (2024-04-20)

- Deps: gix-config 0.36
- Deps: miette 7

## v2.1.0 (2024-01-04)

- Normalise paths on all platforms (via `normalize-path`).
- Require paths be normalised before discovery.
- Add convenience APIs to `IgnoreFilesFromOriginArgs` for that purpose.

## v2.0.0 (2024-01-01)

- A round of optimisation by @t3hmrman, improving directory traversal to avoid crawling unneeded paths. ([#663](https://github.com/watchexec/watchexec/pull/663))
- Respect `applies_in` scope when processing nested ignores, by @thislooksfun. ([#746](https://github.com/watchexec/watchexec/pull/746))

## v1.3.2 (2023-11-26)

- Remove error diagnostic codes.
- Deps: upgrade to gix-config 0.31.0
- Deps: upgrade Tokio requirement to 1.33.0

## v1.3.1 (2023-06-03)

- Use Tokio's canonicalize instead of dunce::simplified.

## v1.3.0 (2023-05-14)

- Use IO-free dunce::simplify to normalise paths on Windows.
- Handle gitignores correctly (one GitIgnoreBuilder per path).
- Deps: update gix-config to 0.22.

## v1.2.0 (2023-03-18)

- Deps: update git-config to gix-config.
- Deps: update tokio to 1.24
- Ditch MSRV policy (only latest supported now).
- `from_environment()` no longer looks at `WATCHEXEC_IGNORE_FILES`.

## v1.1.0 (2023-01-08)

- Add missing `Send` bound to async functions.

## v1.0.1 (2022-09-07)

- Deps: update git-config to 0.7.1
- Deps: update miette to 5.3.0

## v1.0.0 (2022-06-16)

- Initial release as a separate crate.
