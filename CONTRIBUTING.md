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
| Documentation | `mise run docs` to preview it at http://localhost:4321, and `python3 .github/scripts/check_docs_drift.py`, which fails when the docs and the code disagree on a command, a flag, a config key or a URL scheme, or when a link is broken |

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

[CLAUDE.md](CLAUDE.md) has the full module map and the rules the code follows. Read its "Critical Rules" before your first change: commands come from one enum, prompts use `inquire`, and each config field needs a default, a documented entry and a schema entry. [Build from source](https://clement-tourriere.github.io/dbcrust/user-guide/development/#build-features) lists the build features. [gui/ARCHITECTURE.md](gui/ARCHITECTURE.md) covers the app's design.

## Pull requests

- Keep one change per pull request, with tests for it. Tests are inline `#[cfg(test)]` modules next to the code.
- Write commit messages as [Conventional Commits](https://www.conventionalcommits.org/), for example `fix(mongodb): keep the sort order in find()`. The changelog is generated from them.
- Update the documentation when behavior changes. A new backslash command goes in `docs/src/content/docs/reference/backslash-commands.md`.
- From 1.0, the [stability policy](https://clement-tourriere.github.io/dbcrust/reference/stability/) lists what cannot change in a 1.x release. A change to a flag, an exit code, the JSON output or a config key needs a reason and a deprecation period.
- Dependency changes follow the rules [below](#dependency-updates).

## The build cache

Cargo commands run through mise go through [Mr Boxington](https://mr-boxington.jdx.dev/) (`mbx`). Compiled crates are shared between branches and worktrees, and `target/` becomes a link to a directory with a size limit.

```bash
mise exec -- mbx doctor         # check that Cargo uses the cache
mise run cache:stats            # savings and disk use
mise run cache:gc -- --dry-run  # what a cleanup would remove
MBX_DISABLE=1 cargo build       # one build without the cache
```

An editor or an agent that calls `~/.cargo/bin/cargo` directly bypasses it. DuckDB's build script cannot be cached: give it its own directory with `CARGO_TARGET_DIR=.target-duckdb` and plain Cargo.

## The desktop app

`gui/` is a Cargo workspace of its own, with its own `Cargo.lock` and `target/`. [Rune](https://github.com/anomalyco/rune), its UI framework, is a Git dependency, and keeping it apart means a build of the command line never downloads it. Commands at the root do not see the app: use the `gui:*` tasks or `--manifest-path gui/Cargo.toml`.

```bash
mise run gui:dev            # run it
mise run gui:test           # backend and end-to-end tests, without a display
mise run gui:lint           # clippy
mise run gui:screenshots    # render the images of the documentation again
```

- On Linux, the build needs `libxkbcommon-dev` and `libwayland-dev`, and a window needs `libxkbcommon-x11-0` and a Vulkan driver. Without a graphics card, install `mesa-vulkan-drivers` and set `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json`.
- When a dependency of the root workspace or of a crate in `crates/` changes, refresh the app's lockfile too: `mise exec -- cargo update --workspace --manifest-path gui/Cargo.toml`. CI builds with `--locked` and fails when it is stale.
- `gui/Cargo.toml` repeats the package data, lints, profiles and dependencies it shares with the root. A test checks that they match.
- Release packaging is described in [gui/bundle/macos/README.md](gui/bundle/macos/README.md) (signed macOS DMG), [gui/bundle/linux/README.md](gui/bundle/linux/README.md) (Linux `.tar.gz` and `.deb`), and [gui/bundle/windows/README.md](gui/bundle/windows/README.md) (Windows `.zip` and Inno Setup installer).

## Add a connector

1. Create `crates/driver-NAME`. It depends on `dbcrust-core` and its SDK only.
2. In `crates/drivers`, add an optional dependency, a feature of the same name and one row in the `connectors!` table. A missing row does not compile.
3. In the root `Cargo.toml`, add `NAME = ["dbcrust-drivers/NAME"]`.
4. Decide if it is in the default build. A light connector is added to `bundled`, with a note in the changelog, and to the engine list of `gui/core/Cargo.toml`. A heavy one stays out, and users turn it on with `--features NAME`.
5. Add it to `.github/scripts/check_features.sh` (used by both CI and `mise run check:features`). If its `cargo check` is slow, give it its own workflow, as `duckdb.yml` does.
6. Write its page in `docs/src/content/docs/user-guide/`, with the headings the other engines have, a row in `engines.md` and its schemes in `reference/url-schemes.md`. The docs check asks for all three.

## Dependency updates

- Dependabot opens one monthly lockfile-only pull request covering both `Cargo.lock` and `gui/Cargo.lock` (so it never edits a manifest and leaves the other lockfile stale). Major bumps and exact pins (`=x.y.z`) are moved by hand.
- Update one crate at a time, after you read its release notes, its advisories and the crates it brings in. No blanket `cargo update`. Keep a breaking upgrade in its own pull request.
- A new release must be at least 24 hours old, a security fix included. CI checks every new entry of `Cargo.lock` and `gui/Cargo.lock`: its age, its checksum and that it was not withdrawn. Another source than crates.io is refused.
- Use `--locked` to build and test, so Cargo does not pick a version nobody reviewed.

```bash
cargo update -p CRATE --precise VERSION
python3 .github/scripts/check_cargo_cooldown.py --base HEAD    # Python 3.11 or later
cargo audit
cargo audit --file gui/Cargo.lock
cargo tree --locked --workspace --target all -i aws-lc-rs      # must find nothing
cargo machete --with-metadata
cargo +nightly udeps --workspace --all-targets --all-features --locked
```

For committed changes, use `--base origin/main`. For the app, run `cargo update` and `udeps` again with `--manifest-path gui/Cargo.toml`.

Some choices need care:

- **Advisories.** `.cargo/audit.toml` has one exception, for RSA in SQLx/MySQL, with its reason. Do not add another one to make CI pass.
- **`prettytable-rs`** is imported as `prettytable`. A tool that calls it unused is wrong.
- **TLS** is rustls on ring only. The AWS crates and `tiberius` choose `aws-lc-rs` by default, so they are built without their default features. `third_party/tiberius` is a copy with a small patch: [DBCRUST_PATCH.md](third_party/tiberius/DBCRUST_PATCH.md) says how to update it.
- **ClickHouse** stays at 0.15.1: 0.15.2 does not compile for 32-bit Linux.

Notes from past updates are in [docs/dependency-reviews.md](docs/dependency-reviews.md).

### Update Rune

The app pins one commit of Rune's `dev` branch.

1. Choose a commit at least a day old and read what changed.
2. Change the three `rev`s and the five patched forks in `gui/Cargo.toml`, and the entry in `REVIEWED_GIT_SOURCES` in `.github/scripts/check_cargo_cooldown.py`, together.
3. Run the cooldown check, `cargo audit --file gui/Cargo.lock` and `cargo tree --locked --manifest-path gui/Cargo.toml --workspace --target all -i aws-lc-rs`, which must find nothing.
4. Run `mise run gui:test` and `mise run gui:screenshots`.

### Check the 32-bit build

The release has a Python wheel for 32-bit Linux. A 64-bit build does not prove that it compiles. CI checks it in **Rust · slim, presets & 32-bit Python**. To do the same on Debian or Ubuntu:

```bash
sudo apt-get install gcc-multilib g++-multilib
rustup target add i686-unknown-linux-gnu
PYO3_NO_PYTHON=1 cargo check --locked -p dbcrust --lib --features python \
  --target i686-unknown-linux-gnu
```

## Releases

A maintainer releases from a clean `main`, on a machine with their GPG key:

```bash
bash .claude/skills/dbcrust-release/scripts/release.sh                      # next version from the commits
bash .claude/skills/dbcrust-release/scripts/release.sh --increment major
```

The script runs the checks, updates the versions and `CHANGELOG.md`, signs the commit and the tag, pushes them and waits. The tag starts `release.yml` (programs, GitHub release, and PyPI for a stable tag), `macos-app.yml`, and `desktop-app.yml` (Linux and Windows beta packages). No workflow changes the version: a tag pushed by a workflow does not start other workflows.

If a release fails, run its failed jobs again. If you must start **Release** by hand, choose the tag as the ref and write the same tag in the `tag` field.

## License

DBCrust is MIT licensed. By contributing, you agree that your contribution is released under the same [license](LICENSE).
