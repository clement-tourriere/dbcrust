---
title: MySQL and MariaDB
description: Connect to MySQL or MariaDB with DBCrust, and see how it handles sessions, dates, timeouts and read-only mode.
---

DBCrust talks to MySQL over one held connection, so transactions, session variables and temporary tables work. MariaDB uses the same code, but its session handling has not been tested.

| | |
|---|---|
| URL | `mysql://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Enforced by the server |
| Broker for agents | Yes |

## Connect

In your shell:

```bash
dbc mysql://alice@db.example.com:3306/shop
dbc "mysql://alice@db.example.com/shop?ssl-mode=VERIFY_IDENTITY"
dbc docker://my-mysql
```

- Without them, the port is 3306, the user `root` and the database `mysql`.
- Leave the password out of the URL. DBCrust looks in its [secret store](/dbcrust/user-guide/secret-storage/), then in your MySQL option file, then asks. It reads the first of `$MYSQL_CONFIG`, `~/.my.cnf`, `/etc/mysql/my.cnf`, `/etc/my.cnf` and `/usr/local/etc/my.cnf` that has a password for this server. `\myconf` in the prompt shows which file is used.
- Connecting and reconnecting give up after 10 seconds (exit code 3).
- A host that ends in `.localhost` connects to 127.0.0.1.

| URL option | Value |
|---|---|
| `ssl-mode` | `DISABLED`, `PREFERRED` (default), `REQUIRED`, `VERIFY_CA` or `VERIFY_IDENTITY` |
| `ssl-ca`, `ssl-cert`, `ssl-key` | Paths of a certificate authority (CA), a client certificate and its key |
| `socket` | Path of a Unix socket |
| `charset`, `collation`, `timezone` | Settings of the session |

`PREFERRED` and `REQUIRED` encrypt without checking the certificate. Use `VERIFY_IDENTITY` across a network you do not control. A server with a self-signed certificate then fails with `invalid peer certificate: UnknownIssuer`: pass its CA in `ssl-ca`.

## Run queries

Type SQL as in the `mysql` client. `USE` and `SHOW` work, and `USE` is remembered if DBCrust has to reconnect.

```sql
USE shop;
SHOW INDEX FROM orders;
SELECT id, status, total FROM orders;
```

```text
id | status  | total
---+---------+------
 1 | paid    | 49.90
 2 | pending | 12.50
 3 | paid    |  8.25
(3 rows)
```

- `\G` is a syntax error. Type `\x` to show one field per line.
- A plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- The server stops a `SELECT` at the time limit (`max_execution_time`, or `max_statement_time` on MariaDB). For other statements, and for Ctrl-C, DBCrust sends `KILL QUERY` on a second connection.
- If the connection is lost inside a transaction, the next statement is refused, so it cannot run in autocommit by accident. With no transaction open, DBCrust reconnects and one notice says that session variables, locks and temporary tables are gone.

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases |
| `\c shop` | Switches to another database |
| `\dt` | Tables |
| `\d orders` | Columns, indexes and foreign keys of a table |
| `\du` | Users |
| `\ddl orders` | Compact `CREATE TABLE` text |

`\di` does not list indexes here: use `\d orders` or `SHOW INDEX FROM orders`.

## Values

| Type | You get |
|---|---|
| `JSON` | Compact JSON text |
| `DECIMAL` | Every digit: `49.90` |
| `BINARY`, `BLOB` | `\xff00` |
| `BIT` | The number: `5` |
| `DATE`, `DATETIME`, `TIMESTAMP` | What MySQL prints, including `0000-00-00` and `2024-05-00`. A fraction shows when it is not zero, without trailing zeros |
| `TIME` | The full range, `-838:59:59` to `838:59:59` |
| `NULL` | `null` in JSON, an empty cell in tables and CSV |

A value DBCrust cannot decode is an error that names the column. Select it as text with `CAST(col AS CHAR)`.

## Read-only

```bash
dbc mysql://alice@db.example.com/shop --read-only
```

Two checks apply:

1. DBCrust reads each statement and refuses writes, DDL and anything it does not recognize as a read. The run exits with code 4.
2. The session runs `SET SESSION TRANSACTION READ ONLY`, so the server refuses writes too.

A user that only has `SELECT` is the hard limit.

## Agents

MySQL and MariaDB can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/). Create a user for it:

```sql
CREATE USER 'dbcrust_agent'@'10.0.%' IDENTIFIED BY '…' WITH MAX_USER_CONNECTIONS 5;
GRANT SELECT ON shop.* TO 'dbcrust_agent'@'10.0.%';
```

Restrict the host part to the address the broker connects from. Grant `SELECT` on chosen tables when the whole database is too much.

## Limits

- A write that passes the time limit may still commit: the kill can arrive too late. The timeout message says so.
- A statement waiting in `SLEEP()` returns `1` when the server stops it, not an error. A timeout on it therefore exits with 0, and `INSERT INTO t SELECT SLEEP(5)` commits.
- MariaDB: the held connection, transaction tracking and `max_statement_time` are written for it but not tested against a server.
