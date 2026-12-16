---
title: DuckDB and DuckLake
description: Open DuckDB files with the DuckDB engine inside DBCrust, and attach DuckLake catalogs. Needs a source build.
---

With this engine DBCrust contains DuckDB itself, so you can open its database files without installing anything else.

| | |
|---|---|
| URL | `duckdb://`, or the path of a `.duckdb` or `.ddb` file |
| In the release binaries | No |
| Desktop app | Only if you build it with this feature |
| Read-only | Enforced by the DuckDB engine |
| Broker for agents | Yes, for a local file, read-only |

:::note
DuckDB is not in the release binaries or the Python package. [Build DBCrust from source](/dbcrust/user-guide/development/#build-features) with a C++17 compiler. The first build takes several minutes and adds about 20 MB:

```bash
cargo install --path . --locked --features duckdb
```
:::

## Connect

In your shell:

```bash
dbc ./shop.duckdb
dbc duckdb:///srv/data/shop.duckdb
dbc duckdb://:memory:
```

A file that does not exist is created, except with `--read-only`. DuckDB lets one process write to a file at a time: close the other one, or open the file read-only in both.

| URL option | Default | Meaning |
|---|---|---|
| `access_mode` | `automatic` | `read_only` opens the file read-only. `read_only=true` does the same |
| `memory_limit` | 80 % of memory | For example `2GB` |
| `threads` | All cores | A number |
| `max_rows` | 100,000 | Rows read from one result; `0` for no limit |
| `extensions` | None | Extensions to load, for example `httpfs,spatial` |
| `install_extensions` | `false` | `true` allows DuckDB to download extensions. Nothing is downloaded without it |
| `allowed_directories` | None | Directories that a read-only session may use |
| `ducklake`, `data_path`, `alias` | | Attach a [DuckLake](#ducklake) catalog |

## Run queries

```sql
SELECT * FROM 'sales/*.parquet' LIMIT 10;
SELECT * FROM read_csv('customers.csv', header = true);
```

- DuckDB reads Parquet, CSV and JSON files by name, without a download.
- The session lasts until you leave, so `SET`, `USE`, temporary tables and transactions last too.
- A plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- Ctrl-C and `--timeout` interrupt the statement. The session continues.
- `EXPLAIN` and `\e` show the plan as text. `EXPLAIN ANALYZE` runs the statement and adds times.

### DuckLake

[DuckLake](https://ducklake.select) keeps its catalog in a database and its data in Parquet files. It is an extension of DuckDB, so allow the download the first time:

```bash
dbc 'duckdb://:memory:?ducklake=sqlite:/srv/lake/meta.sqlite&data_path=/srv/lake/data/&install_extensions=true'
```

- The extension is downloaded over HTTPS into `~/.duckdb/extensions/`, once per DuckDB version. For a machine without internet access, copy that directory from another one.
- The catalog can be a DuckDB file, SQLite or PostgreSQL: `ducklake=postgres:dbname=lake%20host=db.example.com`. A password in that text is refused. Use `PGPASSWORD` or `~/.pgpass`.
- The catalog is attached as `lake`; `alias=sales` gives another name. Add `read_only=true` to attach it read-only.
- Data on S3 also needs `extensions=httpfs`. Give its credentials with `CREATE TEMPORARY SECRET`. DuckDB stores persistent secrets unencrypted.
- `SELECT * FROM events AT (VERSION => 3)` reads an older version of a table.

## Browse

| Command | Shows |
|---|---|
| `\l` | Attached databases |
| `\c lake` | Switches to another one |
| `\dt` | Tables and views of the current schema |
| `\d orders` | Columns, keys, indexes, checks and the tables that refer to this one |

## Values

| Type | You get |
|---|---|
| `DECIMAL`, `HUGEINT` | Every digit |
| `TIMESTAMP`, `DATE`, `TIME` | `2026-01-02 03:04:05.123456`, without trailing zeros |
| `TIMESTAMP WITH TIME ZONE` | In UTC: `2026-01-02 01:04:05+00` |
| `INTERVAL` | `1 year 2 months 3 days 04:05:06.5` |
| `BLOB` | Printable characters as they are, the rest as `\xAA` |
| `LIST`, `ARRAY`, `STRUCT`, `MAP`, `UNION` | JSON text |
| `NULL` | `null` in JSON, `NULL` in tables and CSV |

A command such as `CREATE` or `SET` prints one `Status` row.

A `UHUGEINT` above 2^127 − 1 prints as a negative number, and a 39-digit `HUGEINT` cannot be read. Cast them to `VARCHAR`.

## Read-only

```bash
dbc ./shop.duckdb --read-only
```

DuckDB itself then refuses to:

- change the database file;
- read or write any other file or URL, attach a database, or export;
- install or load an extension;
- change these settings.

DBCrust also refuses a statement that is not a read before it is sent, with exit code 4. Temporary tables would live in memory, but the same check refuses them.

To let a read-only session read data files, name their directory:

```bash
dbc 'duckdb:///srv/data/shop.duckdb?allowed_directories=/srv/landing' --read-only
```

DuckDB also allows writing there, so do not name a directory you want to protect. An in-memory database and a DuckLake catalog cannot be opened with `--read-only`.

## Agents

A local file can be enrolled in the [broker](/dbcrust/user-guide/agent-connections/), if the broker is also built with this feature:

```bash
dbcrust broker enroll shop duckdb:///srv/data/shop.duckdb
```

The alias is always read-only and takes no options. It belongs to the real path of the file: if a link later leads elsewhere, the broker asks you to enroll again.

## Limits

- Not for 32-bit systems. Windows and musl builds are untested.
- Encrypted DuckDB files are not supported.
