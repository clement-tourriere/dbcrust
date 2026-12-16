---
title: libSQL and Turso
description: Connect to Turso or a self-hosted libSQL server over HTTP with a token.
---

DBCrust connects to [Turso](https://turso.tech) and to a self-hosted `sqld` over HTTP. The server runs SQLite, so you write SQLite SQL.

| | |
|---|---|
| URL | `libsql://` or `turso://`; `libsql+http://` without TLS |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust, with the server's own answer for each statement |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc libsql://shop-alice.turso.io      # asks for the token
dbc libsql+http://localhost:8080      # a local sqld
```

- The port defaults to 443, or 8080 with `libsql+http://`.
- Create a token with `turso db tokens create shop`. DBCrust asks for it when the server wants one and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/), tied to this host, port, namespace and transport. `?authToken=…` also works, but leaves the token in your shell history.
- For a `sqld` with namespaces, add `/name` to the URL.
- Plain HTTP to another machine is refused, because the token would travel unencrypted. Add `?tls=false` if you accept that.

A local SQLite file is not libSQL: open it with the [SQLite](/dbcrust/user-guide/sqlite/) connector.

## Run queries

```sql
BEGIN;
DELETE FROM sessions WHERE expires < unixepoch();
SELECT count(*) FROM sessions;
ROLLBACK;
```

- Each statement is one request, and nothing lasts between two of them except an open transaction. The server ends a transaction that stays idle; the next statement then says `the open transaction was lost`, and the server has already rolled it back.
- A `SELECT` without `LIMIT` returns at most 100 rows. Change it with [`default_limit`](/dbcrust/reference/configuration-reference/). A result is transferred whole before it is shown, and Turso bills the rows read.
- `EXPLAIN` and `\e` show SQLite's query plan.
- `~` is not available: the server has no regular expressions.

## Browse

| Command | Shows |
|---|---|
| `\dt` | Tables and views |
| `\d orders` | Columns, indexes, foreign keys and the tables that refer to this one |
| `\l` | Attached databases |

## Values

Integers keep all 64 bits. A `BLOB` prints as `\xff00`. `NULL` is `null` in JSON and an empty cell in tables and CSV.

## Read-only

```bash
dbc libsql://shop-alice.turso.io --read-only
```

1. DBCrust accepts one `SELECT`, `WITH … SELECT`, `EXPLAIN` or reading `PRAGMA` at a time, and refuses the rest with exit code 4.
2. It then asks the server whether the statement only reads, and sends it only if the answer is yes.

DBCrust still decides. The hard limit is a read-only token: `turso db tokens create shop --read-only`, or a `sqld` token with the `ro` claim. `\serverinfo` shows what the token says about itself.

## Agents

The broker does not accept libSQL (`unsupported_engine`): it cannot prove that a token is read-only. An agent can use a session with `--read-only` and a read-only token, but then it runs as you and can reach the token. See [Query from a coding agent](/dbcrust/ai-agents/quickstart/).

## Limits

- Not supported: embedded replicas, sync, Turso's encryption keys, and creating databases or tokens.
- There is no way to cancel a statement on the server. Ctrl-C and `--timeout` drop the request, and the server may finish it.
