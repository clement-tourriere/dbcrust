---
title: Upgrade from 0.x
description: What changes when you move from 0.x to DBCrust 1.0, who has to act, and how to adapt.
---

1.0 fixes places where 0.x printed something that looked right and was not. Most of the changes make a result more exact, and a few of them break a script that relied on the old output. This page lists them all. From 1.0 on, what [Stability](/dbcrust/reference/stability/) lists does not change in a 1.x release.

Your config, saved sessions, saved queries and saved passwords are read as they are. You do not have to migrate anything.

## Who has to act first

| If you… | Read |
|---|---|
| run statements that take longer than 30 seconds, from the command line or Python | [The default limit is 30 seconds](#the-default-limit-is-30-seconds-and-it-now-applies-everywhere) |
| read `-o json`, `-o jsonl`, `-o csv` or Python rows | [Results](#results-in-json-jsonl-csv-and-python) |
| check exit codes, or run several `-c` or `-f` in one call | [Exit codes and runs](#exit-codes-and-runs) |
| use the Python package | [Python](#python) |
| query MongoDB, ClickHouse or MySQL | [Engines](#engines) |
| call saved queries with arguments | [Saved queries](#saved-queries) |
| use `\encryptpass` or `dbcrust.django.transaction()` | [Removed](#removed) |
| use Django's `dbcrust_analyze` | [Django](#django) |
| use shell completion | [Create the script again](/dbcrust/installation/#complete-commands-in-your-shell) |

## Removed

- **`PostgresClient`** (`from dbcrust import PostgresClient`) is gone. It failed in its constructor. Use `dbcrust.connect(url)` for a connection and cursors, or `dbcrust.quick_query(url, sql)` and `dbcrust.quick_script(url, script)`. `PyDatabase`, `PyConfig` and `run_command` still import.
- **`dbcrust.django.transaction()`** is gone. It only raised `NotImplementedError`. Use `django.db.transaction.atomic()`.
- **`\encryptpass`** is gone. It only printed a pointer. Saved passwords live in the [secret store](/dbcrust/user-guide/secret-storage/); `dbcrust secrets migrate` moves old entries into it.

## Results in json, jsonl, csv and Python

### A SQL NULL is `null`

On every engine, `-o json` and `-o jsonl` write `null` for a SQL NULL, and Python gives `None`. An empty string, the text `NULL` and the text `\N` stay strings.

```bash
dbcrust ./app.db -o json -c "select 1 as id, null as email"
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

Tables, the expanded display and the desktop app look as before, except MongoDB dates (RFC 3339 everywhere) and statements without a result (no placeholder table).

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
dbcrust ./app.db -o json -c "select id from users where 1=0"
```

```text
0.40.0  (nothing)
1.0     {"columns":["id"],"rows":[],"row_count":0,"truncated":false}
```

0.x printed nothing for an empty result on SQLite, MySQL and PostgreSQL, because it only learned the column names from a row. `-o csv` now prints the header line, `-o jsonl` still prints nothing. A statement with no result set (DDL, `INSERT`, a `WITH … INSERT`) prints nothing in every format, ClickHouse included. [Some engines differ](/dbcrust/reference/stability/#exceptions-by-engine).

### `truncated` means rows were cut

`truncated` is `true` when `default_limit` or `--max-rows` stopped the result and there was at least one more row. In 0.x it stayed `false` here.

```bash
dbcrust ./app.db -o json --max-rows 100 -c "select n from big"      # 250 rows exist
```

```text
0.40.0  …,"row_count":100,"truncated":false}
1.0     …,"row_count":100,"truncated":true}
```

With `-o jsonl` the last line is then `{"_truncated":true,"_row_count":100}`. A `LIMIT` you wrote is never truncation, and a result with exactly `--max-rows` rows and nothing behind them is `false`. If you used `row_count == max_rows` as "maybe more", read `truncated` instead.

`--max-rows N` now bounds every result, a grouped query, a `WITH` and a DynamoDB `SELECT` included. A `LIMIT` at the end of the statement still wins over it; one inside a subquery or a `WITH` does not. The automatic limit also reaches MongoDB (`find`, `aggregate`, a bare collection name) and Elasticsearch (which follows its cursor, so `--max-rows 5000` returns 5000 rows). `--max-rows 0`, or larger than 9223372036854775807, means no limit: every row the engine returns is printed, and `row_count` is the number of rows printed.

Some engines have a ceiling of their own that `--max-rows 0` does not lift, and a result cut there has `truncated` set: SQL Server and DuckDB stop at 100,000 rows, Redis and InfluxDB at 10,000, S3, DynamoDB and CloudWatch Logs at 1,000 (`max_rows`). Every result stops at 32 MiB of output, a result over files at 16 MiB (`datafusion_max_output_bytes`). For files, `--max-rows 0` also lifts the 10,000 rows of `datafusion_max_result_rows`, and cells are complete in machine formats: 0.x cut them at 2,048 characters. `-o csv` has no `truncated` field and prints a warning on standard error when rows were left out.

### Other output changes

- `\er` and `\config show|get` print rows under `-o json|jsonl|csv`.
- Under `-o json|jsonl`, status sentences (`\x`, `\h`, "No saved sessions") go to standard error, and an empty database listing (`\dt`, `\l`) is an empty result. `\s`, `\n` and `\r` are text for people: under `json` and `jsonl` they go to standard error too. `\ddl` prints SQL text, and `\d table` is JSON only under `json` and `jsonl`. Standard output holds results only.
- With `\e` on, a write that cannot be explained is refused. 0.x ran it. On MongoDB, Redis, White Dragon, S3, DynamoDB and CloudWatch Logs, which have no query plans, `\e` itself is refused.
- `\ef` and `\ex` write plain text to a pipe or a file. 0.x put color codes and emoji in it.
- `\d`, `\dt` and `\ddl` name the real database on MySQL and ClickHouse. 0.x printed `main` or `default`.
- A connection error is printed once. Under `json` or `jsonl` it is one JSON line on standard error. A command line that does not parse (unknown flag, bad value) is the exception: plain text, exit 2.
- Logs go to standard error in every mode, and the slow-statement warning of the SQL driver (which printed your SQL) is off unless you ask for debug logs.
- A value a driver cannot decode is an error that names the column. SQLite and MySQL used to print `[... conversion not implemented]` in the cell, PostgreSQL `?error?`. Select it as text (`CAST(col AS TEXT)`) to see it.

## Exit codes and runs

### The default limit is 30 seconds, and it now applies everywhere

`query_timeout_seconds = 30` was already in your config, but 0.x did not enforce it on SQLite, MySQL, MongoDB, ClickHouse, Elasticsearch, files, or in Python. A statement that ran for a minute now fails after 30 seconds without any flag. This is the change most likely to hit a script. For long jobs pass `--timeout 0` (Python: `connect(timeout=0)`), or raise `query_timeout_seconds` (1 to 86,400), for example with `dbcrust config set query_timeout_seconds 300`.

### Exit 124 for a timeout

A statement that runs past `--timeout` (or `query_timeout_seconds`) fails with the error code `timeout` and **exit 124**, on every engine. It used to be exit 1, and on some engines the timeout did nothing. Check `$? -eq 124` where you checked for 1.

- SQLite is interrupted in the middle of a statement, a CPU-bound one included. With 0.40.0 a runaway query under `--timeout 1` simply kept running.
- PostgreSQL, Redshift, ClickHouse, MongoDB (`maxTimeMS`) and MySQL `SELECT`s are stopped by the server.
- For other MySQL statements DBCrust stops waiting at the limit and sends `KILL QUERY`; Elasticsearch may keep running. A write may still commit. See [known limits](#known-limits).

```bash
dbcrust ./app.db --timeout 1 -o json -c "with recursive c(x) as (select 1 union all select x+1 from c) select count(*) from c"
```

```text
{"error":{"code":"timeout","message":"Error executing query: Query error: query timed out after 1s and was interrupted"}}
```

The exit code is 124. The old exit code 130 is gone from the contract: Ctrl-C ends a one-shot run from the signal, so a shell shows 130 and the output of that run is not to be trusted.

### A run stops at the first failure

Every `-c` and `-f` of one run is part of one session. The first one that fails ends the run, with exactly one error object and its exit code. 0.x went on to the next one.

```bash
dbcrust ./app.db -o json -c "select 1" -c "select nope" -c "select 3"
```

```text
0.40.0  …three results: 1, the error, and 3 — exit 1
1.0     the result of 1, then the error — exit 1, and "select 3" does not run
```

If you relied on "run the rest anyway", call `dbcrust` once per statement.

### Failing backslash commands

In every format, a backslash command that fails exits 1 (`\collections` on SQLite was exit 0 before, in table mode too). Under `-o json|jsonl` it writes `{"error":{"code":"command_error",…}}` on standard error and exits 1. A command that belongs to another engine (`\collections` on SQLite) is an error, not a one-row result. A saved query or `\find` that hits `--timeout` or `--read-only` keeps exit 124 or 4. `\ddl` of a table that does not exist is an error, and so is `\sd` of a session that does not exist. SQL or `-c` without a connection is `usage_error`, exit 2.

### A mistyped path is not a PostgreSQL server

`dbc ./notes.txt` is now an error about the file (exit 3). 0.x tried to connect to PostgreSQL. `host/database`, as in `localhost/shop`, is still a PostgreSQL address. If the server cannot be found, the error adds that no such file exists. URL schemes may be written in any case.

## One connection per run

On SQLite and MySQL a session is now one connection, so transactions work.

```bash
dbcrust ./app.db -o json -c "create table if not exists tx(a)" -c "BEGIN" -c "insert into tx values (1)" -c "ROLLBACK" -c "select count(*) as n from tx"
```

```text
0.40.0  {"columns":["n"],"rows":[["1"]],…}      the row was committed anyway
1.0     {"columns":["n"],"rows":[["0"]],…}
```

- **SQLite**: one connection for statements and metadata. Statements no longer rotate between pooled connections.
- **MySQL**: one held connection (`BEGIN` used to fail with error 1295; temporary tables and session variables were lost). `USE db` is remembered across a reconnect. Connecting and reconnecting give up after 10 seconds (exit 3).
- **PostgreSQL, Redshift, SQL Server**: unchanged, already one connection.
- **ClickHouse and the other HTTP engines** keep no session between statements: a temporary table or a `SET` is gone for the next statement.

If the connection is lost while a transaction is open, the next statement is refused instead of running in autocommit, and `COMMIT` on a lost connection is an error. That includes `SET autocommit=0` and the other ways MySQL starts a transaction. This check is on PostgreSQL, MySQL and SQLite; [Redshift and SQL Server](/dbcrust/reference/stability/#exceptions-by-engine) do not have it. In 0.x a `DELETE` typed after the server dropped the connection could be committed on a new one.

- On SQLite, a statement stopped by `--timeout` or Ctrl-C makes SQLite roll back an open transaction. The next statement is then refused once, instead of running in autocommit.
- When a MySQL connection had to be replaced and no transaction was open, one notice on standard error says that session variables, locks and temporary tables are gone.

## Python

| Before | Now |
|---|---|
| Every query got the CLI's automatic `LIMIT 100` | No automatic limit: you get every row the engine returns, up to its own ceiling (see [truncated](#truncated-means-rows-were-cut)) |
| `connect()` printed `Server:` and `Version:` | Prints nothing |
| `connect(timeout=…)` and `query_timeout_seconds` were ignored | A statement past the timeout raises `DbcrustTimeoutError`. Without `timeout=`, `query_timeout_seconds` applies (30 seconds by default); `timeout=0` turns it off. A negative or NaN timeout is a `DbcrustArgumentError` |
| `connect(auto_commit=False)` was accepted and did nothing | Raises `DbcrustArgumentError` (also `connection.auto_commit = False`) |
| `rollback()` raised `NotImplementedError` | Raises `DbcrustNotSupportedError`, which is a `DbcrustCommandError` and still a `NotImplementedError`. `BEGIN` … `ROLLBACK` as statements work |
| `row.get("typo")` returned `None` | Raises `KeyError`. Use `row.get("typo", None)` for a default |
| `database_type` was only known for three URL prefixes | The lower-case engine, for every engine: `postgres`, `mysql`, `sqlite`, `clickhouse`, `mongodb`, … |
| `connection.connection_url` returned the URL you gave, password included | The password and tokens are replaced by `[REDACTED]`. `dbcrust.redact_url(url)` does the same for any URL |
| A result cut by a limit looked complete | `cursor.truncated` is `True` and a `UserWarning` is raised |
| `PyDatabase`, `PyConfig`, `run_cli_loop` were in `__all__` | Still importable, no longer in `__all__` |
| `cursor.nextset()` kept the first statement's columns | Moves columns, `description` and rows to the next set |
| `executescript()` split on every `;` | Splits like the CLI: a `;` in a string or comment does not end a statement; MongoDB, Elasticsearch and White Dragon scripts are split too |

`import dbcrust; dbcrust.__all__` no longer lists `PostgresClient`. NULL is `None` and values are whole, as in the [results](#results-in-json-jsonl-csv-and-python) above.

## Engines

### MongoDB

- **Only commands run.** `db.<c>.find(filter, projection)` with `.sort()`, `.skip()` and `.limit()`, `db.<c>.aggregate([...])`, `db.stats()`, a collection name, `CREATE`/`DROP COLLECTION|DATABASE [IF [NOT] EXISTS]`, and a `SELECT` that translates. Anything else is an error, where 0.x returned a successful one-cell table that said "Error". A bare name must be an existing collection. `db.<c>.find(...)` takes strict JSON; `limit(0)` is refused.
- **A `SELECT` DBCrust cannot translate is refused** (`JOIN`, `GROUP BY`, `DISTINCT`, aliases, expressions, `= NULL`). 0.x ignored the parts it did not understand and answered anyway. Use `aggregate()` for grouping. `SELECT count(*) FROM c [WHERE …]` works.
- **Some `SELECT`s return different rows, with no error.** A quoted `'25'` is text and no longer matches the number 25. `LIKE` matches the whole value (it matched any value containing the text): write `'%d%'` for "contains". Only the fields you select come back, `ORDER BY` is applied (both were ignored), and `LIMIT 0` returns no rows. `find` has no hidden limit of 100: `--max-rows 0` returns everything.
- A filter with a comma is no longer cut in two, `.limit(0)` no longer means "no limit", and text containing `dbStats` no longer returns statistics.
- `--read-only` accepts what the MongoDB parser accepts as a read, and refuses `$out` and `$merge` pipelines and `\cmi` / `\ddmi` (exit 4). It used to match method-name prefixes.
- `\search` without a text index says so and names the command that creates one.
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
- Backslashes in values are shown as the server wrote them (`a\b`), and an array keeps the server's escapes, so it can be read back. An empty array is `[]`; it was `[] (0)`. A tab-separated escape is decoded once.
- `WITH TOTALS` and `extremes` sections are read correctly, and a failure that comes in the middle of a streamed result is reported with the server's message.
- A timeout is `timeout`, exit 124, also when it comes in the middle of a streamed result.
- Leading and trailing spaces in values and column names are kept (they were trimmed).

### MySQL

- `BEGIN`, `LOCK TABLES`, temporary tables and session variables work. See [one connection per run](#one-connection-per-run).
- Zero dates (`0000-00-00`) and partial dates (`2024-05-00`) print as MySQL prints them, with the fraction of `DATETIME(6)`. They were `NULL` or an error. `TIME` reads its full range (`-838:59:59` to `838:59:59`).
- `\di` lists the indexes, and `\er` prints the whole plan. They printed a hint and a shortened plan.
- After `USE` or `\c`, the same statement reads the new database. 0.x could keep reading the old one.
- A statement that is only an executable comment, such as `/*!50000 SELECT 5 */`, runs. It was skipped.
- The server's own time limit (`max_execution_time`, MariaDB `max_statement_time`) is a `timeout`.

### SQLite

- `sqlite://:memory:` and `sqlite:///:memory:` open an in-memory database. They named a file called `:memory:` or failed. The database lives as long as the run.
- Four slashes, as in `sqlite:////srv/shop.db`, always mean an absolute path. With three, `sqlite:///shop.db` opens `/shop.db` if it exists and else `shop.db` in the current directory, as in 0.x. A `note:` on standard error now names the file it opened. A session you save from now on reopens exactly that file; those saved by 0.x still look in both places.
- `?mode=ro` opens the file read-only. `mode` was ignored; any value but `ro` and `rw` is now an error.
- Opening a file no longer switches it to the WAL journal mode. A file that 0.x opened stays in WAL until you run `PRAGMA journal_mode=DELETE`.
- `--read-only` accepts only pragmas that read, and opens the file read-only. A refused pragma is exit 4. The same list applies to libSQL.
- A statement you repeat after `ALTER TABLE` works. 0.x could fail on it.
- `\c other` is an error. It used to say it switched while every query kept reading the same file. Open the other file, or use a saved session.

### PostgreSQL

- An unknown `sslmode` is an error; it was read as `prefer`. `sslrootcert` in the URL is used; it was ignored. `sslrootcert=system` means the public CAs built into DBCrust, and `verify-full` unless you give an `sslmode`.
- `timetz` shows its offset (`12:34:56+02`). `inet` and `cidr` values with a prefix decode (they printed `?error?`). Arrays of any dimension decode, and so do arrays of enums, domains, composites, `citext` and network types. An array of another extension type, such as `ltree[]`, is an error that asks for `col::text`.
- A statement you repeat after its table changed works. It failed with `cached plan must not change result type`.

### Elasticsearch

- `?timeout=SECONDS` in the URL is used; it was ignored. Zero, or more than 86400, is an error.

### Files

- An untyped `NULL`, as in `SELECT NULL AS a`, is `null` in JSON. It was the text `NULL`.
- A glob reads only the files it matches: `logs/app-*.csv` no longer reads every file in `logs`. Files in one glob may differ: blank files are ignored, CSV column types are widened, Parquet columns are merged by name. CSV files in one glob must have the same column names in the same order; otherwise the connection fails with exit 3 (0.40.0 returned wrong rows). See [file formats](/dbcrust/user-guide/file-formats/).

## Saved queries

- The number of arguments is checked: too few or too many is an error that names the usage, and nothing is sent to the database. 0.x ran `byid` with a literal `$1` when you gave none, and ignored extra arguments.
- A parameter inside quotes is a value: in `WHERE name = '$1'` the argument is escaped for the quote around it. A bare `$1` is the text as typed. A parameter in a comment is text.
- At the interactive prompt, a paragraph that is only saved-query calls next to a statement that writes is refused before anything is sent. `-c` and `-f` are unchanged.
- A query with `$1`, `$*` or `$@` is saved without a test, and DBCrust says so. 0.x tested the text with the parameter still in it, so a query such as `… IN ($@)` could not be saved.
- The 52 reserved words (`select`, `vacuum`, `use`, `table`, …) are never a saved query name, as before.

## Sessions and other commands

- **`\s <name>`** connects to that saved session (it only printed that the session existed). A failed switch keeps the old connection; a one-shot run stops with exit 3. Display toggles carry over, and the saved SSH tunnel travels with the session.
- **Passwords:** a password lookup or prompt happens only when the server rejected the credentials. `connection refused` and `permission denied` no longer ask for a password.
- **Saved passwords on Linux:** `dbcrust secrets unlock` now really unlocks the store for the login session. Where nothing can be cached (no kernel keyring, or the encrypted file on macOS and Windows), it says so and exits 2. `dbcrust secrets lock` also removes a key kept by 0.x.
- **SSH tunnels:** without a port in the tunnel, the `Port` of `~/.ssh/config` applies; 0.x always used 22. When several patterns match a host, the longest wins; the choice was random. A password in a tunnel is still ignored, now with a warning.
- **Recent connections** keep the right path and options. 0.x could save a SQLite path twice, and a `;` CSV delimiter as `&`. Such entries do not repair themselves: clear them with `\rc`.
- **Docker:** `percona` and `postgis` images are recognized, as MySQL and PostgreSQL.
- **Vault:** the cache keeps the lease Vault issued instead of an invented one-hour lease. Credentials cached by 0.x are listed but never reused: each role gets one new lease after the upgrade. `\vcr <role>` fetches fresh credentials for one cached role (`\vcr` alone reloads the cache). After `vault login`, a new cache replaces the old one instead of locking it.
- **History** keeps the newest 1,000 lines per file. It kept 50.
- **`metadata_timeout_seconds`** now does what it says for autocomplete; `\d`, `\dt`, the schema browser and the desktop app wait at least 60 seconds. A slow or failing catalog is skipped for about 30 seconds and one hint names the setting.
- **`\h`** lists the MongoDB commands too.
- **`dbcrust --update`** on Windows prints the PowerShell command. The install scripts now install `dbcrust-agent` too, and on x86_64 Linux a build that starts on every distribution.
- **Shell completion**: `--completions powershell`. `power-shell` and `pwsh` still work.
- **`dbcrust-agent`** prints an error code it does not know as the broker sent it (`rate_limited`) and exits 1.

## Desktop app

- A [saved query](/dbcrust/desktop/workspace/) runs when you type its name and arguments in the editor, as at the prompt. A call stuck to other SQL is refused.
- A click anywhere in the editor places the cursor, and tabs, pages and results change without animation.

## Django

- `python manage.py dbcrust --debug` works (it passed `--debug` to the binary, which refused it).
- `dbcrust_analyze --model-query` works with your models in scope; `--query` analyzes raw SQL; `--all-issues` lifts the cap of 10 for `--code-file` too. Both `--query` and `--model-query` **run** what you give them.
- `dbcrust_analyze` exits non-zero when the query fails, the file is missing or does not parse, or a model name is ambiguous (use `get_model("app.Name")`). It used to print the error and exit 0.
- The "add an index on sort columns:" advice names columns, or none for an expression sort. It used to suggest an index on nothing.
- An N+1 report chooses between `select_related` and `prefetch_related` from the SQL, and describes both when it is not sure. 0.x chose by the number of queries, and printed the invented name `related_field`.
- The reported location is the line of your code, whatever the name of its file, and not a line of Django. A request with a critical problem never gets a grade better than C, and a plain loop is no longer reported as `inefficient_count`.

## Known limits

These are not fixed in 1.0, and fixing one later is not a break.

- **MariaDB** session handling (the held connection, transaction tracking, `max_statement_time`) is written for MySQL and has not been tested against MariaDB.
- **Any MySQL statement that is waiting in `SLEEP()` returns `1` when the server stops it** instead of an error, so a timeout on it exits 0. That includes `insert into t select sleep(5)` with `--timeout 1`, which commits:

  ```bash
  dbcrust mysql://root@127.0.0.1:33306/ -o json --timeout 2 -c "SELECT SLEEP(5)"
  ```

  ```text
  {"columns":["SLEEP(5)"],"rows":[["1"]],"row_count":1,"truncated":false}
  ```

- **A timed-out write may still commit.** Where DBCrust can only stop waiting (Elasticsearch) or the kill may arrive too late (MySQL statements that are not `SELECT`s), the server may finish the statement. The timeout message says so.
- **`truncated` costs one extra row.** To know whether more rows exist, DBCrust asks for one more than the limit. A function with a side effect in a limited `SELECT`, such as `nextval()`, runs once more than the rows you see.
- **A transaction opened inside a stored procedure, or by `XA`, is not tracked.** If the connection is lost then, the next statement is not refused. DBCrust tracks transactions that start with `BEGIN`, `START TRANSACTION` or `SET autocommit=0`.
- **Ctrl-C in a one-shot run** gives no JSON and no exit code of its own.
- **`--read-only` is a guard, not a guarantee.** It checks the statement text and sets connect-level read-only modes where the engine has them (SQLite, PostgreSQL). For a hard limit use a read-only file or database role. See [read-only limits](/dbcrust/ai-agents/quickstart/#read-only-limits).

## Checklist

1. Give jobs that run longer than 30 seconds `--timeout 0` (Python: `connect(timeout=0)`) or a larger `query_timeout_seconds`.
2. Search your scripts for code that treats `""`, `"NULL"` or `"\N"` as NULL in JSON output.
3. Replace exit-code checks for a timeout (1) with 124.
4. Split `-c` lists whose later statements must run after an earlier failure.
5. In Python: drop `PostgresClient`, `transaction()` and `auto_commit=False`; catch `KeyError` from `row.get`; expect every row from a query (up to the engine's ceiling).
6. Read your MongoDB and ClickHouse queries once: anything DBCrust could not run exactly is now an error, or returns different rows (`LIKE`, quoted numbers).
7. Regenerate your shell completion script.
