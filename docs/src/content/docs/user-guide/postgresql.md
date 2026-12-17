---
title: PostgreSQL
description: Connect to PostgreSQL with DBCrust, browse it, and see what read-only means there.
---

DBCrust talks to PostgreSQL directly. It can use TLS and your `~/.pgpass`, it cancels queries on the server, and its read-only mode is enforced by the server.

| | |
|---|---|
| URL | `postgres://` or `postgresql://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Enforced by the server |
| Broker for agents | Yes |

## Connect

In your shell:

```bash
dbc postgres://alice@db.example.com:5432/shop
dbc "postgres://alice@db.example.com/shop?sslmode=verify-full"
dbc docker://my-postgres
```

- The port defaults to 5432 and the database to `postgres`. DBCrust waits up to 15 seconds for a connection.
- Leave the password out of the URL. DBCrust looks in its [secret store](/dbcrust/user-guide/secret-storage/), then in `~/.pgpass` (or the file named by `PGPASSFILE`), then asks. `\pgpass` in the prompt shows which file is used.
- A host that ends in `.localhost` connects to 127.0.0.1.
- For a server behind a bastion, see [SSH tunnels](/dbcrust/advanced/ssh-tunneling/). For short-lived credentials, see [Vault](/dbcrust/advanced/vault-integration/).

### TLS

The URL takes `sslmode` and `sslrootcert`, the path of a certificate authority (CA) to trust.

| `sslmode` | Meaning |
|---|---|
| `disable` | No TLS |
| `prefer` | The default. TLS when the server has it, without checking the certificate. Otherwise no TLS |
| `allow` | No TLS. This driver treats it like `disable` |
| `require` | TLS or no connection, without checking who issued the certificate |
| `verify-ca` | The certificate must come from a trusted CA |
| `verify-full` | The same, and the host name must match |

Use `verify-full` across a network you do not control. Any other value is an error.

DBCrust trusts the public CAs built into it, and `sslrootcert=system` means these, with `verify-full` if you give no `sslmode`. It does not read the CAs installed on your system. For a private CA, name its file:

```bash
dbc "postgres://alice@db.example.com/shop?sslmode=verify-full&sslrootcert=/etc/ssl/company-ca.pem"
```

DBCrust also reads `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY` (a client certificate), `PGPASSWORD`, `PGAPPNAME` and `PGOPTIONS`, and `PGUSER` when the URL has no user. It does not read `PGHOST`, `PGPORT` or `PGDATABASE`: give a URL.

## Run queries

All statements of one session share one connection, so `BEGIN` … `COMMIT`, `SET` and temporary tables work as they do in `psql`. Type this in the prompt:

```sql
BEGIN;
UPDATE orders SET status = 'paid' WHERE id = 42;
COMMIT;
```

- A plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- Ctrl-C and `--timeout` cancel the statement on the server with `pg_cancel_backend`, and the session stays open. If the server does not answer within a few seconds, DBCrust drops the connection, with its `SET` values, temporary tables and open transaction.
- If the connection is lost inside a transaction, the next statement is refused, so it cannot run in autocommit by accident. `COMMIT` on a lost connection is an error.

`\e` shows the plan of a `SELECT` instead of running it, and `\ev` opens a full-screen plan viewer. Plans come from `EXPLAIN (FORMAT JSON)`: the query itself is not run. See [Query plans](/dbcrust/user-guide/advanced-features/#query-plans).

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases |
| `\c shop` | Switches to another database |
| `\dt` | Tables |
| `\d orders` | Columns, indexes and constraints of a table |
| `\du` | Roles |
| `\ddl orders` | Compact `CREATE TABLE` text |

`\di` does not list indexes here: use `\d orders`, or `SELECT * FROM pg_indexes`.

## Values

Tables shorten long JSON, arrays and vectors; `\cd` and `\vd` change how. In `json`, `jsonl`, `csv` and Python you get the whole value.

| Type | You get |
|---|---|
| `json`, `jsonb` | Compact JSON text |
| Arrays | PostgreSQL's own text, which the server can read back: `{a,"b,c"}`, `{{1,2},{3,4}}`. Also for enums, domains, composites, `citext` and network addresses |
| pgvector | `[1,2,3]` |
| `bytea` | `\xdeadbeef` |
| `boolean` | `true`, `false` |
| `timetz` | `12:34:56+02`, `08:00:00-03:30`, with fractional seconds when there are any |
| `date`, `timestamp`, `time` | Every value PostgreSQL accepts, with `infinity`, `24:00:00` and years `BC` |
| `timestamptz` | UTC: `2026-01-01T12:34:56+00:00` |
| `numeric` | Every digit, `NaN` and `Infinity` |
| Ranges, geometry, `bit`, `tsvector`, `tsquery`, `macaddr`, `pg_lsn`, `hstore`, `ltree`, `cube` | PostgreSQL's own text: `[1,5)`, `(1,2)`, `'fat':2 'rat':3A` |
| `money` | The plain amount with two decimals: `-1234567.89`. The server does not send its currency or its number of decimals; use `col::text` when `lc_monetary` is a currency without cents |
| `regclass` and other `reg…` types | The OID: that is all the server sends. `col::text` gives the name |
| `NULL` | `null` in JSON, an empty cell in tables and CSV |

A value of an extension type DBCrust does not know is shown as the text the server sent, or as `\x…` when it is not text. An array of such a type is an error that names the column. Select either as text, for example `SELECT col::text`.

## Read-only

```bash
dbc postgres://alice@db.example.com/shop --read-only
```

Two checks apply:

1. DBCrust reads each statement and refuses what is not a read: writes, DDL (`CREATE`, `DROP` and so on), a `WITH` that changes data, `SELECT … INTO`, `nextval` and advisory locks. The run exits with code 4.
2. Every connection starts with `default_transaction_read_only = on`, so PostgreSQL refuses a write that the first check missed.

A function with side effects outside the transaction, called from a `SELECT`, can still act. A role that can only read is the hard limit.

## Agents

PostgreSQL can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/). Create a role for it. Run this as an administrator, with your own password, database and schema:

```sql
CREATE ROLE dbcrust_agent LOGIN PASSWORD '…'
  NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;

ALTER ROLE dbcrust_agent SET default_transaction_read_only = on;
ALTER ROLE dbcrust_agent SET statement_timeout = '30s';
ALTER ROLE dbcrust_agent SET idle_in_transaction_session_timeout = '30s';

GRANT CONNECT ON DATABASE shop TO dbcrust_agent;
GRANT USAGE   ON SCHEMA public TO dbcrust_agent;
GRANT SELECT  ON ALL TABLES IN SCHEMA public TO dbcrust_agent;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO dbcrust_agent;
```

- Where you can, grant `SELECT` on chosen tables, columns, or views that leave sensitive columns out.
- Row-level security applies to this role like to any other.
- On PostgreSQL 14 and older, also run `REVOKE CREATE ON SCHEMA public FROM PUBLIC`.

The broker ignores `~/.pgpass` and sets `statement_timeout` on the server.

## Limits

- To know whether a result was cut, DBCrust asks for one row more than `--max-rows`. A function with a side effect in such a `SELECT`, for example `nextval()`, runs once more than the rows you see.
- A transaction opened inside a procedure is not tracked.
- Only a `SELECT` or a `WITH` has a plan here. In EXPLAIN mode, other statements that write are refused.
