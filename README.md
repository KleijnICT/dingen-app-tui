# Dingen for the terminal

A terminal client for [Dingen](https://github.com/KleijnICT/dingen-app), a
self-hosted GTD task manager. It works with any Dingen server through the
sync protocol and keeps a local replica, so it works offline.

Status: early development, nothing to install yet. The core is there (step 2);
the terminal app itself is not started.

## Technology

Rust with ratatui, for macOS and Linux.

This repository also holds the `dingen-core` crate (storage, sync and
logic) in `crates/dingen-core`, shared with
[dingen-app-linux](https://github.com/KleijnICT/dingen-app-linux). Keep it
free of terminal code.

## The core

`dingen-core` passes **version 5** of the conformance test set (sync
protocol 4): all 655 cases in 17 suites. A copy of the set is in
`spec/conformance`; refresh it with `scripts/update-spec.sh` and raise
`CONFORMANCE_VERSION` in `crates/dingen-core/src/lib.rs` when it changes.

```sh
cargo test                      # the conformance set and the sync algorithm
cargo clippy --all-targets      # lint
```

One test runs against a real server, when you name one:

```sh
DINGEN_TEST_SERVER=http://localhost:8080 DINGEN_TEST_EMAIL=you@example.com \
  DINGEN_TEST_PASSWORD=... cargo test --test server
```

What is in it: the hybrid logical clock, ULIDs, order keys, calendar dates,
repeat rules, the lists and containers, the writes for every user action, the
strict entity shapes, a replica in SQLite (records, queue, cursor) with the
client algorithm of the protocol, and the HTTP client for signing in and
syncing.

### Tags of the core

Apps pin the core to a git tag (dingen-app-linux: `tag = "core-v…"` in its
`Cargo.toml`), so every build of an app version uses the same core. Tag a
commit only when its tests and the conformance set are green, and never
move a tag.

From 1.0.0 the tags follow the feature set (decided 2 December 2026):
`core-v<major>.<minor>.<bugfix>`.

- `major.minor` is the same as Dingen's feature set: `core-v1.1.x` holds the
  rules of Dingen 1.1 (the spec and conformance set of that feature set).
- The last number counts the core's own fixes, independent of the apps that
  use it: `core-v1.0.0`, `core-v1.0.1`, `core-v1.1.0`. A fix-only release of
  an app may pin a newer `core-v1.0.x`; a new minor of the core goes with
  the apps' new minor.
- The versioning rules of all products are in `CONTRIBUTING.md` of
  [dingen-app](https://github.com/KleijnICT/dingen-app).

Before 1.0.0 the tags named the Dingen version whose rules they held
(`core-v1.0.0-beta.4`, `core-v1.0.0-beta.4.1`, `core-v1.0.0-beta.5`);
rc.1 gets `core-v1.0.0-rc.1` if the core changes for it.

```sh
git tag -a core-v1.0.1 -m "dingen-core 1.0.1: <what it fixes>"
git push origin core-v1.0.1
```

## Rules

- Data goes only through the sync protocol (version 4). Signing in, account,
  settings, calendars, agents, activity, administration, export and import
  use the endpoints documented in `spec/` (protocol.md §10–11 and api.md),
  and no others. They are in `crates/dingen-core/src/rest/`; the test
  `tests/server.rs` calls them on a running server when `DINGEN_TEST_SERVER`
  is set.
- Behaviour is defined by the spec and the conformance test set in the main
  repository (`spec/protocol.md`, `spec/entities.md`,
  `spec/conformance/*.json`). Do not translate the TypeScript code by hand:
  build against the spec and make the test set pass. This repository records
  which version of the test set it passes.
- The design follows `DESIGN.md` in the main repository, within what is
  normal on the platform. Native conventions come first.
- Commit messages in English.

## Scope of version 1: daily use

In:

- Server URL and sign-in, including two-factor authentication
- Offline use with a local replica and sync
- Inbox, Today, Upcoming, Someday and Logbook
- Areas, projects and headings
- Creating and editing tasks: date, deadline, daypart, duration, repeat,
  checklist and tags
- Search, light and dark
- Reminders scheduled locally on the device

Not yet: review, calendar events, administration, push through a relay,
quick capture from other apps, location reminders.

## Steps

1. Skeleton: project, CI, an empty app that starts
2. Core: storage, sync and logic; the conformance test set passes
3. Reading: sign-in, all lists, areas and projects
4. Writing: create, edit, complete and reorder tasks
5. Finishing: search, local reminders, light and dark, first test build

Step 2 is done for the core. Steps 1 and 3 to 5 for the terminal app are open.

## License

GPL-3.0, see [LICENSE](LICENSE).
