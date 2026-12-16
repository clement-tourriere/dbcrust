---
title: SQLite
description: Open a SQLite file with DBCrust, and know what opening it changes.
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
dbc sqlite:///srv/data/shop.db   # an absolute path has three slashes
dbc sqlite://:memory:            # an empty database that ends with the run
```

The file must exist: a wrong path is an error (exit code 3), not a new database. To start a new database, create the file first:

```bash
touch shop.db && dbc ./shop.db
```

:::caution
Opening a file without `--read-only` switches it to SQLite's WAL journal mode. The change stays in the file, and `-wal` and `-shm` files appear next to it while it is open. Open a file that other programs depend on with `--read-only`, which leaves the journal mode alone.
:::

Without `--read-only`, DBCrust also turns foreign keys on and sets `synchronous=NORMAL` for its own session.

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

- A `SELECT` without `LIMIT` returns at most 100 rows. Change it with [`default_limit`](/dbcrust/reference/configuration-reference/).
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

A file your account cannot write is the hard limit.

## Agents

A SQLite file can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/). SQLite has no roles: the permissions of the file are the boundary. Give the broker a copy that it can read and not write, rather than your live file. On Linux the service cannot see `/home`, so put the file elsewhere.

## Limits

- `?mode=rwc` in the URL does not create a missing file.
- DBCrust adds no encryption. A file made by SQLCipher cannot be opened.
