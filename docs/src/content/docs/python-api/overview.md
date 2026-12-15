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

A row gives its values by position (`row[0]`), by name (`row.get("name")`), or all at once (`row.values()`, `row.columns()`). Values are strings, or `None` for a SQL NULL.

The Python API returns every row. The automatic `LIMIT` of the command line does not apply, and nothing is printed when you connect.

`quick_script(url, sql)` runs several statements separated by `;` and returns the number of affected rows.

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

`connect(url, timeout=SECONDS)` stops any query that runs longer.

Know the limits:

- **No parameter binding.** `execute()` takes the SQL text only. Never build it from input you do not trust.
- **No transactions.** Every statement is committed as it runs. `rollback()` raises `NotImplementedError`, and `connect(auto_commit=False)` is refused.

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
| `DbcrustArgumentError` | Wrong arguments or URL |
| `DbcrustConfigError` | A configuration problem |

## Django

See [Django integration](/dbcrust/python-api/django-integration/) and the [ORM analyzer](/dbcrust/django-analyzer/).
