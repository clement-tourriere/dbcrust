---
title: "Python API Overview"
description: Query any DBCrust engine from Python with quick_query, connect and run_command.
---

# Python API

The `dbcrust` package runs the same Rust code as the command line.

```bash
uv add dbcrust        # or: pip install dbcrust
```

Python 3.10 or later. What stays stable in 1.x is listed in [Stability](/dbcrust/reference/stability/#python).

## Run a query

```python
import dbcrust

rows = dbcrust.quick_query("postgres://user@localhost/mydb", "SELECT id, name FROM users")
for row in rows:
    print(row[0], row.get("name"))
```

A row gives its values by position (`row[0]`), by name (`row.get("name")`), or all at once (`row.values()`, `row.columns()`). Values are strings, or `None` for a SQL NULL. A name the row does not have raises `KeyError`; `row.get("name", None)` returns a default instead.

The values are the same whole, undecorated texts that `-o json` prints (see [Stability](/dbcrust/reference/stability/#values)). The Python API applies no automatic `LIMIT` (that belongs to the command line), so you get every row the engine returns, up to the engine's own ceiling (see [Stability](/dbcrust/reference/stability/#results-limits-and-errors)). Nothing is printed when you connect.

`quick_script(url, sql)` runs several statements separated by `;` and returns the total number of rows the statements returned (0 for `INSERT`, `UPDATE` and DDL).

## Keep a connection open

```python
with dbcrust.connect("sqlite:///app.db") as connection:
    info = connection.get_server_info()
    print(info.database_type, info.version)

    with connection.cursor() as cursor:
        cursor.execute("SELECT id, name FROM users")
        print(cursor.description)      # column names
        first = cursor.fetchone()
        rest = cursor.fetchall()
```

Also on a cursor: `fetchmany(n)`, `executescript(sql)` then `nextset()` to move to the next result, and `rowcount`.

A query that runs longer than `timeout=SECONDS` is stopped with `DbcrustTimeoutError`. Without `timeout=`, the configured `query_timeout_seconds` applies, as on the command line; `timeout=0` turns the limit off. A negative or NaN timeout is an argument error.

`database_type` (on the connection and on `get_server_info()`) is the lower-case engine family: `postgres`, `mysql`, `sqlite`, `clickhouse`, `mongodb`, `elasticsearch`, `white-dragon`, `redis`, `mssql`, `redshift`, `libsql`, `influxdb`, `s3`, `dynamodb`, `cloudwatch`, `parquet`, `csv`, `json`, `duckdb`.

Know the limits:

- **No parameter binding.** `execute()` takes the SQL text only. Never build it from input you do not trust.
- **No transaction mode.** `connect(auto_commit=False)` raises `DbcrustArgumentError`, `commit()` does nothing and `rollback()` raises `DbcrustNotSupportedError`. A connection is one session, so you can still send `BEGIN` and then `COMMIT` or `ROLLBACK` as statements on SQLite, MySQL, PostgreSQL, Redshift and SQL Server.

## Also there

These exist but are not promised for 1.x (see [Not covered](/dbcrust/reference/stability/#not-covered)):

- `connect(host=…, port=…, user=…, password=…, database=…)` builds a URL from parts. Port 3306 gives MySQL and any other port PostgreSQL, and a `database` ending in `.db` gives SQLite; use a URL for anything else.
- `connection.execute_immediate(sql)` runs one statement without a cursor and returns the result set.
- `get_server_info()` also has `version_major`, `version_minor`, `supports_transactions` and `supports_roles`.

## Credentials are never handed back

`connection.connection_url` returns the URL you connected with, **redacted**: the
password and the value of any secret-looking query parameter (`password`,
`token`, `api_key`, `sslpassword`, …) are replaced by `[REDACTED]`. The same
redaction is applied to connection and driver error messages raised as
`DbcrustError` exceptions, so a URL quoted in an error text never leaks a secret.

```python
with dbcrust.connect("postgres://app:s3cret@db.example.com/shop?sslmode=require") as connection:
    print(connection.connection_url)
    # postgres://app:[REDACTED]@db.example.com/shop?sslmode=require
```

## Use the command line from Python

`run_command` takes the same arguments as the `dbcrust` command, prints what it prints, and returns its exit code:

```python
code = dbcrust.run_command(["dbcrust", "postgres://user@localhost/mydb", "-o", "json", "-c", "SELECT 1"])
code = dbcrust.run_with_url("session://prod", ["--read-only", "-c", "\\dt"])
dbcrust.run_cli("postgres://user@localhost/mydb")     # opens the interactive prompt
```

## Errors

All inherit from `dbcrust.DbcrustError`:

| Exception | When |
|---|---|
| `DbcrustConnectionError` | The connection failed |
| `DbcrustCommandError` | A statement failed |
| `DbcrustTimeoutError` | A statement ran past the timeout (a `DbcrustCommandError`) |
| `DbcrustNotSupportedError` | `rollback()` (a `DbcrustCommandError` and a `NotImplementedError`) |
| `DbcrustArgumentError` | Wrong arguments or URL |
| `DbcrustConfigError` | A configuration problem |

## Django

See [Django integration](/dbcrust/python-api/django-integration/) and the [ORM analyzer](/dbcrust/django-analyzer/).
