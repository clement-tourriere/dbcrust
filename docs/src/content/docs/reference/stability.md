---
title: "Stability"
description: What DBCrust 1.x promises to keep working, what it does not promise, and how something is deprecated.
---

# Stability

From 1.0.0, DBCrust follows [semantic versioning](https://semver.org/). This page says what that covers. If a script, an agent or a config file relies only on what is listed under "Stable", it keeps working with every 1.x release.

- **Patch release** (1.0.x): fixes only.
- **Minor release** (1.x.0): new features. Nothing listed as stable is removed or changes meaning.
- **Major release** (2.0.0): the only place where something stable can be removed.

## Stable in 1.x

### Command line

- The `dbcrust` and `dbc` commands, and the subcommands `agents`, `broker`, `config` and `secrets` with their own subcommands.
- Every flag shown by `--help`, with the same meaning: `-c/--command`, `-f/--file`, `-o/--format`, `--read-only`, `--timeout`, `--max-rows`, `--no-input`, `--ssh-tunnel`, `--completions`, `--update`.
- SQL piped on standard input runs as a script.
- `--completions` takes `bash`, `zsh`, `fish`, `powershell` or `nushell`. The old spelling `power-shell` still works.
- The `DBCRUST_FORMAT`, `DBCRUST_CONFIG_DIR` and `DBCRUST_BROKER_SOCKET` environment variables.

New flags and subcommands can be added. A file named like a new subcommand must then be opened with an explicit scheme, for example `sqlite://agents`.

### Exit codes

For `dbcrust` with `-c`, `-f` or piped input:

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | A statement failed. The run stops at the first failure. |
| 2 | Wrong usage or arguments |
| 3 | The connection failed, or the URL could not be resolved |
| 4 | `--read-only` refused the statement |
| 124 | The query was stopped by `--timeout` (or `query_timeout_seconds`). Same code as `dbcrust-agent`. |

For `dbcrust-agent`:

| Code | Error codes |
|---|---|
| 0 | Success |
| 1 | `query_error`, `unsupported_engine`, `internal` |
| 2 | Usage, `protocol_error`, `unsupported_version` |
| 3 | `connection_error`, `broker_locked` |
| 4 | `read_only_violation`, `ddl_refused`, `multi_statement_refused` |
| 5 | `denied`, `unknown_alias`, `limit_exceeded` |
| 124 | `timeout` |

These numbers keep their meaning. A new code can be added for a new kind of failure.

### Machine-readable output

`-o json`, `-o jsonl` and `-o csv` are stable. `table` and `expanded` are for people and are not.

- **`json`**: one line per statement, `{"columns":[…],"rows":[[…]],"row_count":N,"truncated":false}`. Every value is a string, and a SQL NULL is `null`.
- **`jsonl`**: one object per row, keyed by column name, with `null` for a SQL NULL. When the result was cut, the last line is `{"_truncated":true,"_row_count":N}`.
- **`csv`**: RFC 4180, with a header row.
- **`truncated`** is true when the automatic limit (`default_limit`), `--max-rows` or the output cap may have cut the result, so more rows may exist. A `LIMIT` you wrote yourself is not truncation.
- **Errors** under `json` and `jsonl`: the last line on standard error is `{"error":{"code":"…","message":"…"}}`. The `code` is stable. The `message` is for people and can change. A backslash command that fails writes the same error and exits non-zero.
- A statement that returns no rows of its own, such as an `INSERT`, prints nothing. Use the exit code.

Keys can be added to these objects. Parse them by name and ignore keys you do not know.

### Connection URLs

Every URL scheme and query parameter in the [URL reference](/dbcrust/reference/url-schemes/) keeps working, for the engines included in the released binaries. A saved `session://name` keeps working after an upgrade.

### Backslash commands

Every command listed by `\h` keeps its name and its purpose. The MongoDB commands are listed there like the others. Their output is written for people. With `-o json`, commands that return a table (`\dt`, `\d`, `\l`) use the JSON format above, but their columns differ between engines and can gain new ones.

### Configuration and saved data

- A `config.toml`, `sessions.toml`, `recent.toml` or `named_queries.toml` written by any 1.x release is read by every later 1.x release.
- A documented config key keeps its name, type and meaning. New keys always have a default. Keys DBCrust does not know are ignored.
- Secrets saved by a 1.x release stay readable by later 1.x releases.
- Aliases enrolled in the broker survive an upgrade.

Going back to an older release after a newer one has written these files is not promised.

### Python

Python 3.10 or later. In the `dbcrust` package:

- `connect()`, `Connection`, `Cursor` and the methods documented in the [Python API](/dbcrust/python-api/overview/). They return every row: the automatic `LIMIT` belongs to the command line. They print nothing on connect. `connect(auto_commit=False)` is refused, since there are no transactions, and `connect(timeout=…)` applies to each query;
- `quick_query(url, sql)` and `quick_script(url, sql)`;
- `run_command([...])`, `run_with_url(url, [...])` and `run_cli(url)`, which take the same arguments as the command line and return its exit code;
- the exceptions `DbcrustError`, `DbcrustConnectionError`, `DbcrustCommandError`, `DbcrustConfigError` and `DbcrustArgumentError`;
- in `dbcrust.django`: the names it exports, the `DBCRUST_PERFORMANCE_ANALYSIS` setting, the `dbcrust`, `dbcrust_ai` and `dbcrust_analyze` management commands, and the `dbcrust` pytest fixture.

Rows hold strings, and `None` for a SQL NULL.

### Agents and the broker

- `dbcrust-agent`: its commands (`list`, `tables`, `describe`, `query`, `explain`, `doctor`, `mcp`), their flags, and the exit codes above.
- Its JSON output uses the same shape as `dbcrust -o json`. A SQL NULL is `null`.
- The MCP tools `list_connections`, `list_tables`, `describe_table`, `query` and `explain`, with their argument names.
- The error codes in the table above.
- Any 1.x `dbcrust-agent` works with any 1.x broker.
- A limit is never loosened by an upgrade. An alias that is read-only stays read-only.

## Not covered

These can change in any release.

- **Text written for people**: tables, the expanded display, banners, help text, prompts, error wording, EXPLAIN rendering, and log lines.
- **What the read-only guard refuses.** It can become stricter in any release, including a patch release. A statement accepted today can be refused tomorrow. It never becomes more permissive on purpose.
- **Query results themselves.** DBCrust shows what the database and its driver return. A driver upgrade can change how a rare type is written.
- **Opt-in engines**: DuckDB, S3, DynamoDB and CloudWatch Logs. They are built from source and can change in a minor release.
- **The desktop app.** It reads the same config, sessions and secrets as the command line, and those are stable. Its screens, shortcuts, `gui_state.toml` and command-line flags are not.
- **The built-in AI assistant.** The `??` prefix and the `\ai` command stay. Providers, model names, prompts and the generated SQL change.
- **The Rust crates.** DBCrust is an application. Its crates are not published as libraries and have no stable API.
- **Internal Python names**: `dbcrust._internal`, the `Py*` classes' constructors, and anything not listed above.
- **Internal interfaces**: hidden command-line endpoints used by shell completion, the layout of the broker's state directory, the audit log format, and the legacy `~/.dbcrust` file.
- **Shell completion scripts.** Regenerate them after an upgrade.

## Upgrading from 0.x

These 0.x behaviors change in 1.0:

- In `json` and `jsonl` output a SQL NULL is `null` (it was an empty string or `"NULL"`, depending on the engine). In Python it is `None`.
- The Python API has no automatic row limit and prints nothing on connect. `PostgresClient` is removed. `connect(auto_commit=False)` raises an error, and `connect(timeout=…)` is no longer ignored.
- `--timeout` works on SQLite, and a timeout exits 124.
- A failing backslash command under `-o json` or `-o jsonl` writes the JSON error and exits non-zero.
- `truncated` is true when the automatic limit or `--max-rows` may have cut the result.
- `\encryptpass` is removed. `--completions powershell` is the new spelling of `power-shell`.

## Building from source

DBCrust 1.0 builds with Rust 1.91 or later. The AWS connectors need Rust 1.94.1 or later. The minimum Rust version can rise in a minor release, never in a patch release. Cargo feature names (`standard`, `bundled`, one per engine) are stable. What `bundled` contains can grow.

## Deprecation

Before something stable is removed:

1. The changelog says it is deprecated and names the replacement.
2. It keeps working for the rest of 1.x. Where possible it prints a warning on standard error, never on standard output.
3. It is removed in 2.0 at the earliest.

One exception: a change needed to fix a security problem can be made in any release. The changelog says so.

## Found a break?

If a 1.x release breaks something this page lists as stable, that is a bug. Please [open an issue](https://github.com/clement-tourriere/dbcrust/issues).
