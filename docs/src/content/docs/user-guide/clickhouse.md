---
title: ClickHouse
description: Connect to ClickHouse over HTTP with DBCrust, and see how its results and read-only mode work.
---

DBCrust talks to ClickHouse over its HTTP interface. The server keeps no session between two statements.

| | |
|---|---|
| URL | `clickhouse://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Enforced by the server |
| Broker for agents | Yes |

## Connect

In your shell:

```bash
dbc clickhouse://alice@ch.example.com:8123/shop
dbc clickhouse://alice@ch.example.com:8443/shop   # TLS
dbc docker://my-clickhouse
```

- The port defaults to 8123 and the database to `default`.
- Port 8443 uses TLS. On another port, add `?ssl=true`.
- Ports 9000 and 9440 speak the native protocol, which DBCrust does not. The error says which port to use.
- Leave the password out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).

## Run queries

```sql
SELECT id, status, total, tags FROM orders WHERE has(tags, 'eu');
```

```text
id | status | total | tags        
---+--------+-------+-------------
 1 | paid   |  49.9 | ['new','eu']
 3 | paid   |  8.25 | ['eu']      
(2 rows)
```

- A `SELECT` without `LIMIT` returns at most 100 rows. Change it with [`default_limit`](/dbcrust/reference/configuration-reference/).
- Do not end a statement with `FORMAT …`: DBCrust refuses it. Choose the output with `-o`.
- `USE`, `SET` and temporary tables do not last until the next statement. Switch database with `\c shop`.
- Ctrl-C and `--timeout` stop the statement on the server. A failed statement is reported with the server's message and is not run again.

DBCrust runs each statement with `wait_end_of_query=1`: the server finishes the query before it sends the first row.

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases |
| `\c shop` | Switches to another database |
| `\dt` | Tables |
| `\d orders` | Columns of a table |
| `\ddl orders` | Compact `CREATE TABLE` text |

`\di` and `\du` are not available here.

## Values

| Type | You get |
|---|---|
| `Array`, `Tuple`, `Map`, `Nested` | The server's own text, which it can read back: `['a','b,c']`, `('a',1)`, `{'k':'v'}` |
| `Decimal` | Without trailing zeros: `49.9` |
| `NULL` | `null` in JSON. In tables and CSV it prints as `\N`, so it looks the same as the text `\N` |

Spaces and empty strings are kept. `WITH TOTALS` adds the totals as a last row, and `extremes = 1` adds the minimum and maximum rows after the data. A row whose width differs from the header is an error.

## Read-only

```bash
dbc clickhouse://alice@ch.example.com/shop --read-only
```

Two checks apply:

1. DBCrust reads each statement and refuses writes and DDL. The run exits with code 4.
2. Every request carries `readonly=1`, so the server refuses writes, changes of settings, and functions such as `url()`. Those are server errors (exit code 1).

A user with only `SELECT` is the hard limit.

## Agents

ClickHouse can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/). Create a user for it:

```sql
CREATE USER dbcrust_agent IDENTIFIED WITH sha256_password BY '…' SETTINGS readonly = 1;
GRANT SELECT ON shop.* TO dbcrust_agent;
```

`readonly = 1` makes the server refuse writes and changes of settings, whatever the client sends.

## Limits

- The native protocol is not supported.
- DBCrust asks for uncompressed responses, so a large result uses more network than in `clickhouse-client`.
- There are no transactions: statements of one run are independent.
