---
title: Parquet, CSV and JSON files
description: Query data files with SQL, one file or many at a time, without importing them.
---

Give DBCrust a data file and query it as a table. Nothing is imported. The SQL engine is [Apache DataFusion](https://datafusion.apache.org/user-guide/sql/index.html), built into DBCrust.

| | |
|---|---|
| URL | The path of a file, or `parquet://`, `csv://`, `json://` (also `ndjson://`) |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc ./users.csv
dbc ./events.parquet -c "SELECT count(*) FROM events"
dbc 'csv:///data/export.csv?delimiter=;&header=false'
dbc file://                       # choose a file of the current directory
```

| Format | Extensions |
|---|---|
| Parquet | `.parquet`, `.parq` |
| CSV | `.csv`; `.tsv` and `.tab` are read as tab-separated |
| JSON | `.json`, `.jsonl`, `.ndjson`: one document, an array of records, or one record per line |

The same files ending in `.gz` work too, Parquet included. DBCrust unpacks them into temporary files when it connects, so you need that much free disk space. They are removed at the end of the session. `.bz2`, `.xz` and `.zst` are not supported.

| CSV option | Default | Meaning |
|---|---|---|
| `header` | `true` | The first line holds the column names |
| `delimiter` | `,` | One character, or `\t` for a tab |

Options need the URL form, `csv:///absolute/path?…`. Quote the URL, because `&`, `;` and `?` mean something to your shell.

### Many files as one table

A pattern reads exactly the files it matches. Quote it, so that your shell does not expand it:

```bash
dbc './logs/app-*.csv'
dbc 'parquet:///warehouse/events/**/*.parquet'
```

- `*` and `?` match inside one name, `**` matches any number of directories, and `[a-z]` or `[!0-9]` match one character. In a URL, write `?` as `%3F`.
- Matching is case-sensitive. Hidden files need a dot in the pattern. `**` skips hidden directories and does not follow links to directories.
- A path that exists is always taken as it is, so `data[1].csv` works.
- Only files of the same format are read. A pattern that matches none is an error.
- The list of files is made when you connect. Reconnect to see new files.

The files must fit together:

- **CSV:** the same column names in the same order. Types are widened: whole numbers and decimals become decimals, any other mix becomes text. Empty files are ignored.
- **Parquet:** merged by column name. A column missing from a file is null there. Two types for one column is an error.
- **JSON:** merged by field name. An empty file is zero rows.

The error names the first file that does not fit.

## Run queries

The table has the name of the file: `users.csv` is `users`. Dots, dashes and spaces become `_`, and a name that starts with a digit gets `_` in front: `my-file.csv` is `my_file`, `users.csv.gz` is `users_csv` and `2024.csv` is `_2024`. `\dt` shows the name. With a pattern it has the name of the directory before the first wildcard: `./logs/app-*.csv` is `logs`.

```sql
SELECT date, count(*) AS errors FROM logs WHERE level = 'ERROR' GROUP BY date ORDER BY date;
```

```text
date       | errors
-----------+-------
2026-01-04 |      1
2026-01-05 |      1
(2 rows)
```

Joins, window functions and `WITH` work. A connection starts with one table. To join a second file, add it as an external table:

```sql
CREATE EXTERNAL TABLE orders STORED AS CSV LOCATION 'orders.csv' OPTIONS ('format.has_header' 'true');
SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id ORDER BY o.total DESC;
```

```text
name  | total
------+------
Ada   |  49.9
Grace |  12.5
(2 rows)
```

That table lasts until you disconnect, and its path is relative to the directory where you started DBCrust. `FROM 'orders.csv'` does not work.

### Nested fields

Write the path of a nested field with dots. Tab completes it, level by level.

```sql
SELECT id, customer.name AS customer, customer.address.city AS city FROM events;
```

```text
id | customer | city
---+----------+------
 1 | Ada      | Paris
 2 | Grace    | Oslo
(2 rows)
```

`SELECT id, unnest(tags) AS tag FROM events` gives one row per element of a list. That is the only list operation: `tags[1]` and the `array_…` functions that read a list are not available.

### Limits on a query

These defaults keep a query on a large file from taking over your machine. Set one for a single connection in the URL, or for all with the environment variable.

| URL option | Environment variable | Default |
|---|---|---|
| `datafusion_memory_limit_bytes` | `DBCRUST_DATAFUSION_MEMORY_LIMIT_BYTES` | 536870912 (512 MiB) |
| `datafusion_target_partitions` | `DBCRUST_DATAFUSION_TARGET_PARTITIONS` | 2, or 1 on a single CPU |
| `datafusion_batch_size` | `DBCRUST_DATAFUSION_BATCH_SIZE` | 256 rows |
| `datafusion_max_query_seconds` | `DBCRUST_DATAFUSION_MAX_QUERY_SECONDS` | 60 |
| `datafusion_max_result_rows` | `DBCRUST_DATAFUSION_MAX_RESULT_ROWS` | 10000 |
| `datafusion_max_cell_chars` | `DBCRUST_DATAFUSION_MAX_CELL_CHARS` | 2048, in tables |
| `datafusion_max_output_bytes` | `DBCRUST_DATAFUSION_MAX_OUTPUT_BYTES` | 16777216 (16 MiB) |

```bash
dbc 'parquet:///data/events.parquet?datafusion_max_result_rows=50000'
```

A plain `SELECT` without `LIMIT` is also held to [the automatic limit](/dbcrust/guides/scripts/#get-all-the-rows), 100 rows. A result cut by one of these limits says so, and `truncated` is `true` in JSON.

## Browse

| Command | Shows |
|---|---|
| `\dt` | The table, and those you added |
| `\d events` | Columns and types, then the fields inside nested columns |

## Values

A nested value or a list prints as DataFusion text, not JSON: `{name: Ada, address: {city: Paris}}`, `[new, eu]`. Select the fields you need by path when a program reads the result.

`COPY` prints one row: the number of rows it wrote.

## Read-only

```bash
dbc ./users.csv --read-only
```

DBCrust then refuses every statement that is not a read, with exit code 4. Without it, a query cannot change the file you opened, but `COPY (SELECT …) TO 'out.csv'` writes a new file.

## Agents

The broker does not accept files. An agent can query them directly with `--read-only`, because there is no password to protect: see [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- A `.json` file that is not one record per line is read once and converted when you connect.
- Parquet reads only the columns and row groups a query needs. CSV and JSON are read whole for every query, so convert a large CSV file to Parquet if you query it often.
- `\l` shows only `datafusion`, and `\du` is an error: a file has no databases and no users.
