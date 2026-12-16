---
title: "Upgrading to 1.0"
description: What changes when you move from 0.x to DBCrust 1.0, who has to act, and how to adapt.
---

# Upgrading to 1.0

1.0 fixes places where 0.x printed something that looked right and was not. Most of the changes make a result more exact, and a few of them break a script that relied on the old output. This page lists them all. From 1.0 on, what [Stability](/dbcrust/reference/stability/) lists does not change in a 1.x release.

Your config, saved sessions, saved queries and saved passwords are read as they are. You do not have to migrate anything.

## Who has to act first

| If you… | Read |
|---|---|
| read `-o json`, `-o jsonl`, `-o csv` or Python rows | [Results](#results-in-json-jsonl-csv-and-python) |
| check exit codes, or run several `-c` or `-f` in one call | [Exit codes and runs](#exit-codes-and-runs) |
| use the Python package | [Python](#python) |
| query MongoDB, ClickHouse or MySQL | [Engines](#engines) |
| call saved queries with arguments | [Saved queries](#saved-queries) |
| use `\encryptpass` or `dbcrust.django.transaction()` | [Removed](#removed) |
| use Django's `dbcrust_analyze` | [Django](#django) |

## Removed

- **`PostgresClient`** (`from dbcrust import PostgresClient`) is gone. It failed in its constructor. Use `dbcrust.connect(url)` for a connection and cursors, or `dbcrust.quick_query(url, sql)` and `dbcrust.quick_script(url, script)`. `PyDatabase`, `PyConfig` and `run_command` still import.
- **`dbcrust.django.transaction()`** is gone. It only raised `NotImplementedError`. Use `django.db.transaction.atomic()`.
- **`\encryptpass`** is gone. It only printed a pointer. Saved passwords live in the [secret store](/dbcrust/user-guide/secret-storage/); `dbcrust secrets migrate` moves old entries into it.

## Results in json, jsonl, csv and Python

### A SQL NULL is `null`

On every engine, `-o json` and `-o jsonl` write `null` for a SQL NULL, and Python gives `None`. An empty string, the text `NULL` and the text `\N` stay strings.

```bash
dbcrust sqlite:///app.db -o json -c "select 1 as id, null as email"
```

```text
0.40.0  {"columns":["id","email"],"rows":[["1",""]],"row_count":1,"truncated":false}
1.0     {"columns":["id","email"],"rows":[["1",null]],"row_count":1,"truncated":false}
```

0.x wrote an empty string, the text `NULL` or `\N`, depending on the engine. Change `if value == ""` to `if value is None` where you meant NULL. `-o csv` and the tables are unchanged: they still print the engine's own NULL text.

### Values are whole and undecorated

0.x printed what the table showed: `JSON (4 elements, depth 3):` headers, `[a, b] (2)` counts, cut-off vectors. Machine formats now get the value itself.

```bash
dbcrust mysql://root@127.0.0.1:33306/test -o json -c "select v from t"
```

```text
0.40.0  {"columns":["v"],"rows":[["JSON (4 elements, depth 3):\n{\"a\":[1,2]}"]],…}
1.0     {"columns":["v"],"rows":[["{\"a\":[1,2]}"]],…}
```

- JSON, documents and MongoDB arrays are compact JSON text.
- PostgreSQL and ClickHouse arrays keep the server's own text, so the server can read them back: `{a,"b,c"}` and `['a','b,c']`.
- A pgvector value is `[1,2,3]`. GeoJSON is the GeoJSON the server sent.
- The Elasticsearch "(0 rows)" and "array fields excluded" message rows are not data any more.

Tables, the expanded display and the desktop app look as before.

### MongoDB

```bash
dbcrust mongodb://127.0.0.1:27117/shop -o json -c 'db.users.find({"_id":4})'
```

```text
0.40.0  …["4","true","JSON (2 elements, depth 2):\n{\"city\":\"Oslo\"}","51","2026-01-04 0:00:00.0 +00:00:00","NULL","[a, b] (2)"]…
1.0     …["4","true","{\"city\":\"Oslo\"}","51","2026-01-04T00:00:00Z",null,"[\"a\",\"b\"]"]…
```

- A date is RFC 3339 (`2026-01-04T00:00:00Z`). It was `2026-01-04 0:00:00.0 +00:00:00`.
- A field a document does not have is `null`. It was the text `NULL`. Tables still show an empty cell.
- An ObjectId on its own is its hex. A binary is `{"$binary":{"base64":"…","subType":"00"}}`, not a list of numbers. Inside a document or array, ObjectIds, dates and binaries are MongoDB Extended JSON.

### A `SELECT` with no row prints its columns

```bash
dbcrust sqlite:///app.db -o json -c "select id from users where 1=0"
```

```text
0.40.0  (nothing)
1.0     {"columns":["id"],"rows":[],"row_count":0,"truncated":false}
```

0.x printed nothing for an empty result on SQLite, MySQL and PostgreSQL, because it only learned the column names from a row. `-o csv` now prints the header line, `-o jsonl` still prints nothing. A statement with no result set (DDL, `INSERT`) prints nothing in every format, ClickHouse included.

### `truncated` means rows were cut

`truncated` is `true` when the automatic limit (`default_limit`, `--max-rows`) stopped the result and the engine had at least one more row. In 0.x it stayed `false` here.

```bash
dbcrust sqlite:///app.db -o json --max-rows 100 -c "select n from big"      # 250 rows exist
```

```text
0.40.0  …,"row_count":100,"truncated":false}
1.0     …,"row_count":100,"truncated":true}
```

With `-o jsonl` the last line is then `{"_truncated":true,"_row_count":100}`. A `LIMIT` you wrote is never truncation, and a result with exactly `--max-rows` rows and nothing behind them is `false`. If you used `row_count == max_rows` as "maybe more", read `truncated` instead.

The limit now reaches MongoDB (`find`, `aggregate`, a bare collection name) and Elasticsearch (which follows its cursor, so `--max-rows 5000` returns 5000 rows). `--max-rows` larger than 9223372036854775807 means no limit.

### Other output changes

- `\er` and `\config show|get` print rows under `-o json|jsonl|csv`.
- Under `-o json|jsonl`, status sentences (`\x`, `\s`, `\h`, "No saved sessions") go to standard error, and a listing with nothing in it is an empty result. Standard output holds JSON only.
- Logs go to standard error in every mode, and the slow-statement warning of the SQL driver (which printed your SQL) is off unless you ask for debug logs.
- A value a driver cannot decode is an error that names the column. SQLite and MySQL used to print `[... conversion not implemented]` in the cell, PostgreSQL `?error?`. Select it as text (`CAST(col AS TEXT)`) to see it.

## Exit codes and runs

### Exit 124 for a timeout

A statement that runs past `--timeout` (or `query_timeout_seconds`) fails with the error code `timeout` and **exit 124**, on every engine. It used to be exit 1, and on some engines the timeout did nothing. Check `$? -eq 124` where you checked for 1.

- SQLite is interrupted in the middle of a statement, a CPU-bound one included. With 0.40.0 a runaway query under `--timeout 1` simply kept running.
- PostgreSQL, Redshift, ClickHouse, MongoDB (`maxTimeMS`) and MySQL `SELECT`s are stopped by the server.
- For other MySQL statements and for Elasticsearch, DBCrust gives up at the limit and the server may keep going. See [known limits](#known-limits).

```bash
dbcrust sqlite:///app.db --timeout 1 -o json -c "with recursive c(x) as (select 1 union all select x+1 from c) select count(*) from c"
```

```text
{"error":{"code":"timeout","message":"Error executing query: Query error: query timed out after 1s and was interrupted"}}
```

The exit code is 124. The old exit code 130 is gone from the contract: Ctrl-C ends a one-shot run from the signal, so a shell shows 130 and the output of that run is not to be trusted.

### A run stops at the first failure

Every `-c` and `-f` of one run is part of one session. The first one that fails ends the run, with exactly one error object and its exit code. 0.x went on to the next one.

```bash
dbcrust sqlite:///app.db -o json -c "select 1" -c "select nope" -c "select 3"
```

```text
0.40.0  …three results: 1, the error, and 3 — exit 1
1.0     the result of 1, then the error — exit 1, and "select 3" does not run
```

If you relied on "run the rest anyway", call `dbcrust` once per statement.

### Failing backslash commands

Under `-o json|jsonl` a backslash command that fails writes `{"error":{"code":"command_error",…}}` on standard error and exits 1. A command that belongs to another engine (`\collections` on SQLite) is an error, not a one-row result. A saved query or `\find` that hits `--timeout` or `--read-only` keeps exit 124 or 4. `\ddl` of a table that does not exist is an error. SQL or `-c` without a connection is `usage_error`, exit 2.

## One connection per run

A session is now one connection, so transactions work.

```bash
dbcrust sqlite:///app.db -o json -c "create table if not exists tx(a)" -c "BEGIN" -c "insert into tx values (1)" -c "ROLLBACK" -c "select count(*) as n from tx"
```

```text
0.40.0  {"columns":["n"],"rows":[["1"]],…}      the row was committed anyway
1.0     {"columns":["n"],"rows":[["0"]],…}
```

- **SQLite**: one connection for statements and metadata. Statements no longer rotate between pooled connections.
- **MySQL**: one held connection (`BEGIN` used to fail with error 1295; temporary tables and session variables were lost). `USE db` is remembered across a reconnect. Connecting and reconnecting give up after 10 seconds (exit 3).
- **PostgreSQL, Redshift, SQL Server**: unchanged, already one connection.

If the connection is lost while a transaction is open, the next statement is refused instead of running in autocommit, and `COMMIT` on a lost connection is an error. That includes `SET autocommit=0` on MySQL and the other ways MySQL spells a transaction (`# comment` before `BEGIN`, `COMMIT AND CHAIN`, `/*!50000 START TRANSACTION */`). In 0.x a `DELETE` typed after the server dropped the connection could be committed on a new one.

- On SQLite, a statement stopped by `--timeout` or Ctrl-C makes SQLite roll back an open transaction. The next statement is then refused once, instead of running in autocommit.
- When a MySQL connection had to be replaced and no transaction was open, one notice on standard error says that session variables, locks and temporary tables are gone.

## Python

| Before | Now |
|---|---|
| Every query got the CLI's automatic `LIMIT 100` | No automatic limit: you get every row |
| `connect()` printed `Server:` and `Version:` | Prints nothing |
| `connect(timeout=…)` and `query_timeout_seconds` were ignored | A statement past the timeout raises `DbcrustTimeoutError`. Without `timeout=`, `query_timeout_seconds` applies; `timeout=0` turns it off. A negative or NaN timeout is a `DbcrustArgumentError` |
| `connect(auto_commit=False)` was accepted and did nothing | Raises `DbcrustArgumentError` (also `connection.auto_commit = False`) |
| `rollback()` raised `NotImplementedError` | Raises `DbcrustNotSupportedError`, which is a `DbcrustCommandError` and still a `NotImplementedError`. `BEGIN` … `ROLLBACK` as statements work |
| `row.get("typo")` returned `None` | Raises `KeyError`. Use `row.get("typo", None)` for a default |
| `database_type` was only known for three URL prefixes | The lower-case engine, for every engine: `postgres`, `mysql`, `sqlite`, `clickhouse`, `mongodb`, … |
| `PyDatabase`, `PyConfig`, `run_cli_loop` were in `__all__` | Still importable, no longer in `__all__` |
| `cursor.nextset()` kept the first statement's columns | Moves columns, `description` and rows to the next set |
| `executescript()` split on every `;` | Splits like the CLI: a `;` in a string or comment does not end a statement; MongoDB, Elasticsearch and White Dragon scripts are split too |

`import dbcrust; dbcrust.__all__` no longer lists `PostgresClient`. NULL is `None` and values are whole, as in the [results](#results-in-json-jsonl-csv-and-python) above.

## Engines

### MongoDB

- **Only commands run.** `db.<c>.find(filter, projection)` with `.sort()`, `.skip()` and `.limit()`, `db.<c>.aggregate([...])`, `db.stats()`, a collection name, and a `SELECT` that translates. Anything else is an error, where 0.x returned a successful one-cell table that said "Error". A bare name must be an existing collection. `db.<c>.find(...)` takes strict JSON; `limit(0)` is refused.
- **A `SELECT` DBCrust cannot translate is refused** (`JOIN`, `GROUP BY`, `DISTINCT`, aliases, expressions, `= NULL`). 0.x ignored the parts it did not understand and answered anyway. Use `aggregate()` for grouping. `SELECT count(*) FROM c [WHERE …]` works.
- A filter with a comma is no longer cut in two, `.limit(0)` no longer means "no limit", and text containing `dbStats` no longer returns statistics.
- `--read-only` accepts what the MongoDB parser accepts as a read, and refuses `$out` and `$merge` pipelines and `\cmi` / `\ddmi`. It used to match method-name prefixes.
- `\collections` and `\dmi` read the real catalog (they listed nothing before). `\cmi` and `\ddmi` create and drop single-field indexes and fail visibly. `EXPLAIN` is refused instead of printing an invented plan. `--timeout` is sent as `maxTimeMS`.

```bash
dbcrust mongodb://127.0.0.1:27117/shop -o json -c "FOO BAR"
```

```text
{"error":{"code":"query_error","message":"Error executing query: Query error: Unrecognised MongoDB input. Use db.<collection>.find(...), db.<collection>.aggregate([...]), db.stats(), a SELECT statement, CREATE/DROP COLLECTION, or a collection name (no spaces)"}}
```

### ClickHouse

- ClickHouse 26 connects. 0.40.0 failed with `decompression error: incorrect magic number`.
- A statement with its own `FORMAT` clause (`SELECT … FORMAT JSON`) is refused: remove it and choose the output with `-o`. 0.x answered "Query executed successfully" with no data. A column or alias named `format` is not affected.
- Backslashes in values are shown as the server wrote them (`a\b`), and an array keeps the server's escapes, so it can be read back. A tab-separated escape is decoded once.
- `WITH TOTALS` and `extremes` sections are read correctly, and a failure that comes in the middle of a streamed result is reported with the server's message.
- A timeout is `timeout`, exit 124, also when it comes in the middle of a streamed result.

### MySQL

- `BEGIN`, `LOCK TABLES`, temporary tables and session variables work. See [one connection per run](#one-connection-per-run).
- Zero dates (`0000-00-00`) and partial dates (`2024-05-00`) print as MySQL prints them, with the fraction of `DATETIME(6)`. They were `NULL` or an error. `TIME` reads its full range (`-838:59:59` to `838:59:59`).
- The server's own time limit (`max_execution_time`, MariaDB `max_statement_time`) is a `timeout`.

### SQLite

- `sqlite://:memory:` and `sqlite:///:memory:` open an in-memory database. They named a file called `:memory:` or failed. The database lives as long as the run.
- `\c other` is an error. It used to say it switched while every query kept reading the same file. Open the other file, or use a saved session.

### PostgreSQL

- `timetz` shows its offset (`12:34:56+02`). `inet` and `cidr` values with a prefix decode (they printed `?error?`). Arrays of any dimension decode.

### Files

- A glob reads only the files it matches: `logs/app-*.csv` no longer reads every file in `logs`. Files in one glob may differ: blank files are ignored, CSV column types are widened, Parquet columns are merged by name. See [file formats](/dbcrust/user-guide/file-formats/).

## Saved queries

- The number of arguments is checked: too few or too many is an error that names the usage, and nothing is sent to the database. 0.x ran `byid` with a literal `$1` when you gave none, and ignored extra arguments.
- A parameter inside quotes is a value: in `WHERE name = '$1'` the argument is escaped for the quote around it. A bare `$1` is the text as typed. A parameter in a comment is text.
- The 52 reserved words (`select`, `vacuum`, `use`, `table`, …) are never a saved query name, as before.

## Sessions and other commands

- **`\s <name>`** connects to that saved session (it only printed that the session existed). A failed switch keeps the old connection; a one-shot run stops with exit 3. Display toggles carry over, and the saved SSH tunnel travels with the session.
- **Passwords:** a password lookup or prompt happens only when the server rejected the credentials. `connection refused` and `permission denied` no longer ask for a password.
- **Vault:** the cache keeps the lease Vault issued instead of an invented one-hour lease. `\vcr <role>` fetches fresh credentials for one cached role (`\vcr` alone reloads the cache). After `vault login`, a new cache replaces the old one instead of locking it.
- **History** keeps the newest 1,000 lines per file. It kept 50.
- **`metadata_timeout_seconds`** now does what it says for autocomplete; `\d`, `\dt`, the schema browser and the desktop app wait at least 60 seconds. A slow or failing catalog is skipped for about 30 seconds and one hint names the setting.
- **Shell completion**: `--completions powershell`. `power-shell` and `pwsh` still work.
- **`dbcrust-agent`** prints an error code it does not know as the broker sent it (`rate_limited`) and exits 1.

## Django

- `python manage.py dbcrust --debug` works (it passed `--debug` to the binary, which refused it).
- `dbcrust_analyze --model-query` works with your models in scope; `--query` analyzes raw SQL; `--all-issues` lifts the cap of 10 for `--code-file` too. Both `--query` and `--model-query` **run** what you give them.
- `dbcrust_analyze` exits non-zero when the query fails, the file is missing or does not parse, or a model name is ambiguous (use `get_model("app.Name")`). It used to print the error and exit 0.
- The "add an index on sort columns:" advice names columns, or none for an expression sort. It used to suggest an index on nothing.

## Known limits

These are not fixed in 1.0, and fixing one later is not a break.

- **MariaDB** session handling (the held connection, transaction tracking, `max_statement_time`) is written for MySQL and has not been tested against MariaDB.
- **`SELECT SLEEP(n)` on MySQL returns `1` when the server stops it** instead of an error, so a timeout on it exits 0:

  ```bash
  dbcrust mysql://root@127.0.0.1:33306/ -o json --timeout 2 -c "SELECT SLEEP(5)"
  ```

  ```text
  {"columns":["SLEEP(5)"],"rows":[["1"]],"row_count":1,"truncated":false}
  ```

- **A timed-out write may still commit.** Where DBCrust can only stop waiting (MySQL statements that are not `SELECT`s, Elasticsearch), the server may finish the statement. The timeout message says so.
- **`truncated` costs one extra row.** To know whether more rows exist, DBCrust asks for one more than the limit. A function with a side effect in a limited `SELECT`, such as `nextval()`, runs once more than the rows you see.
- **A transaction opened inside a stored procedure, or by `XA`, is not tracked.** If the connection is lost then, the next statement is not refused. DBCrust tracks transactions that start with `BEGIN`, `START TRANSACTION` or `SET autocommit=0`.
- **Ctrl-C in a one-shot run** gives no JSON and no exit code of its own.
- **`--read-only` is a text check**, plus connect-level settings on SQLite and PostgreSQL. For a hard limit use a read-only database role. See [safety](/dbcrust/ai-agents/safety/).

## Checklist

1. Search your scripts for code that treats `""`, `"NULL"` or `"\N"` as NULL in JSON output.
2. Replace exit-code checks for a timeout (1) with 124.
3. Split `-c` lists whose later statements must run after an earlier failure.
4. In Python: drop `PostgresClient`, `transaction()` and `auto_commit=False`; catch `KeyError` from `row.get`; expect every row from a query.
5. Read your MongoDB and ClickHouse queries once: anything DBCrust could not run exactly is now an error.
6. Regenerate your shell completion script.
