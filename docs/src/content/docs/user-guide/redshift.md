---
title: Amazon Redshift
description: Connect to a Redshift cluster or Serverless workgroup with a database user, and see how it differs from PostgreSQL.
---

DBCrust connects to Redshift clusters and Serverless workgroups with a database user and password. IAM sign-in is not supported.

| | |
|---|---|
| URL | `redshift://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust, inside a read-only transaction |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc redshift://alice@my-cluster.abc123.eu-west-1.redshift.amazonaws.com:5439/dev
dbc "redshift://alice@wg.123456789012.eu-west-1.redshift-serverless.amazonaws.com/dev?sslmode=verify-full"
```

- The port defaults to 5439 and the database to `dev`.
- Leave the password out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).
- For a cluster in a private network, use an [SSH tunnel](/dbcrust/advanced/ssh-tunneling/).

| URL option | Default | Meaning |
|---|---|---|
| `sslmode` | `require` | `require` encrypts without checking the certificate. `verify-ca` and `verify-full` check it; the Amazon authorities are built in. `disable`, `allow` and `prefer` are for an SSH tunnel or a test server |
| `sslrootcert` | | PEM file of another authority to trust |
| `application_name` | `dbcrust` | Name shown in `STV_SESSIONS` |

`redshift+tls://` refuses the three modes that allow plain text.

## Run queries

All statements of one session share one connection, so `SET`, temporary tables and `BEGIN` … `COMMIT` work as in `psql`.

- A `SELECT` without `LIMIT` returns at most 100 rows. Change it with [`default_limit`](/dbcrust/reference/configuration-reference/).
- A result is read whole before it is shown, so keep a limit on large tables.
- Several statements in one string show the first result that has rows.
- Ctrl-C and `--timeout` cancel the statement on the server. The session continues.
- `EXPLAIN SELECT …` and `\e` show Redshift's text plan. There is no plan viewer and no `EXPLAIN ANALYZE`; for a query that has run, read `SVL_QUERY_REPORT`.

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases |
| `\c shop` | Opens a new connection to another database |
| `\dt` | Tables, views and external tables; `schema.name` outside `public` |
| `\d sales.orders` | Columns with their encoding, then the distribution style, sort key and keys |

Redshift has no indexes. Primary, unique and foreign keys are declared but not enforced.

Redshift tells the encodings and sort key only for schemas on the `search_path`. If they are missing, run `SET search_path TO sales, public;` first.

## Values

Values print as Redshift formats them. `SUPER` is JSON text; `VARBYTE`, `GEOMETRY` and `GEOGRAPHY` are hexadecimal. `NULL` is `null` in JSON and an empty cell in tables and CSV.

## Read-only

```bash
dbc redshift://alice@my-cluster.abc123.eu-west-1.redshift.amazonaws.com/dev --read-only
```

1. DBCrust accepts one `SELECT`, `WITH … SELECT`, `SHOW` or `EXPLAIN` at a time. It refuses the rest with exit code 4, including `COPY` and `UNLOAD`, which read and write S3, `CALL`, `VACUUM` and `SELECT … INTO`.
2. Each statement runs inside `BEGIN READ ONLY` … `ROLLBACK`. It is not proven that a cluster enforces this, so do not count on it.

The hard limit is a user that can only read:

```sql
CREATE USER reporting PASSWORD '…';
GRANT USAGE ON SCHEMA sales TO reporting;
GRANT SELECT ON ALL TABLES IN SCHEMA sales TO reporting;
```

## Agents

The broker does not accept Redshift (`unsupported_engine`), because Redshift has no read-only session to enforce. An agent can use a session with `--read-only` and the user above, but then it runs as you and can reach the password. See [Query from a coding agent](/dbcrust/ai-agents/quickstart/).

## Limits

- Not supported: IAM sign-in (`GetClusterCredentials`, Serverless `GetCredentials`, Identity Center) and the Data API.
- Redshift has no arrays, `jsonb` or extensions. Use `SUPER`, `LISTAGG` and `JSON_EXTRACT_PATH_TEXT`.
- This connector is tested against a simulated server, not against a live cluster.
