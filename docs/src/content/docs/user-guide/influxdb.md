---
title: InfluxDB
description: Query InfluxDB 1, 2 and 3 in their own languages, and browse measurements.
---

The URL says which InfluxDB you connect to, and so which language you type.

| | |
|---|---|
| URL | `influxdb://` for version 1, `influxdb2://` for 2, `influxdb3://` for 3 |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust |
| Broker for agents | No |

| Version | Language | Default port |
|---|---|---|
| 1 | InfluxQL | 8086 |
| 2 | Flux | 8086 |
| 3 (Core, Enterprise) | SQL | 8181 |

## Connect

In your shell:

```bash
dbc influxdb://alice@localhost:8086/telemetry
dbc "influxdb2://localhost:8086/telemetry?org=acme"
dbc influxdb3://localhost:8181/telemetry
dbc "docker://my-influx/telemetry?version=2&org=acme"
```

- The path is the database, or the bucket for version 2. `?db=`, `?database=` and `?bucket=` also work.
- Version 2 needs `org`.
- Leave the password or API token out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/). `:TOKEN@` and `?token=` also work. A saved token belongs to this exact server, version, organization, database and TLS choice.
- For TLS add an `s`: `influxdbs://`, `influxdb2s://`, `influxdb3s://`. InfluxDB Cloud needs its port: `influxdb2s://us-east-1-1.aws.cloud2.influxdata.com:443/bucket?org=acme`.
- A container does not say which version it runs, so add `?version=2` or `3`.

| URL option | Meaning |
|---|---|
| `version` | `1`, `2` or `3`, on an `influxdb://` URL |
| `language=influxql` | InfluxQL on version 2 (it needs a [DBRP mapping](https://docs.influxdata.com/influxdb/v2/api-guide/influxdb/1x/dbrp/)) or 3 |
| `rp` | Retention policy, for InfluxQL |
| `epoch` | Timestamps as numbers instead of text: `ns`, `u`, `ms`, `s`, `m` or `h`, for InfluxQL |
| `tls`, `ssl` | `true` turns TLS on |
| `ca_cert` | PEM file of a certificate authority (CA) to trust as well |
| `verify_certs=false` | Do not check the certificate. Only for a test server |
| `max_rows` | Rows read from one result: 10,000 by default, `0` for no limit |
| `max_bytes` | Bytes read from one result: 64 MiB by default |
| `schema_window` | How far back Flux looks for measurements: `-30d` by default |

## Run queries

Version 1, InfluxQL:

```sql
SELECT mean(usage) FROM cpu WHERE time > now() - 1h GROUP BY time(5m), host
```

Version 2, Flux. A program may have several lines, and needs a `range()`:

```text
from(bucket: "telemetry") |> range(start: -1h) |> limit(n: 10)
```

Version 3, SQL:

```sql
SELECT * FROM cpu WHERE time >= now() - interval '1 hour' LIMIT 10
```

- In InfluxQL and SQL, a plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- When a result reaches `max_rows` or `max_bytes`, DBCrust drops the connection and says that the result was cut. InfluxQL sends rows in blocks of up to 5,000: at `max_bytes`, the block that was not complete is lost, so you can get far fewer rows than fit.
- Ctrl-C and `--timeout` drop the connection too. The server may finish the query on its own.
- Only version 3 has query plans.

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases, or buckets |
| `\c telemetry` | Switches to another one |
| `\dt` | Measurements, or tables in version 3 |
| `\d cpu` | Time, tags and fields, with types in versions 1 and 3 |

With Flux, a measurement with no data in the last 30 days does not appear. Set `schema_window=-1y` to look further back.

## Values

Every value is text, as the server wrote it. Timestamps are `2026-01-04T10:00:00Z` in versions 1 and 2. When InfluxDB sends no data, JSON has `"columns":[]`.

- **Version 1:** tags of a `GROUP BY` become columns. With several series, a `name` column says which is which.
- **Version 2:** tables with different columns are joined into one, with `NULL` where a table has no such column. Flux does not tell an empty string from a null.
- **Version 3:** an empty cell is `NULL`.

## Read-only

```bash
dbc influxdb://alice@localhost:8086/telemetry --read-only
```

DBCrust then sends only reads, and refuses the rest with exit code 4.

| Language | Accepted |
|---|---|
| InfluxQL | `SELECT`, `SHOW` and their `EXPLAIN`. `SELECT … INTO` is refused |
| SQL | The same, with `WITH … SELECT` and `DESCRIBE` |
| Flux | Queries that import only `array`, `date`, `dict`, `experimental`, `json`, `math`, `regexp`, `strings`, `timezone`, `types`, `universe`, `interpolate`, and `influxdata/influxdb` with its `schema` and `v1` packages. `to()`, a `from()` with another host, `option task` and other imports are refused |

:::caution
The server does not back this up. InfluxDB 1 runs a `DROP MEASUREMENT` sent as a read and only adds a warning; Flux has no read-only mode.
:::

The hard limit is the credential: a version 1 user with `GRANT READ ON telemetry TO reader`, or an API token that can only read.

## Agents

The broker does not accept InfluxDB (`unsupported_engine`): it cannot prove what the credential may do. An agent can use a session with `--read-only` and a read-only credential, but then it runs as you and can reach that credential. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- DBCrust does not write points and does not manage buckets, tokens or tasks.
- In the desktop app, a table preview fails on a Flux connection. Type Flux in the editor, or connect with `language=influxql`.
- In a list of InfluxQL statements, only the first result with rows is shown.
