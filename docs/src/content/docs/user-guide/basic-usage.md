---
title: Use the prompt
description: Type SQL, complete names, look around a database, edit scripts and change how results are shown.
---

Open a database without `-c` and DBCrust shows a prompt.

```sh
dbc ./shop.db
```

```text
Server: SQLite 3.46.0
Version: 1.0.0
✓ Successfully connected to database
Connected! Type \h for help or \q to quit.
unknown@shop=>
```

The prompt shows the user and the database. A SQLite file has no users, so it says `unknown`.

Lines that start with `\` are DBCrust commands. Everything else goes to the database.

## Run SQL

Type a statement and press Enter. It runs with or without a final `;`.

```text
unknown@shop=> SELECT id, total FROM orders
id | total
---+------
 1 |  49.9
 2 |  12.5
 3 |  8.25
(3 rows)
```

- For a statement on several lines, press Alt+Enter to add a line. Enter adds a line by itself only inside an open quote, a comment or a `$$` body.
- Pasted text stays in the prompt, with its line breaks, until you press Enter.
- Several statements on one line, separated by `;`, run one after another.
- Ctrl+C cancels the line you are typing, or the statement that is running.

:::note
DBCrust adds `LIMIT 100` to [a plain `SELECT`](/dbcrust/guides/scripts/#get-all-the-rows) that has no limit. Write your own `LIMIT` to see more, or change the number with `\config set default_limit 500`. `0` turns it off. Statements that write, and those that create or drop something, are never changed.
:::

A statement stops after `query_timeout_seconds` (30 by default). Change it with `--timeout` or in the [configuration](/dbcrust/reference/configuration-reference/). `--timeout 0` turns it off.

## Look around

| Type | To see |
|---|---|
| `\l` | Databases |
| `\c name` | Another database on the same server |
| `\dt` | Tables |
| `\d orders` | Columns, indexes and constraints of one table |
| `\ddl orders` | The table as `CREATE TABLE` text; without a name, every table |
| `\di` | Indexes, on MySQL, SQLite and SQL Server |
| `\du` | Users |
| `\sv` | A full-screen schema browser |
| `\h` | Every command |

An engine without users or databases says so. The [command list](/dbcrust/reference/backslash-commands/) has every command and its options.

## Complete names

Press Tab. DBCrust completes keywords, tables, columns, aliases, commands, saved queries and sessions. It reads the whole line, so columns are offered even when `FROM` comes after the cursor. In files, it also completes the fields of nested values.

Shift+Tab goes back through the list. `\a` turns completion off and on.

## Edit and run a file

| Type | What happens |
|---|---|
| `\ed` | Opens your editor, with the script you have not run yet if there is one. Save and close it, then press Enter to run the script. |
| `\i report.sql` | Loads the file. Press Enter to run it, or `\ed` to change it first. |
| `\w report.sql` | Saves the script you edited or loaded. Do it before you run the script: running clears it. A query typed at the prompt is not saved. |

The editor is `$EDITOR`. Without it, DBCrust uses `vim`, then `nano`, or Notepad on Windows. An editor with a window must wait until you close the file, for example `export EDITOR="code --wait"`.

To run a file without the prompt, use [`-f`](/dbcrust/guides/scripts/).

## Match with a regular expression

The PostgreSQL operators `~`, `~*`, `!~` and `!~*` work on other engines too.

```text
unknown@shop=> SELECT * FROM customers WHERE name ~* '^a'
id | name | email
---+------+----------------
 1 | Ada  | ada@example.com
(1 row)
```

`*` ignores case and `!` negates. DBCrust rewrites the operator only where the engine needs it:

| Engine | What runs | Limit |
|---|---|---|
| PostgreSQL, files | Unchanged | |
| MySQL, MariaDB | `REGEXP` | For `~`, case follows the column's collation |
| SQLite | `REGEXP` | Rust regex syntax |
| ClickHouse | `match()` | RE2 syntax |
| MongoDB | `$regex` | In a SQL `SELECT` |
| Elasticsearch | `RLIKE` | Lucene syntax; `~*` and `!~*` are refused |

A query DBCrust cannot parse is sent as you typed it.

## Keys

| Key | What it does |
|---|---|
| Enter | Run the statement |
| Alt+Enter | Add a line |
| Tab, Shift+Tab | Next and previous completion |
| Up, Down | Earlier and later statements |
| Ctrl+R | Search the history |
| Ctrl+A, Ctrl+E | Start and end of the line |
| Ctrl+U, Ctrl+K | Delete to the start, delete to the end |
| Ctrl+W | Delete the word before the cursor |
| Ctrl+L | Clear the screen |
| Ctrl+C | Cancel the line or the running statement |
| Ctrl+D | Quit, like `\q` |

Each connection has its own history. `\hc` clears it. The oldest history files are removed after 90 days without use, or when there are more than 50 (`[history]` in the configuration).

## Change the prompt

`\config` opens a menu of settings. `\config set KEY VALUE` changes one. `\serverinfo` hides the server lines at the start, and `\banner` adds a banner. `\setmulti` changes the mark in front of continued lines, from the next start.

Next: [read results and query plans](/dbcrust/user-guide/advanced-features/), or [save a query](/dbcrust/guides/saved-queries/).
