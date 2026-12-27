---
title: Stability
description: What DBCrust 1.x promises to keep working, what it does not promise, and how something is deprecated.
---

From 1.0.0, DBCrust follows [semantic versioning](https://semver.org/). This page says what that covers. If a script, an agent or a config file relies only on what is listed under "Stable", it keeps working with every 1.x release. Coming from 0.x? Read [Upgrade from 0.x](/dbcrust/reference/upgrading-to-1-0/) first: a few things changed on purpose.

- **Patch release** (1.0.x): fixes only.
- **Minor release** (1.x.0): new features. Nothing listed as stable is removed or changes meaning.
- **Major release** (2.0.0): the only place where something stable can be removed.

## Stable in 1.x

### Command line

- The `dbcrust` and `dbc` commands, and the subcommands `agents`, `broker`, `config` and `secrets` with their own subcommands.
- Every flag shown by `--help`, with the same meaning: `-c/--command`, `-f/--file`, `-o/--format`, `--read-only`, `--timeout`, `--max-rows`, `--no-input`, `--ssh-tunnel`, `--completions`, `--update`.
- SQL piped on standard input runs as a script.
- `--completions` takes `bash`, `zsh`, `fish`, `powershell` or `nushell`. The older spellings `power-shell` and `pwsh` (and `nu`) still work.
- The `DBCRUST_FORMAT`, `DBCRUST_CONFIG_DIR` and `DBCRUST_BROKER_SOCKET` environment variables.

New flags and subcommands can be added. A file named like a new subcommand must then be opened with an explicit scheme, for example `sqlite://./agents`.

### Exit codes and error codes

For `dbcrust` with `-c`, `-f` or piped input, each failure has one error `code` and one exit code:

| Exit | Error `code` | Meaning |
|---|---|---|
| 0 | | Success |
| 1 | `query_error` | A statement failed. The run stops there. |
| 1 | `command_error` | A backslash command or saved query failed or does not parse, or it belongs to another engine (`\collections` on SQLite) |
| 1 | `file_error` | A `-f` file could not be read |
| 1 | `error` | Any other failure |
| 2 | `usage_error` | Wrong usage or arguments. SQL or `-c` without a connection is a usage error. A command line that does not parse (unknown flag, bad value) is the exception: it prints plain text, not JSON, and exits 2. |
| 3 | `connection_error` | The connection failed, or the URL could not be resolved. A failed `\s name` is one too. |
| 4 | `read_only_violation` | `--read-only` refused the statement |
| 124 | `timeout` | A statement ran past `--timeout` (or `query_timeout_seconds`), on every engine. Same code as `timeout(1)` and `dbcrust-agent`. |

Ctrl-C is not caught in one-shot mode. The process dies from the signal, prints no JSON error and has no exit code of its own (a shell shows 130). Treat an interrupted run as failed.

For `dbcrust-agent`:

| Exit | Error codes |
|---|---|
| 0 | Success |
| 1 | `query_error`, `unsupported_engine`, `internal`, and a code from a newer broker this build does not know (its string is printed unchanged) |
| 2 | Usage, `protocol_error`, `unsupported_version` |
| 3 | `connection_error`, `broker_locked` |
| 4 | `read_only_violation`, `ddl_refused`, `multi_statement_refused` |
| 5 | `denied`, `unknown_alias`, `limit_exceeded` |
| 124 | `timeout` |

These numbers and names keep their meaning. A new error code can be added for a new kind of failure; treat a code you do not know like `error`.

### Machine-readable output

`-o json`, `-o jsonl` and `-o csv` are stable. `table` and `expanded` are for people and are not.

- **`json`**: one line per statement, `{"columns":[…],"rows":[[…]],"row_count":N,"truncated":false}`.
- **`jsonl`**: one object per row, keyed by column name. When the result was cut, the last line is `{"_truncated":true,"_row_count":N}`.
- **`csv`**: RFC 4180, with a header row. It has no `truncated` field: when rows were left out it prints a warning on standard error.
- Keys can be added to these objects. Parse them by name and ignore keys you do not know.

#### Values

These rules hold for `json`, `jsonl`, `csv` and the Python API, on every engine:

- **A value is a string or null.** A SQL NULL is JSON `null` (Python `None`), in `json` and `jsonl`. An empty string, the text `NULL` and the text `\N` are strings, never NULL. `csv` has no null: it prints the engine's own NULL text.
- **Values are complete and undecorated**, except the [cells SQL Server cuts](#exceptions-by-engine). What the table shows as `JSON (2 elements, depth 2): …`, `[a, b] (2)` or a cut-off vector arrives whole, with no header, count or cut. A ceiling (see below) can leave rows out, and then `truncated` says so.
- **SQL over files prints lists and structs as Arrow text**, not JSON: `[1, 2]`, `{x: 1}`.
- **JSON and documents are JSON text**, compact: PostgreSQL `json`/`jsonb`, MySQL `JSON`, an Elasticsearch object, a MongoDB document or array (as MongoDB Extended JSON).
- **Arrays on PostgreSQL and ClickHouse keep the server's own text form**, so the server can read them back: PostgreSQL `{a,"b,c"}` (several dimensions: `{{1,2},{3,4}}`), ClickHouse `['a','b,c']` (and a tuple `('a',1)`, a map `{'k':'v'}`). A pgvector value is `[1,2,3]`.
- **MongoDB**: a date alone in a cell is RFC 3339 (`2024-05-06T07:08:09.123Z`, milliseconds only when not zero); an ObjectId alone in a cell is its plain hex; a binary is `{"$binary":{"base64":"…","subType":"00"}}`. A field a document does not have is `null`. Inside a document or array, values are relaxed MongoDB Extended JSON: a date is `{"$date":"2026-01-01T00:00:00Z"}`, numbers are plain.

#### Results, limits and errors

- **A `SELECT` with no row still prints its columns**: `{"columns":["id"],"rows":[],"row_count":0,"truncated":false}`. `csv` prints the header line, `jsonl` nothing. A statement with no result set (DDL, `INSERT`, `UPDATE`, a `WITH … INSERT`) prints nothing in every format: use the exit code. [Some engines differ](#exceptions-by-engine).
- **`--max-rows N` bounds the rows printed** for each result, on every engine. A `LIMIT` at the end of the statement wins over it; one inside a subquery or a `WITH` does not. Without it, only [a plain `SELECT`](/dbcrust/guides/scripts/#get-all-the-rows) receives the automatic `default_limit`. `--max-rows 0` removes the limit: every row the engine returns is printed.
- **`truncated` is true** when rows were left out: one of these limits was reached and there was at least one more row, or the engine's own ceiling stopped the result. A `LIMIT` you wrote yourself is never truncation. A result with exactly `--max-rows` rows and nothing behind them is `false`.
- **`row_count` is the number of rows printed**, in `json` and in the last `jsonl` line.
- **Some engines have a ceiling of their own** that `--max-rows 0` does not lift: SQL Server, DuckDB and Oracle stop at 100,000 rows, Redis and InfluxDB at 10,000, S3, DynamoDB and CloudWatch Logs at 1,000 (the `max_rows` option of the URL). Every result also stops at 32 MiB of output, and a result over files at 16 MiB (`datafusion_max_output_bytes`). A result cut there has `truncated` set. SQL over files reads at most 10,000 rows (`datafusion_max_result_rows`) unless `--max-rows` is `0` or larger than that.
- **Errors** under `json` and `jsonl`: one line on standard error, `{"error":{"code":"…","message":"…"}}`, a connection error included. The `code` is stable. The `message` is for people and can change. The exception is a command line that does not parse: plain text, exit 2.
- **Standard output holds results only** (`\ddl` is SQL text). Status sentences (`\x` toggles, `\h`, "No saved sessions") go to standard error under `-o json|jsonl`, and so do logs, in every mode.
- **Backslash commands.** An empty database listing (`\dt`, `\l`) is an empty result. `\s`, `\n` and `\r` are text for people: under `json` and `jsonl` they go to standard error. `\ddl` prints SQL text. `\d table` is one JSON object (its columns, indexes and constraints, in a shape of its own) only under `json` and `jsonl`. Listings (`\dt`, `\l`, `\du` and the like) print the same `{"columns":…,"rows":…}` object as a query, their cells are never `null`, and their columns differ between engines and can gain new ones.

### One run, one session

- All `-c` and `-f` of one run share one connection, in command-line order. `-c BEGIN -c "INSERT …" -c ROLLBACK` really rolls back on SQLite, MySQL, PostgreSQL, Redshift and SQL Server. On those engines session settings and temporary tables also stay for the whole run. ClickHouse and the other HTTP engines keep no session between statements: a temporary table or a `SET` is gone for the next one.
- **A run stops at the first failing `-c` or `-f`**, with exactly one error object. Later sources do not run.
- On PostgreSQL, MySQL and SQLite, when an open transaction is lost (the server dropped the connection, or a timeout or Ctrl-C ended it), the next statement is refused instead of running in autocommit, and `COMMIT` is an error, never a success. `SET autocommit=0` counts as an open transaction. Redshift and SQL Server [have no such check](#exceptions-by-engine).
- MySQL gives up connecting or reconnecting after 10 seconds (exit 3).

### Exceptions by engine

The rules above hold, except here:

| Engine | What differs |
|---|---|
| [SQL Server](/dbcrust/user-guide/sqlserver/#values) | A statement with no result set prints one row, `Rows affected` or `Status`. A binary value is cut at 1,024 bytes and a text at 1,000,000 characters: the cell says so, `truncated` does not. `truncated` is also `true` when a batch had more results than the one shown. |
| [SQL Server](/dbcrust/user-guide/sqlserver/#limits) and [Redshift](/dbcrust/user-guide/redshift/#limits) | A transaction lost with its connection is not noticed: the next statement runs on a new connection, in autocommit. |
| [Redshift](/dbcrust/user-guide/redshift/#values) | A `SELECT` with no row prints nothing, not even its columns. |
| [MongoDB](/dbcrust/user-guide/mongodb/#values) | `CREATE` and `DROP` print one row with a message. `columns` is `[]` when a `find` or a `SELECT *` matches nothing. |
| [Files](/dbcrust/user-guide/file-formats/#values) | `COPY` prints one row with the number of rows written. Lists and structs are Arrow text. |
| [InfluxDB](/dbcrust/user-guide/influxdb/#values) | `columns` is `[]` when InfluxDB sends no data, also after a statement that writes. Versions 2 and 3 do not tell an empty string from a null. |
| [CloudWatch Logs](/dbcrust/user-guide/cloudwatch-logs/#values) | `truncated` is `true` as soon as a query returns `max_rows` rows, even if there were no more. |
| [DynamoDB](/dbcrust/user-guide/dynamodb/#values) | `columns` is `[]` when nothing matches. |
| [S3](/dbcrust/user-guide/s3/#values) | `buckets` can be cut at `max_rows` while `truncated` stays `false`. |
| [DuckDB](/dbcrust/user-guide/duckdb/#values) | A command such as `CREATE` or `SET` prints one `Status` row. |

### Connection URLs

Every scheme in the [URL reference](/dbcrust/reference/url-schemes/) and every URL option on the [engine pages](/dbcrust/engines/) keeps working, for the engines included in the released binaries. A saved `session://name` keeps working after an upgrade.

### Backslash commands

Every command listed by `\h` keeps its name and its purpose. The MongoDB commands are listed there like the others, and answer with an error on other engines. Their output is written for people, except where the sections above say otherwise.

### Configuration and saved data

- A `config.toml`, `sessions.toml`, `recent.toml` or `named_queries.toml` written by any 1.x release is read by every later 1.x release.
- A documented config key keeps its name, type and meaning. New keys always have a default. Keys DBCrust does not know are ignored.
- Secrets saved by a 1.x release stay readable by later 1.x releases.
- Aliases enrolled in the broker survive an upgrade.
- A saved query is called as `name arg1 "arg 2"`, with `$1`, `$*` and `$@` in its SQL. The number of arguments is checked, and `'$1'` in quotes takes the argument as a value.

Going back to an older release after a newer one has written these files is not promised.

### Python

Python 3.10 or later. In the `dbcrust` package:

- `connect()`, `Connection`, `Cursor` and the methods documented in the [Python API](/dbcrust/python-api/overview/). They apply no automatic `LIMIT` (that belongs to the command line; an engine's own ceiling still applies) and print nothing on connect. `connect(timeout=…)` applies to each statement, and without it the configured `query_timeout_seconds` does. `connect(auto_commit=False)` raises `DbcrustArgumentError`, and `rollback()` raises `DbcrustNotSupportedError`; `BEGIN` … `COMMIT` as statements work in the one session;
- `Connection.database_type` and `get_server_info().database_type` are the lower-case engine family: `postgres`, `mysql`, `sqlite`, `clickhouse`, `mongodb`, `elasticsearch`, `white-dragon`, `redis`, `mssql`, `redshift`, `libsql`, `influxdb`, `s3`, `dynamodb`, `cloudwatch`, `parquet`, `csv`, `json`, `duckdb`. A new engine adds a name; no name changes;
- `quick_query(url, sql)` and `quick_script(url, sql)`;
- `run_command([...])`, `run_with_url(url, [...])` and `run_cli(url)`, which take the same arguments as the command line and return its exit code. Bad arguments raise `DbcrustArgumentError`;
- the exceptions `DbcrustError`, `DbcrustConnectionError`, `DbcrustCommandError`, `DbcrustTimeoutError` (a `DbcrustCommandError`), `DbcrustNotSupportedError` (a `DbcrustCommandError` and a `NotImplementedError`), `DbcrustConfigError` and `DbcrustArgumentError`;
- a row's `get("name")` raises `KeyError` for a column it does not have (`get("name", None)` returns a default); a NULL is `None`;
- in `dbcrust.django`: the names it exports, the `DBCRUST_PERFORMANCE_ANALYSIS` setting, the `dbcrust`, `dbcrust_ai` and `dbcrust_analyze` management commands (a failing `dbcrust_analyze` exits non-zero), and the `dbcrust` pytest fixture.

### Agents and the broker

- `dbcrust-agent`: its commands (`list`, `tables`, `describe`, `query`, `explain`, `doctor`, `mcp`), their flags, and the exit codes above.
- Its JSON output uses the same shape as `dbcrust -o json`. A SQL NULL is `null`.
- The MCP tools `list_connections`, `list_tables`, `describe_table`, `query` and `explain`, with their argument names.
- The error codes in the table above.
- Any 1.x `dbcrust-agent` works with any 1.x broker: version 1 of the protocol only adds optional fields and error codes.
- A limit is never loosened by an upgrade. An alias that is read-only stays read-only.

## Not covered

These can change in any release.

- **Text written for people**: tables, the expanded display, banners, help text, prompts (how the interactive prompt looks), error wording, EXPLAIN rendering, and log lines.
- **What the read-only guard refuses.** It can become stricter in any release, including a patch release. A statement accepted today can be refused tomorrow. It can also start to accept a read it refused before. It is a guard, not a guarantee: for a hard limit use a read-only file, role or credential.
- **Query results themselves.** DBCrust shows what the database and its driver return. A driver upgrade can change how a rare type is written. The exact spelling of a type inside a MongoDB Extended JSON document is the driver's.
- **Opt-in engines**: DuckDB, S3, DynamoDB and CloudWatch Logs. They are built from source, and what they accept and print can change in a minor release. Their exit codes and error codes are covered like any other engine.
- **The desktop app.** It reads the same config, sessions and secrets as the command line, and those are stable. Its screens, shortcuts, `gui_state.toml` and command-line flags are not.
- **The built-in AI assistant.** The `??` prefix and the `\ai` command stay. Providers, model names, prompts and the generated SQL change.
- **The Rust crates.** DBCrust is an application. Its crates are not published as libraries and have no stable API.
- **Internal Python names**: `dbcrust._internal`, `PyDatabase`, `PyConfig` and `run_cli_loop` (they still import, but are not in `__all__`), and anything not listed above.
- **The Rust-level Python names** that `__all__` lists: `py_connect`, `ai_config_status`, and the classes `PyConnection`, `PyCursor`, `PyServerInfo`, `PyRow` and `PyResultSet`. What they return is covered through `connect()`; their constructors, `py_connect` and `ai_config_status` are not. So are the extras the [Python API](/dbcrust/python-api/overview/#also-there) lists as "also there": `execute_immediate()`, the `PyServerInfo` fields other than `version` and `database_type`, and `connect(host=…, port=…)`.
- **Internal interfaces**: hidden command-line endpoints used by shell completion, the layout of the broker's state directory, the audit log format, and the legacy `~/.dbcrust` file.
- **Shell completion scripts.** Regenerate them after an upgrade.
- **The [known limits](/dbcrust/reference/upgrading-to-1-0/#known-limits)** listed in the upgrade guide. A fix for one of them is not a break.

## Building from source

DBCrust builds with Rust 1.94 or later (1.0 and 1.1: 1.91). The AWS connectors need Rust 1.94.1 or later, and the desktop app Rust 1.99 or later. The minimum Rust version can rise in a minor release, never in a patch release. Cargo feature names (`standard`, `bundled`, one per engine) are stable. What `bundled` contains can grow.

## Deprecation

Before something stable is removed:

1. The changelog says it is deprecated and names the replacement.
2. It keeps working for the rest of 1.x. Where possible it prints a warning on standard error, never on standard output.
3. It is removed in 2.0 at the earliest.

One exception: a change needed to fix a security problem can be made in any release. The changelog says so.

## Found a break?

If a 1.x release breaks something this page lists as stable, that is a bug. Please [open an issue](https://github.com/clement-tourriere/dbcrust/issues).
