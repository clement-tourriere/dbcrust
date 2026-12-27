---
title: Connection URLs
description: Every URL scheme DBCrust opens, its default port, and the rules all URLs share.
---

```text
SCHEME://[USER[:PASSWORD]@]HOST[:PORT][/DATABASE][?OPTION=VALUE&…]
```

```sh
dbc "postgres://alice@db.example.com/shop?sslmode=verify-full"
```

DBCrust asks for the password if it needs one. A password in the URL stays in your shell history, so leave it out or [save it](/dbcrust/user-guide/secret-storage/).

## Databases

Each page lists the options that go after `?`.

| Scheme | Default port | Engine |
|---|---|---|
| `postgres://`, `postgresql://` | 5432 | [PostgreSQL](/dbcrust/user-guide/postgresql/) |
| `mysql://` | 3306 | [MySQL and MariaDB](/dbcrust/user-guide/mysql/) |
| `sqlite://` | | [SQLite](/dbcrust/user-guide/sqlite/) |
| `clickhouse://` | 8123 | [ClickHouse](/dbcrust/user-guide/clickhouse/). Port 8443 uses TLS. |
| `mongodb://` | 27017 | [MongoDB](/dbcrust/user-guide/mongodb/) |
| `mongodb+srv://` | from DNS | MongoDB, for example Atlas |
| `elasticsearch://`, `elastic://`, `es://` | 9200 | [Elasticsearch](/dbcrust/user-guide/elasticsearch/) |
| `white-dragon://`, `whitedragon://`, `wd://` | 7700 | [White Dragon](/dbcrust/user-guide/white-dragon/) |
| `redis://`, `valkey://` | 6379 | [Redis and Valkey](/dbcrust/user-guide/redis/) |
| `rediss://`, `valkeys://` | 6379 | Redis and Valkey over TLS |
| `redis+unix://`, `unix://` | | Redis and Valkey through a Unix socket |
| `mssql://`, `sqlserver://` | 1433 | [SQL Server and Azure SQL](/dbcrust/user-guide/sqlserver/) |
| `mssql+tls://`, `sqlserver+tls://` | 1433 | The same, with TLS always on |
| `redshift://` | 5439 | [Amazon Redshift](/dbcrust/user-guide/redshift/). TLS is required by default. |
| `redshift+tls://` | 5439 | The same, and plain text is refused |
| `libsql://`, `turso://` | 443 | [libSQL and Turso](/dbcrust/user-guide/libsql/) over HTTPS |
| `libsql+http://` | 8080 | libSQL without TLS |
| `influxdb://` | 8086 | [InfluxDB 1](/dbcrust/user-guide/influxdb/), InfluxQL |
| `influxdb2://` | 8086 | InfluxDB 2, Flux |
| `influxdb3://` | 8181 | InfluxDB 3, SQL |
| `influxdbs://`, `influxdb2s://`, `influxdb3s://` | as above | InfluxDB over TLS |
| `influxdb+https://`, `influxdb2+https://`, `influxdb3+https://` | as above | Other spellings of the TLS ones |

### Engines you build yourself

These need [a build from source](/dbcrust/user-guide/development/#build-features).

| Scheme | Engine |
|---|---|
| `duckdb://` | [DuckDB and DuckLake](/dbcrust/user-guide/duckdb/) |
| `oracle://` | [Oracle Database](/dbcrust/user-guide/oracle/), port 1521 |
| `oracle+tcps://` | Oracle Database over TLS, port 2484 |
| `s3://` | [Amazon S3](/dbcrust/user-guide/s3/) |
| `r2://` | Cloudflare R2: `r2://ACCOUNT/BUCKET` |
| `minio://` | MinIO: `minio://HOST:9000/BUCKET` |
| `dynamodb://`, `ddb://` | [Amazon DynamoDB](/dbcrust/user-guide/dynamodb/) |
| `dynamodb+http://` | DynamoDB without TLS, for a local server |
| `cloudwatch://`, `cwlogs://` | [Amazon CloudWatch Logs](/dbcrust/user-guide/cloudwatch-logs/) |
| `cloudwatch+http://` | CloudWatch Logs without TLS, for a local server |

## Files

A path needs no scheme. DBCrust looks at the end of the name:

| Name ends in | Opened as |
|---|---|
| `.parquet`, `.parq` | Parquet |
| `.csv`, `.tsv`, `.tab` | CSV |
| `.json`, `.jsonl`, `.ndjson` | JSON |
| `.db`, `.db3`, `.sqlite`, `.sqlite3` | SQLite |
| `.duckdb`, `.ddb` | DuckDB |

`.gz` after a Parquet, CSV or JSON name works too.

For any other name, write the scheme: `parquet://`, `csv://`, `json://`, `ndjson://` or `sqlite://`. An absolute path then has three slashes, as in `csv:///srv/data/report.txt`. A relative SQLite path starts with a dot: `sqlite://./archive`. `sqlite:////srv/data/archive`, with four slashes, is always absolute. With [three slashes](/dbcrust/user-guide/sqlite/#connect), DBCrust also looks in the current directory. Options and patterns such as `*.parquet` are in [Parquet, CSV and JSON files](/dbcrust/user-guide/file-formats/).

## Shortcuts to a connection

| URL | What it opens |
|---|---|
| `session://shop` | A [saved session](/dbcrust/guides/sessions/). `session://` alone shows a list. |
| `recent://` | A list of your recent connections |
| `file://` | A list of the data files in this directory |
| `docker://my-postgres/shop` | A database in [a container](/dbcrust/advanced/docker-integration/). `docker://` alone shows a list. |
| `vault://ROLE@MOUNT/DATABASE` | A database with a user from [HashiCorp Vault](/dbcrust/advanced/vault-integration/) |

The lists need a terminal. With `--no-input`, or in a script, name what you want.

## Rules

- **Case** does not matter in a scheme: `SQLite://` is `sqlite://`.
- **Quote the URL** when it contains `?`, `&`, `*` or `\`. Your shell gives these characters another meaning.
- **Encode special characters** in a user, a password or a path: `@` is `%40`, `/` is `%2F`, `?` is `%3F`, `#` is `%23`, `%` is `%25` and `\` is `%5C`.
- **Without a scheme**, a name that looks like a data file is a file: if it does not exist, DBCrust says so (exit code 3). A path to anything else, such as `./notes.txt`, is an error too. Any other name is a PostgreSQL address: `dbc localhost/shop` is `postgres://localhost/shop`. If that server cannot be found, the error adds that no such file exists.
- **A saved password** belongs to one engine, address, user and database. The TLS mode must match too, when both the URL and the saved entry name one.
