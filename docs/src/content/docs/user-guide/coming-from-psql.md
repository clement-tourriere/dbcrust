---
title: Coming from psql, mysql or redis-cli
description: What works the same in DBCrust, and what does not.
---

Start DBCrust with a URL instead of `-h`, `-p`, `-U` and `-d`.

```sh
dbc postgres://alice@db.example.com:5432/shop
```

## The same as psql

- `\l`, `\c`, `\dt`, `\d table`, `\du`, `\x` and `\q`
- `-c`
- Passwords from `~/.pgpass`, when you have not saved one in DBCrust
- SQL goes to the server as you type it, apart from the limit below

## Different from psql

| In psql | In DBCrust |
|---|---|
| `;` ends a statement | Enter runs it. Alt+Enter adds a line. |
| `\e` opens the editor | `\ed`. Here `\e` turns EXPLAIN mode on. |
| `\i file` runs the file | `\i file` loads it, then Enter runs it. `-f` runs it at once. |
| `\w file` saves the last query | `\w file` saves a script from `\ed` or `\i`. Do it before you run the script. |
| `\?` lists the commands | `\h` |
| `\dt pattern` filters | `\dt` lists every table |
| `\di` lists the indexes | `\d table` shows those of one table, `SELECT * FROM pg_indexes` shows all |
| `\copy` to a file | `dbc URL -o csv -c "SELECT …" > file.csv` |
| `-A -t` for scripts | `-o csv`, `-o json` or `-o jsonl` |
| `\timing`, `\watch`, `\set`, `\gset`, `\df`, `\dn`, `\dv`, `\!` | Not available. Query `pg_catalog`, or use your shell. |
| `PGHOST`, `PGPORT` and `PGDATABASE` choose the server | Not used: give a URL. `PGUSER` and `PGPASSWORD` work. |
| Exit code 2 for a failed connection | 3 |
| A script continues after an error | It stops at the first one |

Two defaults may surprise you:

- A plain `SELECT` without a limit receives [`LIMIT 100`](/dbcrust/guides/scripts/#get-all-the-rows). Write your own, or set `default_limit` to `0`.
- A statement stops after 30 seconds. Use `--timeout 0` for a long one.

## From mysql

```sh
dbc mysql://alice@db.example.com:3306/shop
```

`USE`, `SHOW TABLES`, `SHOW CREATE TABLE` and `DESCRIBE` work. The password can come from `~/.my.cnf`.

`\G` is not available. Type `\x` once, and every result is shown with one value per line.

## From redis-cli

```sh
dbc redis://localhost:6379/0
```

Type commands as you do now, for example `HGETALL user:1`. `SUBSCRIBE`, `MONITOR`, `MULTI` and a few others are refused, because they would take over the connection DBCrust also uses for completion. The [Redis page](/dbcrust/user-guide/redis/) has the details.

## Your saved passwords

DBCrust reads `.pgpass` and `.my.cnf` and never changes them. A password you type is saved in [its own store](/dbcrust/user-guide/secret-storage/) instead.

Next: [use the prompt](/dbcrust/user-guide/basic-usage/), or [run scripts](/dbcrust/guides/scripts/).
