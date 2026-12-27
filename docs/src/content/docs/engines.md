---
title: Databases and files
description: What each engine supports in DBCrust, and where to read more.
---

DBCrust connects to all of these with the same commands. Open a page for its URL, its options and what is special about it.

| Engine | Release binaries | Read-only | Broker | URL |
|---|---|---|---|---|
| [PostgreSQL](/dbcrust/user-guide/postgresql/) | Yes | Server | Yes | `postgres://` |
| [MySQL and MariaDB](/dbcrust/user-guide/mysql/) | Yes | Server | Yes | `mysql://` |
| [SQLite](/dbcrust/user-guide/sqlite/) | Yes | Engine | Yes | `sqlite://` |
| [ClickHouse](/dbcrust/user-guide/clickhouse/) | Yes | Server | Yes | `clickhouse://` |
| [Parquet, CSV and JSON files](/dbcrust/user-guide/file-formats/) | Yes | Text check | No | a file path |
| [Redis and Valkey](/dbcrust/user-guide/redis/) | Yes | Text check | No | `redis://` |
| [MongoDB](/dbcrust/user-guide/mongodb/) | Yes | Text check | No | `mongodb://` |
| [Elasticsearch](/dbcrust/user-guide/elasticsearch/) | Yes | No write exists | No | `elasticsearch://` |
| [SQL Server and Azure SQL](/dbcrust/user-guide/sqlserver/) | Yes | Text check | No | `mssql://` |
| [Amazon Redshift](/dbcrust/user-guide/redshift/) | Yes | Text check | No | `redshift://` |
| [libSQL and Turso](/dbcrust/user-guide/libsql/) | Yes | Text check | No | `libsql://` |
| [InfluxDB](/dbcrust/user-guide/influxdb/) | Yes | Text check | No | `influxdb://` |
| [White Dragon](/dbcrust/user-guide/white-dragon/) | Yes | No write exists | No | `white-dragon://` |
| [DuckDB and DuckLake](/dbcrust/user-guide/duckdb/) | Source build | Engine | Local files | `duckdb://` |
| [Oracle Database](/dbcrust/user-guide/oracle/) | Source build | Text check | No | `oracle://` |
| [Amazon S3, R2 and MinIO](/dbcrust/user-guide/s3/) | Source build | No write exists | No | `s3://` |
| [Amazon DynamoDB](/dbcrust/user-guide/dynamodb/) | Source build | No write exists | No | `dynamodb://` |
| [Amazon CloudWatch Logs](/dbcrust/user-guide/cloudwatch-logs/) | Source build | No write exists | No | `cloudwatch://` |

The desktop app and the Python package contain the engines marked **Yes** in the second column. For the others, [build DBCrust from source](/dbcrust/user-guide/development/#build-features). The MySQL connector also speaks to MariaDB, but is only tested with MySQL.

## What the columns mean

**Broker:** a database owner can [give an AI agent an alias](/dbcrust/user-guide/agent-connections/) for it.

**Read-only** says who refuses a write when you use `--read-only`:

- **Server** or **Engine:** with `--read-only`, the database itself refuses writes. DBCrust checks the statement as well.
- **Text check:** DBCrust reads each statement and refuses what is not a read. The database would still accept a write that the check missed, so use an account that can only read.
- **No write exists:** DBCrust has no command that writes to this engine.

[Read-only limits](/dbcrust/ai-agents/quickstart/#read-only-limits) says what `--read-only` can and cannot do.

## Every URL

[URL schemes](/dbcrust/reference/url-schemes/) lists the other spellings, the default ports, and `docker://`, `session://`, `recent://` and `vault://`.
