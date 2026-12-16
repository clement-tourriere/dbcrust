---
title: Run scripts and read output
description: Run DBCrust without the prompt, choose an output format and handle failures.
---

`-c` runs a query and exits.

```sh
dbc ./shop.db -o json -c "SELECT id, total FROM orders"
```

```json
{"columns":["id","total"],"rows":[["1","49.9"],["2","12.5"],["3","8.25"]],"row_count":3,"truncated":false}
```

## Give it something to run

| Form | What runs |
|---|---|
| `-c "SQL"` | One or more statements, or a command such as `'\dt'`. Repeat it as you need. |
| `-f report.sql` | A file of SQL. Repeat it, or mix it with `-c`. |
| `echo "SELECT 1" \| dbc URL` | SQL from standard input |

Put `\` commands in single quotes so the shell leaves them alone.

Everything in one run uses one connection, in the order you wrote it. `-c BEGIN -c "INSERT …" -c COMMIT` is one transaction, except on ClickHouse and the other engines that work over HTTP: they keep nothing between two statements.

The run stops at the first failure.

## Choose a format

Use `-o`, or set `DBCRUST_FORMAT` for every run.

| Format | For |
|---|---|
| `table` | People (the default) |
| `expanded` | People, one value per line |
| `json` | Programs: one object per statement |
| `jsonl` | Programs: one object per row |
| `csv` | Spreadsheets, with a header line |

```sh
dbc ./shop.db -o jsonl -c "SELECT id, total FROM orders"
```

```json
{"id":"1","total":"49.9"}
{"id":"2","total":"12.5"}
{"id":"3","total":"8.25"}
```

In these three program formats:

- Every value is a string, numbers included. A SQL NULL is `null` in JSON. In CSV it is the engine's own text for NULL, often an empty cell.
- Values are complete. Nothing is shortened as it is in a table.
- Only results go to standard output. Messages and errors go to standard error.
- An empty result still has its columns. A statement with no result, such as `CREATE TABLE`, prints nothing. [A few engines differ](/dbcrust/reference/stability/#exceptions-by-engine): SQL Server, for example, prints a `Rows affected` row.

The exact rules, per type and per engine, are in [Stability](/dbcrust/reference/stability/#machine-readable-output).

## Get all the rows

A plain `SELECT` without a limit receives `LIMIT 100`. A query that starts with `WITH`, contains `count(` or already has the word `limit` is sent as you wrote it.

Use `--max-rows` to choose the number yourself. It then holds for every query, and `truncated` is `true` when rows were left out. Only a `LIMIT` at the end of the query wins over it, not one inside a subquery or a `WITH`.

```sh
dbc ./shop.db -o json --max-rows 2 -c "SELECT id, total FROM orders"
```

```json
{"columns":["id","total"],"rows":[["1","49.9"],["2","12.5"]],"row_count":2,"truncated":true}
```

`--max-rows 0` removes the limit. `--max-rows` bounds what is printed: the database may still read more to answer. `jsonl` ends a shortened result with `{"_truncated":true,"_row_count":2}`, and `csv` warns on standard error. Some engines have [a ceiling of their own](/dbcrust/reference/stability/#results-limits-and-errors).

A statement also stops after 30 seconds. Use `--timeout 300` for a longer one and `--timeout 0` for no limit.

## Handle failures

With `json` or `jsonl`, an error is one line on standard error:

```json
{"error":{"code":"query_error","message":"Error executing query: SQLx error: error returned from database: (code: 1) no such column: nope"}}
```

| Exit code | Meaning |
|---|---|
| 0 | Success |
| 1 | A statement, a command or a file failed |
| 2 | The command line is wrong |
| 3 | No connection |
| 4 | Refused by `--read-only` |
| 124 | The statement ran longer than the timeout |

Ctrl-C ends the process with a signal, which a shell shows as 130. The error codes are listed in [Stability](/dbcrust/reference/stability/#exit-codes-and-error-codes).

## Run with nobody watching

- Add `--no-input`. DBCrust then fails instead of asking for a password or a choice. This is already so when standard input is not a terminal.
- Save the password first, or let a command provide it. See [Passwords and secret storage](/dbcrust/user-guide/secret-storage/).
- Add `--read-only` if the script only reads. It is a check in DBCrust, not a permission: [what it can and cannot stop](/dbcrust/ai-agents/quickstart/#read-only-limits).

In GitHub Actions:

```yaml
- name: Count the orders
  run: |
    curl -fsSL https://clement-tourriere.github.io/dbcrust/install.sh | DBCRUST_VERSION=v1.0.0 sh
    ~/.local/bin/dbc "$DATABASE_URL" --no-input --read-only -o csv -c "SELECT count(*) FROM orders"
  env:
    DATABASE_URL: ${{ secrets.DATABASE_URL }}
```

Every flag is in the [command line reference](/dbcrust/reference/cli/).
