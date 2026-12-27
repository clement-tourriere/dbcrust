---
title: Build from source
description: Build DBCrust yourself, to add DuckDB, Oracle or an AWS service or to leave engines out.
---

Build from source to get DuckDB, Oracle, S3, DynamoDB or CloudWatch Logs, which are not in the release programs, or a smaller program. For anything else, [the installer](/dbcrust/installation/) is faster.

You need [Rust](https://rustup.rs/) 1.94 or later, and a C compiler.

```sh
git clone https://github.com/clement-tourriere/dbcrust.git
cd dbcrust
cargo install --path . --locked
```

This installs `dbcrust` and `dbc` into `~/.cargo/bin`, with the engines of the released program. If you also used the installer, `which dbc` shows which of the two your shell runs.

## Build features

Choose what goes in with Cargo features:

```sh
# the released engines, and DuckDB
cargo install --path . --locked --features duckdb

# the released engines, and Oracle
cargo install --path . --locked --features oracle

# the released engines, and S3, DynamoDB and CloudWatch Logs
cargo install --path . --locked --features aws

# PostgreSQL, MySQL and SQLite only
cargo install --path . --locked --no-default-features --features standard

# your own choice
cargo install --path . --locked --no-default-features --features sqlite,clickhouse,docker
```

### Engines to add

| Feature | Adds | Needs |
|---|---|---|
| `duckdb` | [DuckDB and DuckLake](/dbcrust/user-guide/duckdb/) | A C++17 compiler. The first build takes several minutes more, and the program grows by about 20 MB. |
| `oracle` | [Oracle Database](/dbcrust/user-guide/oracle/) | A 64-bit machine. No Oracle software. |
| `s3` | [Amazon S3, R2 and MinIO](/dbcrust/user-guide/s3/) | Rust 1.94.1 or later |
| `dynamodb` | [Amazon DynamoDB](/dbcrust/user-guide/dynamodb/) | Rust 1.94.1 or later |
| `cloudwatch` | [Amazon CloudWatch Logs](/dbcrust/user-guide/cloudwatch-logs/) | Rust 1.94.1 or later |
| `aws` | The three above | Rust 1.94.1 or later |

### What the default build contains

`bundled`, the default, turns on everything in this table. `standard` turns on only `postgres`, `mysql` and `sqlite`.

| Feature | Adds |
|---|---|
| `postgres`, `mysql`, `sqlite`, `clickhouse`, `mongodb`, `elasticsearch`, `redis`, `redshift`, `libsql`, `influxdb`, `white-dragon` | The engine of that name |
| `mssql` | SQL Server and Azure SQL |
| `files` | Parquet, CSV and JSON files. The largest part: leave it out first to get a smaller program. |
| `docker` | `docker://` and `\docker` |
| `ai` | `??`, `???` and `\ai`, and the AI functions of the Python package |
| `explain-tui` | The full-screen plan viewer (`\ev`) and schema browser (`\sv`) |
| `clipboard` | `\ecopy` |

### When an engine is missing

Saved sessions and recent connections of an engine you left out stay in their files. Opening one fails with a message that names the feature to add.

## Build the agent client

`dbcrust-agent` is a separate program:

```sh
cargo install --path crates/agent --locked
```

## Build the Python package

You need Python 3.10 or later and [maturin](https://www.maturin.rs/). In an active virtual environment, at the root of the repository:

```sh
maturin develop --release
```

## Build the desktop app

See [Desktop app](/dbcrust/user-guide/gui/#build-from-source).

## Work on DBCrust

[CONTRIBUTING.md](https://github.com/clement-tourriere/dbcrust/blob/main/CONTRIBUTING.md) covers the tests, the build cache, the layout of the code, new connectors, dependency updates and releases.
