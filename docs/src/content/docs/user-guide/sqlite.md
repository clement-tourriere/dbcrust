---
title: SQLite
description: Open a SQLite file with DBCrust, query it, and share it safely with other programs and agents.
---

SQLite is built into DBCrust. Give it a file and it opens it; no server is involved.

| | |
|---|---|
| URL | `sqlite://`, or the path of a `.db`, `.sqlite` or `.sqlite3` file |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Enforced by the SQLite engine |
| Broker for agents | Yes |

## Connect

In your shell:

```bash
dbc ./shop.db                    # a path
dbc sqlite:////srv/data/shop.db  # four slashes: an absolute path
dbc sqlite://./shop.db           # a dot: a relative path
dbc sqlite://:memory:            # an empty database that ends with the run
```

The file must exist: a wrong path is an error (exit code 3), not a new database. To start a new database, create the file first:

```bash
touch shop.db && dbc ./shop.db
```

With three slashes, `sqlite:///shop.db` opens `/shop.db` if it exists, and else `shop.db` in the current directory. DBCrust then prints a `note:` on standard error that names the file it opened. A saved session always reopens that same file.

| URL option | Value |
|---|---|
| `mode` | `rw` (default), or `ro` to open the file read-only. Any other value is an error |

Opening a file does not change it: its journal mode stays what it was. Without `--read-only`, DBCrust turns foreign keys on, and sets `synchronous=NORMAL` if the file is in WAL mode, for its own session only.

## Run queries

All statements of one session share one connection, so transactions and temporary tables work.

```sql
SELECT * FROM orders WHERE status = 'paid';
```

```text
id | customer_id | status | total | created_at
---+-------------+--------+-------+-----------
 1 |           1 | paid   |  49.9 | 2026-01-04
 3 |           1 | paid   |  8.25 | 2026-01-06
(2 rows)
```

- A plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- `WHERE email ~ '^ada'` works: DBCrust adds a `regexp()` function.
- Ctrl-C and `--timeout` interrupt the statement inside the engine. If that ends a transaction, the next statement is refused once.

## Browse

| Command | Shows |
|---|---|
| `\l` | Attached databases |
| `\dt` | Tables |
| `\d orders` | Columns, indexes and foreign keys of a table |
| `\di` | Indexes |
| `\dp` | Common pragmas and their values |
| `\ddl orders` | Compact `CREATE TABLE` text |

A connection is one file, so `\c other` is refused. Open another file with `dbc <path>` or switch with `\s <session>`. SQLite has no users: `\du` is an error.

## Values

| Type | You get |
|---|---|
| `BLOB` | `\xff00` |
| `NULL` | `null` in JSON, an empty cell in tables and CSV |

Other values print as SQLite returns them. A value DBCrust cannot decode is an error that names the column. Select it as text with `CAST(col AS TEXT)`.

## Read-only

```bash
dbc ./shop.db --read-only
```

The file itself is opened read-only, `query_only` is on, and DBCrust refuses any statement that is not a read, with exit code 4. Only pragmas that read are accepted.

With `?mode=ro` in the URL the check is SQLite's alone: a write is then a statement error, exit code 1.

A file your account cannot write is the hard limit.

## Agents

A SQLite file can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/). SQLite has no roles: the permissions of the file are the boundary. Give the broker a copy that it can read and not write, rather than your live file. On Linux the service cannot see home directories, `/tmp` or `/var/tmp`: use a directory such as `/srv/dbcrust`.

## Limits

- `?mode=rwc`, which creates a missing file in other programs, is refused.
- DBCrust adds no encryption. A file made by SQLCipher cannot be opened.
