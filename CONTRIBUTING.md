# Contributing to DBCrust

Bug reports, fixes and new connectors are welcome. For anything larger than a fix, open an issue first so we can agree on the approach before you write the code.

Found a security problem? Do not open an issue. Follow [SECURITY.md](SECURITY.md).

## Set up

You need [mise](https://mise.jdx.dev/) 2026.8.16 or later. It installs the pinned Rust toolchain (1.91 or later) and the other tools. Without mise, `./bin/mise` works the same way.

```bash
git clone https://github.com/clement-tourriere/dbcrust.git
cd dbcrust
mise install
```

Run Cargo through mise (`mise run …` or `mise exec -- cargo …`) so builds use the shared build cache.

## Build, test, lint

```bash
mise run build:dev         # command line, debug build
mise run test              # Rust tests
mise run lint              # clippy, same flags as CI
mise run fmt               # format
mise run check             # fmt, clippy, tests, Python lint and tests
```

| If you changed | Also run |
|---|---|
| Cargo features or a driver | `mise run check:features` |
| The desktop app, or a crate it shares (`crates/app`, `crates/core`, `crates/drivers`, `crates/docker`, `crates/secrets`) | `mise run gui:test` and `mise run gui:lint` |
| Python code | `mise run py:lint` and `mise run py:test` |
| Documentation | `mise run docs` to preview it at http://localhost:4321, and `python3 .github/scripts/check_docs_drift.py`, which fails when the docs name a command, flag or config key the code does not have |

Tests need no database. Those that use a real server are skipped unless its variable is set, for example `DATABASE_URL` for PostgreSQL.

## Where things live

| Path | Content |
|---|---|
| `src/` | The command line: argument parsing, the prompt, backslash commands, Python bindings |
| `crates/core`, `crates/app` | Shared logic: traits, formatting, the read-only guard, config, sessions |
| `crates/driver-*`, `crates/drivers` | One crate per engine, and the table that registers them |
| `crates/secrets` | The secret store |
| `crates/broker`, `crates/agent`, `crates/agent-protocol` | The credential broker, the `dbcrust-agent` client and their wire protocol |
| `gui/` | The desktop app, in its own Cargo workspace |
| `python/dbcrust/` | The Python package and the Django tools |
| `docs/` | The documentation website |
| `skills/dbcrust/` | The Agent Skill |

[CLAUDE.md](CLAUDE.md) has the full module map and the rules the code follows. Read its "Critical Rules" before your first change: commands come from one enum, prompts use `inquire`, and each config field needs a default, a documented entry and a schema entry. The [development guide](https://clement-tourriere.github.io/dbcrust/user-guide/development/) covers build features, the build cache and the desktop app. [gui/ARCHITECTURE.md](gui/ARCHITECTURE.md) covers the app's design.

## Pull requests

- Keep one change per pull request, with tests for it. Tests are inline `#[cfg(test)]` modules next to the code.
- Write commit messages as [Conventional Commits](https://www.conventionalcommits.org/), for example `fix(mongodb): keep the sort order in find()`. The changelog is generated from them.
- Update the documentation when behavior changes. A new backslash command goes in `docs/src/content/docs/reference/backslash-commands.md`.
- From 1.0, the [stability policy](https://clement-tourriere.github.io/dbcrust/reference/stability/) lists what cannot change in a 1.x release. A change to a flag, an exit code, the JSON output or a config key needs a reason and a deprecation period.
- Dependency changes follow the [dependency policy](https://clement-tourriere.github.io/dbcrust/user-guide/development/#rust-dependency-updates): no blanket upgrades, and a new release must be at least 24 hours old. CI checks this.

## License

DBCrust is MIT licensed. By contributing, you agree that your contribution is released under the same [license](LICENSE).
