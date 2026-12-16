---
title: Safety & Guardrails
description: The read-only guard, limits, exit codes, and output contract for agent-driven DBCrust
---

Agents make mistakes; guardrails make them cheap. This page is the full contract an agent-driven `dbcrust` run obeys.


:::tip[Protecting credentials, not just statements]
Everything on this page runs the agent *as you*: it can reach any password your account can. For production databases enroll the connection with the [credential broker](/dbcrust/user-guide/agent-connections/) so the agent never holds one.
:::

## The read-only guard

```bash
dbcrust <url> --read-only -c "…"          # per run
dbcrust config set read_only_default true  # house policy; override with --read-only=false
```

`--read-only` rejects, per backend:

| Backend | Blocked |
|---|---|
| PostgreSQL / MySQL / SQLite / ClickHouse / files | anything that isn't a single read-only statement: DML/DDL, data-modifying CTEs, `EXPLAIN ANALYZE` on writes, multi-statement smuggling (`SELECT 1; DROP …`), `SELECT … INTO`, `INTO OUTFILE`, sequence bumps (`nextval`/`setval`), advisory/named locks, `PRAGMA name = value` assignments (read PRAGMAs stay allowed) |
| MongoDB | everything except what the one MongoDB parser accepts as a read: `db.<c>.find(…)` (with `sort`/`skip`/`limit`), `db.<c>.aggregate([…])` without `$out`/`$merge`, `db.stats()`, a bare collection name, and a SQL `SELECT` that translates to a `find`. Anything else is rejected |
| Elasticsearch | anything that isn't `SELECT`/`SHOW`/`DESCRIBE`/`EXPLAIN` (its SQL interface is read-only by design) |
| Redis / Valkey | everything except a read-command allowlist (`GET`, `HGETALL`, `LRANGE`, `SCAN`, `XRANGE`, `INFO`, …); `KEYS`, `FLUSHALL`, `CONFIG`, scripting, `SUBSCRIBE` and blocking commands are always refused, unknown and module commands are denied by default |
| SQL Server / Azure SQL | everything except a single `SELECT` / `WITH … SELECT`: writes and DDL, `SELECT … INTO`, `EXEC`/`sp_*`/`xp_*` procedures (`xp_cmdshell`), `OPENROWSET`/`OPENQUERY`/`OPENDATASOURCE`, `BULK`, linked-server four-part names, `DBCC`, `BACKUP`/`RESTORE`, `WAITFOR`, `USE`/`SET`, transactions, `GO` batches and several statements (T-SQL is lexed: brackets, `N'…'`, nested comments). A text check — SQL Server has no read-only session, so use a read-only login for a hard limit; see the [SQL Server guide](/dbcrust/user-guide/sqlserver/#read-only) |
| Redshift | everything except a single `SELECT` / `WITH … SELECT` / `SHOW` / `EXPLAIN`: writes and DDL, `COPY` / `UNLOAD` (S3), `CREATE EXTERNAL …`, `CALL`, `VACUUM`, `GRANT`/`REVOKE`, datashares, `SELECT … INTO`, `pg_terminate_backend`, several statements. A text check, plus each statement runs in `BEGIN READ ONLY` … `ROLLBACK`; Redshift has no read-only session, so use a `GRANT SELECT`-only user for a hard limit; see the [Redshift guide](/dbcrust/user-guide/redshift/#read-only) |
| libSQL / Turso | everything except a single `SELECT` / `WITH … SELECT` / `EXPLAIN` or an introspection `PRAGMA` (`table_info`, `index_list`, …): writes and DDL, `ATTACH`/`DETACH`, `VACUUM`, `load_extension()`, `PRAGMA` assignments and acting PRAGMAs, several statements. Each statement is also checked by the server (`describe` → `sqlite3_stmt_readonly`) before it runs. A read-only token is the hard limit; see the [libSQL guide](/dbcrust/user-guide/libsql/#read-only) |
| InfluxDB | InfluxQL and v3 SQL: only `SELECT` / `SHOW` / `EXPLAIN` (v3 also `WITH … SELECT`, `DESCRIBE`); `SELECT … INTO`, `DROP`, `DELETE`, `CREATE`, `ALTER`, `GRANT`, `KILL` and the like are refused wherever they appear. Flux: imports are allow-listed (`http`, `sql`, `socket`, `kafka`, `csv`, `secrets`, `tasks`, `monitor`… are refused), `to()` / `experimental.to()` / `influxdb.wideTo()` and `from(host:, token:)` are refused. Lexed (strings, regexes, comments and quoted names never count). A text check: InfluxDB 1.x does not enforce read-only for `GET` (a write sent that way still runs, with only a deprecation warning), so use a v1 user with `READ` privileges or a read-only v2/v3 API token for a hard limit; see the [InfluxDB guide](/dbcrust/user-guide/influxdb/#read-only) |
| Amazon S3 / R2 / MinIO | the seven S3 commands (`ls`, `head`, `get`, `buckets`, `cd`, `pwd`, `help`) and nothing else: none of them writes, so there is no write to block, and anything that is not one of them (`rm`, `put`, SQL…) is refused. Read-only *by construction* of the client, not by the server: what the key may do is IAM, so give it a read-only policy for a hard limit; see the [S3 guide](/dbcrust/user-guide/s3/#read-only-by-construction) |
| Amazon DynamoDB | one PartiQL `SELECT`, and the commands `tables`, `describe`, `scan`, `get`, `query`, `help`: a lexer reads the statement through comments, quoted identifiers and string literals, so `INSERT` / `UPDATE` / `DELETE` / `EXISTS(…)`, a second statement after a `;` and a write hidden behind a comment are refused, and the driver runs exactly what the guard accepts. Writes are not offered at all. Read-only *by construction* of the client, not by the server: what the key may do is IAM (add `dynamodb:FullTableScan = false` on `PartiQLSelect` to forbid scans server-side); see the [DynamoDB guide](/dbcrust/user-guide/dynamodb/#read-only-by-construction) |
| Amazon CloudWatch Logs | Logs Insights queries (whose first command is one of `fields`, `filter`, `stats`, `parse`, `sort`, `limit`, `display`, `dedup`, `pattern`, `diff`, `unnest`, `anomaly`) over a time window, and `groups`, `streams`, `tail`, `use`, `help`: no write API (`PutLogEvents`, group or stream management, retention, export, subscription filters) is reachable, and anything else (`put`, `delete`, SQL…) is refused. A query is billed per GB scanned, so it always has a window, at most 50 groups, a result limit and an optional scan budget, and it is stopped on Ctrl-C and on timeout. Read-only *by construction* of the client, not by the server; application logs may hold personal data, so use CloudWatch data protection policies; see the [CloudWatch Logs guide](/dbcrust/user-guide/cloudwatch-logs/#read-only-by-construction) |
| DuckDB | everything except `SELECT` / `WITH … SELECT` / `FROM … SELECT` / `VALUES` / `SHOW` / `DESCRIBE` / `SUMMARIZE` / `PIVOT` / `EXPLAIN` and read-only `PRAGMA`s (`table_info`, `database_size`, `show_tables`…): writes and DDL, `COPY`, `EXPORT`/`IMPORT DATABASE`, `ATTACH`/`DETACH`, `INSTALL`/`LOAD`, `SET`/`RESET`, `CALL`, `CHECKPOINT`, and the file/network/environment functions (`read_csv`, `read_parquet`, `glob`, `sqlite_scan`, `getenv`, `duckdb_secrets`, `query`…) and files named as tables (`FROM 'x.csv'`). **Engine-enforced** for a database file: `--read-only` opens it with `access_mode=READ_ONLY`, external access off and the configuration locked, so DuckDB itself refuses writes, file access and extensions; an in-memory database cannot be opened read-only. See the [DuckDB guide](/dbcrust/user-guide/duckdb/#read-only) |
| White Dragon | all non-empty SQL, qualifier-language, and structured JSON searches are allowed; DBCrust only calls White Dragon's read-only `/v1/search` endpoint |

A blocked statement exits with **code 4** and (under `-o json`) a `read_only_violation` error on stderr.

### Connect-level hardening

Where the driver supports it, read-only is also enforced below the statement guard, on **every pooled connection**:

- **SQLite** — `PRAGMA query_only=ON` at connect time, and a `PRAGMA` that could turn it off or change the file is refused by the guard. This is a second check, not a hard limit: a read-only file is the guarantee
- **PostgreSQL** — `default_transaction_read_only=on` session option

### Honest limits

`--read-only` is a **guard, not a guarantee**. The statement check is **textual and best-effort**. A `SELECT` can still call a user-defined function with side effects, and MySQL/ClickHouse/MongoDB have no connect-level backstop here. For hard guarantees, do what DBAs have always done:

- connect with a **read-only database role**, or
- point the agent at a **replica**.

`--read-only` then remains useful as fast, local, zero-config defense in depth.

## Limits and timeouts

```bash
dbcrust <url> --timeout 30 --max-rows 500 -c "…"
```

- `--timeout SECS` — per-run query timeout (0 disables; config: `query_timeout_seconds`). A statement that runs past it fails with the error code `timeout` and **exit 124**, on every engine. SQLite is interrupted mid-statement; PostgreSQL, Redshift, ClickHouse, MongoDB (`maxTimeMS`) and MySQL `SELECT`s stop on the server. For other MySQL statements and for Elasticsearch DBCrust gives up exactly at the limit; the server may keep working, and **a write may still commit**.
- `--max-rows N` — automatic limit on top-level `SELECT`s and on MongoDB `find`, `aggregate` and bare collection names (0 disables; config: `default_limit`, default 100). The statement runs with one row of headroom: `"truncated":true` means the engine had at least one more row. A statement with its own `LIMIT` is never marked, and a result with exactly N rows and nothing behind them is `"truncated":false`. Do not guess from `row_count`.
- Output guards cap any rendering at 10,000 rows / 32 MB; they also set `"truncated":true`.

## Never hang

`--no-input` (implied whenever stdin is not a terminal) turns every would-be interactive prompt — password entry, `session://`/`recent://`/`file://`/Vault pickers — into an immediate, hint-bearing error instead of a hung process. The pager is disabled in one-shot mode for the same reason.

## The output contract

- **stdout**: results only. One rendering per statement; statements without result sets print nothing.
- **stderr**: status ("Connecting to saved session…"), warnings, and errors. Under `-o json|jsonl`, SQL/connection errors are a single JSON line: `{"error":{"code":"…","message":"…"}}` with the codes listed in [Stability](/dbcrust/reference/stability/#exit-codes-and-error-codes).
- **Exit codes**:

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | a statement failed (batch stops at first failure) |
| 2 | usage / bad arguments |
| 3 | connection or URL-resolution failure |
| 4 | statement blocked by `--read-only` |
| 124 | a statement ran past `--timeout` |

Ctrl-C is not caught in one-shot mode: the process dies from the signal, prints no JSON and has no exit code of its own (a shell shows 130). Treat an interrupted run as failed.

## Privacy

Agent-driven DBCrust talks **only to your database**. It performs no telemetry and no AI calls. DBCrust's own AI assistant (`??`, `\ai`) is a separate, disabled-by-default feature — see [its privacy notes](/dbcrust/user-guide/ai-assistant/) if you enable it.
