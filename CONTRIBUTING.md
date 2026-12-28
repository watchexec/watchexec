# Contribution guidebook


This is a fairly free-form project, with low contribution traffic.

Maintainers:

- Félix Saparelli (@passcod) (active)
- Matt Green (@mattgreen) (original author, absent for a while now)

There are a few anti goals:

- Calling watchexec is to be a **simple** exercise that remains intuitive. As a specific point, it
  should not involve any piping or require xargs.

- Watchexec will not be tied to any particular ecosystem or language. Projects that themselves use
  watchexec (the library) can be focused on a particular domain (for example Cargo Watch for Rust),
  but watchexec itself will remain generic, usable for any purpose.


## Debugging

To enable verbose logging in tests, run with:

```console
$ env WATCHEXEC_LOG=watchexec=trace,info RUST_TEST_THREADS=1 RUST_NOCAPTURE=1 cargo test --test testfile -- testname
```

To use [Tokio Console](https://github.com/tokio-rs/console):

1. Add `--cfg tokio_unstable` to your `RUSTFLAGS`.
2. Run the CLI with the `dev-console` feature.


## PR etiquette

- Maintainers are busy or may not have the bandwidth, be patient.
- AI assistance is not prohibited, but must be disclosed. This can be a
  `Co-authored-by: Name <email>` commit trailer or similar. There must also be [a person behind the
  PR](#ai-and-people).
- Do _not_ change the version number in the PR.
- Do _not_ change Cargo.toml or other project metadata, unless specifically asked for, or if that's
  the point of the PR (like adding a crates.io category).

Apart from that, welcome and thank you for your time!

### AI and people

Use whatever tools you like to write a change, but a person has to be the one contributing it. That
means someone who:

- wants this particular change, and can say why in their own words;
- asked for the PR to be opened, after looking at what's in it;
- reads the review, and decides what to do about it. An agent can help you write a reply, but
  shouldn't be holding the conversation for you.

Please don't point an agent at the issue tracker to find things to fix, or leave one to open PRs and
answer comments in the background. Reviewing takes a person's time and attention, and it's only fair
that there's a person on the other side. PRs which seem to have nobody behind them may be closed
without a review, even if the code is fine.

If you'd like to help but don't have a change in mind, the tokens are appreciated, but they're not
what the project is short of. [A donation](https://liberapay.com/passcod) goes further.


## Releasing

Releases are prepared by release-plz. It maintains a release PR on GitHub with version bumps,
dependency updates, changelogs, and cargo-semver-checks results. Review and merge that PR to publish
the crates and create their tags. Merging any other PR does not publish a release.

Each workspace crate must configure crates.io trusted publishing for this repository, using
`.github/workflows/release-plz.yml` as the workflow. No crates.io token is stored in GitHub.

## Overview

The architecture of watchexec is roughly:

- sources gather events
- events are debounced and filtered
- event(s) make it through the debounce/filters and trigger an "action"
- `on_action` handler is called, returning an `Outcome`
- outcome is processed into managing the command that watchexec is running
  - outcome can also be to exit
- when a command is started, the `on_pre_spawn` and `on_post_spawn` handlers are called
- commands are also a source of events, so e.g. "command has finished" is handled by `on_action`

And this is the startup sequence:
- init config sets basic immutable facts about the runtime
- runtime starts:
  - source workers start, and are passed their runtime config
  - action worker starts, and is passed its runtime config
- (unless `--postpone` is given) a synthetic event is injected to kickstart things

## Guides

These are generic guides for implementing specific bits of functionality.

### Adding an event source

- add a worker for "sourcing" events. Looking at the [signal source
  worker](https://github.com/watchexec/watchexec/blob/main/crates/lib/src/sources/signal.rs) is
  probably easiest to get started here.

- because we may not always want to enable this event source, and just to be flexible, add [runtime
  config](https://github.com/watchexec/watchexec/blob/main/crates/lib/src/config.rs) for the source.

- for convenience, probably add [a method on the runtime
  config](https://github.com/watchexec/watchexec/blob/main/crates/lib/src/config.rs) which
  configures the most common usecase.

- because watchexec is reconfigurable, in the worker you'll need to react to config changes. Look at
  how the [fs worker does
  it](https://github.com/watchexec/watchexec/blob/main/crates/lib/src/sources/fs.rs) for reference.

- you may need to [add to the event tag
  enum](https://github.com/watchexec/watchexec/blob/main/crates/events/src/event.rs).

### Adding a CLI option

Options live in [`crates/cli/src/args/`](https://github.com/watchexec/watchexec/tree/main/crates/cli/src/args),
in the file for their section (`help_heading`). Every visible option needs a `display_order`, which
sorts it **alphabetically by long name** within its section of `--help` and the manpage.

The number is not a priority, nor the next free number. It is:

> 10 × the position in the alphabet of the first letter of the long name, plus its rank among the
> options of the same section which start with that letter, counting from 0

| a | b | c | d | e | f | g | h | i | j | k | l | m |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 10 | 20 | 30 | 40 | 50 | 60 | 70 | 80 | 90 | 100 | 110 | 120 | 130 |

| n | o | p | q | r | s | t | u | v | w | x | y | z |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 140 | 150 | 160 | 170 | 180 | 190 | 200 | 210 | 220 | 230 | 240 | 250 | 260 |

- Use the long name as typed, not the Rust field name or the short flag: `signal_map` is
  `--map-signal`, so it goes under M, at 130. An option with only a
  short flag, like `-n`, uses that letter as its name.
- Numbers are per section. `--delay-run` (Command) and `--debounce` (Events) are both 40.
- If the new option sorts before others with the same letter, renumber those. For example, Events has
  `--emit-events-to` at 50 and `--exit-on-error` at 51. Adding `--example` would make it 51, and move
  `--exit-on-error` to 52.

A unit test checks the numbers, and prints the expected one for each option that is wrong:

```console
$ cargo test -p watchexec-cli display_order
```

Then regenerate the manpage and completions, which CI checks:

```console
$ cargo run -p watchexec-cli -- --manual > doc/watchexec.1
$ bin/completions
```

Leave `doc/watchexec.1.md` alone: it is regenerated when preparing a release.

### Process a new event in the CLI

- add an option to the
  [args](https://github.com/watchexec/watchexec/blob/main/crates/cli/src/args.rs) if necessary (see
  [Adding a CLI option](#adding-a-cli-option))

- add to the [runtime
  config](https://github.com/watchexec/watchexec/blob/main/crates/cli/src/config.rs) when
  the option is present

- process relevant events [in the action
  handler](https://github.com/watchexec/watchexec/blob/main/crates/cli/src/config.rs)

---
vim: tw=100
