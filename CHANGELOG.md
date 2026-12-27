## v1.2.0 (2026-12-27)

Oracle Database for source builds, and a desktop app on a newer Rune.

- **Oracle Database 19c+** (`oracle://`, `?sid=`, `oracle+tcps://`) is an opt-in `oracle` feature: build from a checkout with `cargo install --path . --locked --features oracle`. Release binaries, wheels and the desktop app do not include it. `--read-only` works; the agent broker refuses Oracle for now.
- **Desktop app:** clears RUSTSEC-2026-0724. Building it from source now needs Rust 1.99. On Linux it draws through Vulkan (the `.deb` depends on `libvulkan1`) and on the CPU when no Vulkan driver is present; there is no OpenGL fallback any more.

### Feat

- **oracle**: opt-in Oracle Database connector (19c+) (#69)
- **deps**: move to SQLx 0.9 and Rust 1.94 (#59)

### Fix

- **gui**: move the Rune pin to fe9b5cfd to drop zbus (RUSTSEC-2026-0724) (#70)
- **clippy**: keep the test module last in cli_core (Rust 1.101) (#65)
- **json**: show numbers inside JSON exactly as the database sent them (#61)
- **postgres**: show every built-in type the way PostgreSQL does (#60)
- **deps**: update Pygments to 2.21.0 in uv.lock (#58)
- **deps**: clear the Dependabot security alerts (#57)

## v1.1.1 (2026-12-17)

Fixes for Windows. Nothing you need on macOS or Linux.

### Fix

- **windows**: SQLite, CSV, Parquet, JSON and other local files open by their full path (`C:\dir\x.db`), in the app and the CLI. Network paths (`\\server\share`) are not covered yet (#55)
- **windows**: settings are kept. The config file was found corrupt and reset, because the paths in it were not escaped. Earlier settings may be in `config.toml.backup`, next to `config.toml` (#55)
- **windows**: saving settings or passwords retries for about a second when another program has the file open (#55)

## v1.1.0 (2026-12-17)

The desktop app comes to Linux and Windows, and every download is much smaller. The CLI and the desktop app now share one core. All of it is #53.

### Feat

- **gui**: desktop app for Linux (`.deb` and `.tar.gz`, x86_64 and arm64) and Windows (installer and portable `.zip`, x86_64). Both are unsigned betas
- **gui**: unlock or create the passphrase-protected secret store in the app, on systems without a keychain
- **completion**: the CLI completes SQL with the same engine as the desktop app: better ranking, more contexts, keywords in the case you type

### Fix

- **vault**: the CLI keeps the connection options of a Vault template, such as `sslmode`
- **explain**: full scans are found on SQLite and MySQL
- **libsql**: `BEGIN` after a comment opens a transaction
- `\ddl` keeps partial and expression indexes, and names are quoted the way each engine needs
- a saved password is found the same way from the form, a session or a recent connection

### Smaller downloads

- The macOS DMG goes from 96 MB to 19 MB (Apple Silicon) or 22 MB (Intel). The universal one is 40 MB.
- The Linux x86_64 CLI archive goes from 36 MB to 17 MB. `dbc` is now a small launcher that starts the `dbcrust` next to it.

### What you may notice

- Passwords saved for a Redis unix socket must be entered once more.
- JSON and JSONL rename duplicate columns without collisions: `a, a, a_2` gives `a, a_3, a_2`.
- Completion inserts `COUNT` without `(`.

## v1.0.0 (2026-12-16)

The first stable release. What 1.x keeps is written down in [Stability](https://clement-tourriere.github.io/dbcrust/reference/stability/).

**Coming from 0.x?** Scripts and Python code may need small changes: read [Upgrade from 0.x](https://clement-tourriere.github.io/dbcrust/reference/upgrading-to-1-0/) first. Your settings, saved sessions, saved queries and passwords are read as they are.

### BREAKING CHANGE

- Statements stop after 30 seconds by default, in one-shot runs and in Python too. Use `--timeout 0` (Python: `timeout=0`) for no limit.
- In JSON, JSONL and Python, SQL NULL is `null`/`None`, values are whole and without decoration, and an empty result keeps its columns.
- A run stops at the first failure. Exit codes: 1 statement, 2 usage, 3 connection, 4 refused by read-only, 124 timeout.
- `PostgresClient`, `dbcrust.django.transaction()` and `\encryptpass` are removed. Use `dbcrust.connect(url)` or `dbcrust.quick_query(url, sql)`, `django.db.transaction.atomic()` and the secret store.

### Feat

- the behaviour 1.0 keeps: exit codes, whole results, one session per run (#50)
- **gui**: usable saved queries, a fully clickable editor and far fewer animations (#49)
- new documentation, with a page per database (#52)

### Fix

- **security**: `--read-only` on SQLite and libSQL refuses every PRAGMA that writes, and Python's `connection_url` hides the password (#50)
- **secrets**: `dbcrust secrets unlock` works on Linux (#51)
- **postgres**: an unknown `sslmode` is an error, and `sslrootcert` is used (#51)
- EXPLAIN mode never runs a write, and other wrong or confusing behaviours found while writing the docs (#51)
- return the right rows on MongoDB, ClickHouse, MySQL, files and Python cursors (#48)
- session switching, Vault leases and timeouts that work as documented (#47)
- **install**: a Linux binary that starts on every x86_64 distribution (#45)

### Known limits

- MariaDB is not tested for connection loss and transactions.
- A write that times out may still have been applied: check before you run it again.

## v0.40.0 (2026-12-15)

### Feat

- **gui**: signed and notarized macOS app on GitHub Releases (#44)
- **gui**: rebuild the desktop app on Rune, with a tray on macOS, Windows and Linux (#35)
- **agents**: publish an installable DBCrust Agent Skill (#34)

### Fix

- **ai**: reduce URLs in provider errors to scheme, host and port (#22)
- **ai**: resolve provider, model and key in one place (#21)
- **ai**: never run or replay truncated tool calls (#20)
- **deps**: bump serde_json from 1.0.151 to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650) (#28)

## v0.39.3 (2026-12-01)

### Fix

- **mysql**: show _bin-collated names as text instead of hex (#17) (#18)

## v0.39.2 (2026-11-07)

### Fix

- **app**: raise the recursion limit for the AWS build
- **deps**: move Arrow and Parquet to 58.4.1 for the thrift and arrow-data advisories
- **deps**: patch the zstd crates (RUSTSEC-2026-0391/0398/0403/0410)
- **deps**: patch rustls-webpki, webpki roots, ctutils and tokio advisories

### Refactor

- share the application layer between the CLI and the desktop app

## v0.39.1 (2026-10-17)

### Fix

- **build**: ship the dbcrust-agent crate in the source distribution
- **build**: let the PyPI source distribution package the vendored tiberius

## v0.39.0 (2026-10-17)

### Feat

- **connectors**: opt-in AWS (S3, DynamoDB, CloudWatch Logs) and DuckDB
- **connectors**: Redis, SQL Server, Redshift, libSQL/Turso and InfluxDB
- **agents**: agent-safe connections through a credential broker
- **gui**: manage the whole config from Settings and remove UI lag

### Fix

- **broker**: raise the recursion limit for the CloudWatch-only build
- **mssql**: build the vendored tiberius for 32-bit targets
- **secrets**: build the process unlock cache only where it is used
- **gui**: silence tray dead-code lints on Linux

### Refactor

- split DBCrust into workspace crates with per-engine features

## v0.38.0 (2026-10-11)

### Feat

- **gui**: rebuild the desktop app on GPUI Kit

### Fix

- **deps**: bump rustls to 0.23.45 (RUSTSEC-2026-0285)

## v0.37.2 (2026-09-08)

### Fix

- **deps**: restore ClickHouse compatibility with 32-bit Linux

## v0.37.1 (2026-09-08)

### Fix

- **deps**: patch vulnerable Rust crates and enforce release cooldown

## v0.37.0 (2026-08-24)

### Feat

- replace clap with usage-rs for CLI parsing and completions

## v0.36.0 (2026-07-27)

### Feat

- add White Dragon SQL endpoint support
- backend-aware quoting, schema metadata, and structured NULL results

## v0.35.0 (2026-07-24)

### Feat

- **vault**: support lazy credential processes

## v0.34.1 (2026-07-09)

### Fix

- **cli**: apply explicit ssh tunnel flag

## v0.34.0 (2026-07-06)

### Feat

- **cli**: dbcrust agents embedded guide
- **commands**: \ddl compact schema dump
- **safety**: --read-only guard, read_only_default, exit-code taxonomy
- **cli**: -f files, stdin scripts, timeout/max-rows/no-input
- **cli**: -o/--format one-shot output with clean stdout
- **format**: JSON/JSONL/CSV result emitters

## v0.33.0 (2026-07-06)

### Feat

- support PostgreSQL regex operators (~, ~*, !~, !~*) on all backends

## v0.32.0 (2026-06-30)

### Feat

- support password commands in saved sessions

## v0.31.2 (2026-06-23)

### Fix

- resolve relative DataFusion file paths before URL encoding

## v0.31.1 (2026-06-23)

### Fix

- resolve relative file paths for DataFusion backends

## v0.31.0 (2026-06-23)

### Feat

- improve file connection shortcuts
- **ai**: auto-detect Codex auth for Django

### Fix

- bound DataFusion file query resources

## v0.30.1 (2026-06-18)

### Fix

- share AI config with Django integration
- **gui**: preserve TLS for Vault connections

## v0.30.0 (2026-06-15)

### Feat

- **ai**: agentic ??? mode, Django-aware AI, faster schema context

## v0.29.0 (2026-06-12)

### Feat

- **ai**: sign in with ChatGPT — use a ChatGPT plan instead of an API key
- **ai**: live model listing in the setup wizard and \ai model picker
- **ai**: make provider selection real via ai.provider config field

### Fix

- **ai**: unblock ChatGPT-subscription requests and never hang silently
- **ai**: abort setup wizard cleanly on Ctrl-C

## v0.28.1 (2026-06-12)

### Fix

- **test**: retry port-reuse race in test_find_available_port_specific_free
- **test**: skip docker tests gracefully when no daemon is available
- **ci**: build linux-arm64 wheel on manylinux_2_28
- **python**: repair type bugs surfaced by ruff/ty and make the package type-clean
- **lint**: resolve clippy -D warnings findings

## v0.28.0 (2026-06-12)

### Feat

- **config**: interactive \config menu, get/set/edit, dbcrust config CLI
- **django**: persist dashboard history across restarts (SQLite)
- **django**: local performance dashboard (htmx, DEBUG-only)
- **cli**: --update self-updater, help on bare invocation, mise install task
- **django**: EXPLAIN on Django's own connection + query-budget test helpers
- **cli**: psql-grade session semantics — pinned connection, Ctrl-C cancel, multi-statement
- add ai queries
- **clickhouse**: add TLS/HTTPS support and fix authentication headers

### Fix

- audit pass — correctness, security, and safety fixes across the stack
- **hooks**: use rustfmt instead of cargo fmt in pre-commit fix step

## v0.27.1 (2026-04-14)

### Fix

- **gui**: inherit user shell PATH at startup and code-split frontend bundle

## v0.27.0 (2026-04-14)

### Feat

- improve SQL workspace and Vault discovery UX

## v0.26.1 (2026-04-14)

### Fix

- **gui**: harden non-interactive database flows

## v0.26.0 (2026-04-14)

### Feat

- migrate docs from MkDocs to Starlight (Astro)

### Fix

- **ci**: generate release notes from CHANGELOG.md instead of static template

## v0.25.0 (2026-04-14)

### Feat

- expand dbcrust desktop GUI experience
- add GUI query presets and Django toolkit
- add consolidated Django performance analysis reporting

## v0.24.0 (2026-04-10)

### Feat

- switch autocompletion from prefix to substring matching

### Fix

- add table suggestions for UPDATE and DELETE statements (#6)

## v0.23.3 (2026-03-25)

### Fix

- auto-detect named query invocations in REPL and command mode

## v0.23.2 (2026-03-24)

### Fix

- named query scope flag parsing and add comprehensive test coverage

## v0.23.1 (2026-02-09)

### Fix

- add graceful fallback chains for PostgreSQL type decoding

## v0.23.0 (2026-02-05)

### Feat

- enhance TUI details panel with comprehensive debug information
- add interactive TUI query plan visualizer

### Fix

- remove branch indicator from leaf nodes in TUI tree

## v0.22.5 (2025-12-16)

### Fix

- update macOS runner from retired macos-13 to macos-15

## v0.22.4 (2025-12-16)

### Fix

- use ring backend for rustls to fix ARM64 Linux cross-compilation

## v0.22.3 (2025-12-16)

### Fix

- handle PostgreSQL INTERVAL type and newlines in query results

## v0.22.2 (2025-12-04)

### Fix

- building binaries with maturin

## v0.22.1 (2025-12-04)

### Fix

- errors for some postgres fields during serialization

## v0.22.0 (2025-10-02)

### Feat

- add more sources for dbcrust

## v0.21.4 (2025-09-05)

### Fix

- explain and json display

## v0.21.3 (2025-09-04)

### Fix

- full JSON output
- queries with semi column

## v0.21.2 (2025-09-02)

### Fix

- elasticsearch index autocompletion

## v0.21.1 (2025-09-01)

### Fix

- handle postgres enum

## v0.21.0 (2025-08-27)

### Feat

- allow dbcrust to securely ask and store passwords
- add elasticsearch connection

## v0.20.1 (2025-08-26)

### Fix

- replug docker pipe

## v0.20.0 (2025-08-26)

### Feat

- handle complex fieds for multiple databases

### Fix

- missing postgres extensions support like pgvector or postgis

## v0.19.0 (2025-08-25)

### Feat

- add mongodb connector

## v0.18.0 (2025-08-19)

### Feat

- add clickhouse connection

## v0.17.0 (2025-08-08)

### Feat

- python cursor queries

## v0.16.1 (2025-08-07)

## v0.16.0 (2025-08-07)

### Feat

- better django analyzer and add a django middleware

## v0.15.1 (2025-08-05)

### Fix

- python packagin and remove the unused CLI arguments

## v0.15.0 (2025-08-05)

### Feat

- rework named queries to use their own config file and be scoped

## v0.14.1 (2025-08-05)

### Fix

- small auto completion fixes

## v0.14.0 (2025-08-05)

### Feat

- allow column auto completion thanks to full line context aware completion

## v0.13.2 (2025-08-05)

### Fix

- completion for \ef
- replug the \ecopy

## v0.13.1 (2025-08-05)

### Fix

- remove unused import warning in config

## v0.13.0 (2025-08-05)

### Feat

- better completion system with db engine awareness

### Fix

- fix almost all failing tests related to last architecture changes

## v0.12.3 (2025-08-01)

## v0.12.2 (2025-08-01)

### Fix

- automatic tunnel

## v0.12.1 (2025-08-01)

### Fix

- column selection

## v0.12.0 (2025-07-31)

### Feat

- add Shift+Tab navigation for autocomplete suggestions (#3)

### Fix

- autocomplete table names

## v0.11.5 (2025-07-29)

## v0.11.4 (2025-07-28)

### Fix

- explain on vault connection

## v0.11.3 (2025-07-28)

### Fix

- autocompletion for non-postgres databases

## v0.11.2 (2025-07-28)

## v0.11.1 (2025-07-28)

### Fix

- better and faster autocompletion system

## v0.11.0 (2025-07-28)

### Feat

- huge refactoring of pool connections + cache + stats

## v0.10.5 (2025-07-28)

### Fix

- dbcrust django manage with special chars in db name

## v0.10.4 (2025-07-25)

### Fix

- problematic postgres URL

## v0.10.3 (2025-07-25)

### Fix

- switch dbs with \c

## v0.10.2 (2025-07-24)

### Fix

- remove vault creds file in case of decryption error

## v0.10.1 (2025-07-23)

## v0.10.0 (2025-07-23)

### Feat

- add django queries analyzer

## v0.9.0 (2025-07-23)

### Feat

- store vault credentials

## v0.8.1 (2025-07-23)

### Fix

- replug external editor

## v0.8.0 (2025-07-22)

### Feat

- replug column selection

## v0.7.4 (2025-07-22)

### Fix

- add a run_with_url method to not mix with python CLI args

## v0.7.3 (2025-07-22)

### Fix

- add recent connections for vault

## v0.7.2 (2025-07-22)

### Fix

- completion installation from python

## v0.7.1 (2025-07-22)

### Fix

- shell autocompletion

## v0.7.0 (2025-07-22)

### Feat

- smart autocompletion

### Fix

- better handling of sqlite paths
- completion for named queries
- replug \d table

## v0.6.2 (2025-07-21)

### Fix

- saved sessions
- vault connection
- don't pollute config files while testing
- recent connection with missing password

## v0.6.1 (2025-07-21)

### Fix

- add missing vault:// scheme in python

## v0.6.0 (2025-07-21)

### Feat

- unify Rust and Python CLI

### Fix

- improve doc building time

## v0.5.0 (2025-07-20)

### Feat

- rework recent and session features

## v0.4.1 (2025-07-20)

### Fix

- github address
- documentation
- docs CI
- docs CI
- critical workflow issues

## v0.4.0 (2025-07-19)

## v0.2.5 (2025-07-19)

### Fix

- commitizen versioning
- update Cargo.lock with cz
- python version

## v0.2.4 (2025-07-19)

### Fix

- fix project link + name

## v0.2.3 (2025-07-19)

### Fix

- pyproject

## v0.23.2 (2026-03-24)

### Fix

- named query scope flag parsing and add comprehensive test coverage

## v0.23.1 (2026-02-09)

### Fix

- add graceful fallback chains for PostgreSQL type decoding

## v0.23.0 (2026-02-05)

### Feat

- enhance TUI details panel with comprehensive debug information
- add interactive TUI query plan visualizer

### Fix

- remove branch indicator from leaf nodes in TUI tree

## v0.22.5 (2025-12-16)

### Fix

- update macOS runner from retired macos-13 to macos-15

## v0.22.4 (2025-12-16)

### Fix

- use ring backend for rustls to fix ARM64 Linux cross-compilation

## v0.22.3 (2025-12-16)

### Fix

- handle PostgreSQL INTERVAL type and newlines in query results

## v0.22.2 (2025-12-04)

### Fix

- building binaries with maturin

## v0.22.1 (2025-12-04)

### Fix

- errors for some postgres fields during serialization

## v0.22.0 (2025-10-02)

### Feat

- add more sources for dbcrust

## v0.21.4 (2025-09-05)

### Fix

- explain and json display

## v0.21.3 (2025-09-04)

### Fix

- full JSON output
- queries with semi column

## v0.21.2 (2025-09-02)

### Fix

- elasticsearch index autocompletion

## v0.21.1 (2025-09-01)

### Fix

- handle postgres enum

## v0.21.0 (2025-08-27)

### Feat

- allow dbcrust to securely ask and store passwords
- add elasticsearch connection

## v0.20.1 (2025-08-26)

### Fix

- replug docker pipe

## v0.20.0 (2025-08-26)

### Feat

- handle complex fieds for multiple databases

### Fix

- missing postgres extensions support like pgvector or postgis

## v0.19.0 (2025-08-25)

### Feat

- add mongodb connector

## v0.18.0 (2025-08-19)

### Feat

- add clickhouse connection

## v0.17.0 (2025-08-08)

### Feat

- python cursor queries

## v0.16.1 (2025-08-07)

## v0.16.0 (2025-08-07)

### Feat

- better django analyzer and add a django middleware

## v0.15.1 (2025-08-05)

### Fix

- python packagin and remove the unused CLI arguments

## v0.15.0 (2025-08-05)

### Feat

- rework named queries to use their own config file and be scoped

## v0.14.1 (2025-08-05)

### Fix

- small auto completion fixes

## v0.14.0 (2025-08-05)

### Feat

- allow column auto completion thanks to full line context aware completion

## v0.13.2 (2025-08-05)

### Fix

- completion for \ef
- replug the \ecopy

## v0.13.1 (2025-08-05)

### Fix

- remove unused import warning in config

## v0.13.0 (2025-08-05)

### Feat

- better completion system with db engine awareness

### Fix

- fix almost all failing tests related to last architecture changes

## v0.12.3 (2025-08-01)

## v0.12.2 (2025-08-01)

### Fix

- automatic tunnel

## v0.12.1 (2025-08-01)

### Fix

- column selection

## v0.12.0 (2025-07-31)

### Feat

- add Shift+Tab navigation for autocomplete suggestions (#3)

### Fix

- autocomplete table names

## v0.11.5 (2025-07-29)

## v0.11.4 (2025-07-28)

### Fix

- explain on vault connection

## v0.11.3 (2025-07-28)

### Fix

- autocompletion for non-postgres databases

## v0.11.2 (2025-07-28)

## v0.11.1 (2025-07-28)

### Fix

- better and faster autocompletion system

## v0.11.0 (2025-07-28)

### Feat

- huge refactoring of pool connections + cache + stats

## v0.10.5 (2025-07-28)

### Fix

- dbcrust django manage with special chars in db name

## v0.10.4 (2025-07-25)

### Fix

- problematic postgres URL

## v0.10.3 (2025-07-25)

### Fix

- switch dbs with \c

## v0.10.2 (2025-07-24)

### Fix

- remove vault creds file in case of decryption error

## v0.10.1 (2025-07-23)

## v0.10.0 (2025-07-23)

### Feat

- add django queries analyzer

## v0.19.0 (2025-08-25)

### Feat

- MongoDB connector with full SQL-to-MongoDB query translation
- MongoDB Docker container discovery and automatic connection
- Advanced MongoDB filtering support (LIKE, IN, OR, BETWEEN, NULL checks)
- MongoDB database and collection management commands
- MongoDB text search capabilities
- Comprehensive MongoDB documentation suite

### Docs

- Add AGENTS.md for development workflow guidance
- Complete MongoDB user guide with examples and best practices

## v0.18.0 (2025-08-19)

### Feat

- add clickhouse connection

### Docs

- add clickhouse in the documentation

## v0.17.0 (2025-08-08)

### Feat

- python cursor queries

### Docs

- update the documentation again to be more clear

## v0.16.1 (2025-08-07)

### Docs

- huge documentation cleaning and improvement

### Fix

- add clippy and format to codebase

## v0.16.0 (2025-08-07)

### Feat

- better django analyzer and add a django middleware

## v0.15.1 (2025-08-05)

### Fix

- python packagin and remove the unused CLI arguments

## v0.15.0 (2025-08-05)

### Feat

- rework named queries to use their own config file and be scoped

## v0.14.1 (2025-08-05)

### Fix

- small auto completion fixes

## v0.14.0 (2025-08-05)

### Feat

- allow column auto completion thanks to full line context aware completion

## v0.13.2 (2025-08-05)

### Fix

- completion for \ef
- replug the \ecopy

## v0.13.1 (2025-08-05)

### Fix

- remove unused import warning in config

## v0.13.0 (2025-08-05)

### Feat

- better completion system with db engine awareness

### Fix

- fix almost all failing tests related to last architecture changes

## v0.12.3 (2025-08-01)

## v0.12.2 (2025-08-01)

### Fix

- automatic tunnel

## v0.12.1 (2025-08-01)

### Fix

- column selection

## v0.12.0 (2025-07-31)

### Feat

- add Shift+Tab navigation for autocomplete suggestions (#3)

### Fix

- autocomplete table names

## v0.11.5 (2025-07-29)

## v0.11.4 (2025-07-28)

### Fix

- explain on vault connection

## v0.11.3 (2025-07-28)

### Fix

- autocompletion for non-postgres databases

## v0.11.2 (2025-07-28)

## v0.11.1 (2025-07-28)

### Fix

- better and faster autocompletion system

## v0.11.0 (2025-07-28)

### Feat

- huge refactoring of pool connections + cache + stats

## v0.10.5 (2025-07-28)

### Fix

- dbcrust django manage with special chars in db name

## v0.10.4 (2025-07-25)

### Fix

- problematic postgres URL

## v0.10.3 (2025-07-25)

### Fix

- switch dbs with \c

## v0.10.2 (2025-07-24)

### Fix

- remove vault creds file in case of decryption error

## v0.10.1 (2025-07-23)

## v0.10.0 (2025-07-23)

### Feat

- add django queries analyzer

## v0.9.0 (2025-07-23)

### Feat

- store vault credentials

## v0.8.1 (2025-07-23)

### Fix

- replug external editor

## v0.8.0 (2025-07-22)

### Feat

- replug column selection

## v0.7.4 (2025-07-22)

### Fix

- add a run_with_url method to not mix with python CLI args

## v0.7.3 (2025-07-22)

### Fix

- add recent connections for vault

## v0.7.2 (2025-07-22)

### Fix

- completion installation from python

## v0.7.1 (2025-07-22)

### Fix

- shell autocompletion

## v0.7.0 (2025-07-22)

### Feat

- smart autocompletion

### Fix

- better handling of sqlite paths
- completion for named queries
- replug \d table

## v0.6.2 (2025-07-21)

### Fix

- saved sessions
- vault connection
- don't pollute config files while testing
- recent connection with missing password

## v0.6.1 (2025-07-21)

### Fix

- add missing vault:// scheme in python

## v0.6.0 (2025-07-21)

### Feat

- unify Rust and Python CLI

### Fix

- improve doc building time

## v0.5.0 (2025-07-20)

### Feat

- rework recent and session features

## v0.4.1 (2025-07-20)

### Fix

- github address
- documentation
- docs CI
- docs CI
- critical workflow issues

## v0.4.0 (2025-07-19)

## v0.2.5 (2025-07-19)

### Fix

- commitizen versioning
- update Cargo.lock with cz
- python version

## v0.2.4 (2025-07-19)

### Fix

- fix project link + name

## v0.2.3 (2025-07-19)

### Fix

- pyproject

## v0.2.2 (2025-07-19)

### Fix

- remove duplicated pypi-release

## v0.2.1 (2025-07-19)

### Fix

- pypi metadata and release trusted user

## v0.2.0 (2025-07-19)

### Fix

- consolidate release workflows and fix OIDC PyPI publishing

## v0.3.0 (2025-07-19)

### Feat

- dbcrust first commit for public GitHub

### Fix

- maturin build
- publish to pypi
