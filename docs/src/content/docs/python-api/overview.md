---
title: Query from Python
description: Run queries from Python with quick_query and connect, read rows, set a timeout and handle errors.
---

The `dbcrust` package uses the same code as the command line, and the same [URLs](/dbcrust/engines/).

```sh
uv add dbcrust        # or: pip install dbcrust
```

It needs Python 3.10 or later.

## Run a query

```python
import dbcrust

rows = dbcrust.quick_query("sqlite://./shop.db", "SELECT id, total FROM orders")
for row in rows:
    print(row[0], row.get("total"))
```

| On a row | You get |
|---|---|
| `row[0]` | A value by position |
| `row.get("total")` | A value by name. An unknown name raises `KeyError`. |
| `row.get("total", None)` | The same, with a default |
| `row.values()`, `row.columns()` | Every value, every name |

Every value is a string, numbers included. A SQL NULL is `None`. The exact form of each type is in [Stability](/dbcrust/reference/stability/#values).

You get every row: the `LIMIT 100` of the command line does not apply. Some engines have [a ceiling of their own](/dbcrust/reference/stability/#results-limits-and-errors). A result that was cut raises a `UserWarning`, and `cursor.truncated` is `True`.

`quick_script(url, sql)` runs several statements separated by `;`. It returns the number of rows they returned, `0` for an insert or DDL.

For an absolute path, write four slashes: `sqlite:////srv/data/shop.db`.

## Keep a connection open

```python
with dbcrust.connect("sqlite://./shop.db") as connection:
    with connection.cursor() as cursor:
        cursor.execute("SELECT id, total FROM orders")
        print(cursor.description)      # the column names
        first = cursor.fetchone()
        rest = cursor.fetchall()
```

| On a cursor | What it does |
|---|---|
| `fetchone()`, `fetchmany(n)`, `fetchall()` | Read rows |
| `executescript(sql)`, then `nextset()` | Run several statements, then go to the next result |
| `rowcount` | The number of rows |

`connection.get_server_info()` gives the `version` and the `database_type`, for example `postgres` or `sqlite`. `connection.connection_url` hides the password and tokens, as do the error messages.

## Know the limits

- **There are no parameters.** `execute()` takes SQL text only. Never put text from a user into it.
- **There is no transaction mode.** `auto_commit=False` is refused, `commit()` does nothing and `rollback()` raises an error. You can send `BEGIN`, then `COMMIT` or `ROLLBACK`, as statements on PostgreSQL, MySQL, SQLite, Redshift and SQL Server.
- **A statement stops after 30 seconds.** Use `connect(url, timeout=300)`, or `timeout=0` for no limit. Without it, `query_timeout_seconds` from the [configuration](/dbcrust/reference/configuration-reference/) applies.

## Handle errors

```python
try:
    rows = dbcrust.quick_query(url, "SELECT * FROM orders")
except dbcrust.DbcrustTimeoutError:
    print("too slow")
except dbcrust.DbcrustError as error:
    print(error)
```

| Exception | When |
|---|---|
| `DbcrustError` | The base of all the others |
| `DbcrustConnectionError` | The connection failed |
| `DbcrustCommandError` | A statement failed |
| `DbcrustTimeoutError` | A statement was too slow. It is a `DbcrustCommandError`. |
| `DbcrustNotSupportedError` | `rollback()`. It is a `DbcrustCommandError` and a `NotImplementedError`. |
| `DbcrustArgumentError` | A wrong argument or URL |
| `DbcrustConfigError` | A problem in the configuration |

## Run the command line from Python

These take the same arguments as [`dbcrust`](/dbcrust/reference/cli/), print what it prints, and return its exit code. Wrong arguments raise `DbcrustArgumentError`.

```python
code = dbcrust.run_command(["dbcrust", "sqlite://./shop.db", "-o", "json", "-c", "SELECT 1 AS one"])
code = dbcrust.run_with_url("session://shop", ["--read-only", "-c", "\\dt"])
dbcrust.run_cli("sqlite://./shop.db")     # opens the prompt
```

## Also there

These work, but [1.x does not promise](/dbcrust/reference/stability/#not-covered) to keep them:

- `connect(host=…, port=…, user=…, password=…, database=…)`. `host` is required. Port 3306 means MySQL and any other port PostgreSQL. Prefer a URL, above all for a file: `connect("sqlite://./shop.db")`.
- `connection.execute_immediate(sql)`, which runs one statement without a cursor.
- `version_major`, `version_minor`, `supports_transactions` and `supports_roles` on `get_server_info()`.

With Django: [find N+1 queries](/dbcrust/django-analyzer/), [watch every request](/dbcrust/django/middleware/) or [connect with your Django settings](/dbcrust/python-api/django-integration/).
