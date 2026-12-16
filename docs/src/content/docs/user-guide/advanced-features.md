---
title: Read results and query plans
description: Expanded rows, column selection, the pager, JSON and vectors, and the plan of a query.
---

These commands change what the prompt shows. They do not change the output of `-o json`, `-o jsonl` or `-o csv`, which is always complete.

## See one value per line

`\x` turns the expanded display on. Type it again to turn it off.

```text
+----------+------+
| Record 1 |      |
+----------+------+
| id       | 1    |
+----------+------+
| total    | 49.9 |
+----------+------+
```

Set `expanded_display_default` to start that way.

## Choose columns

When a result has more than 10 columns, DBCrust asks which ones to show. Move with the arrows, select with Space, confirm with Enter. Ctrl+C cancels.

```text
📊 Displaying 1 of 5 columns: id
💡 Use \clrcs to clear column selections or \resetview to reset all view settings
```

Your choice is remembered for results with the same columns, until you quit.

| Type | What it does |
|---|---|
| `\cs` | Always ask, whatever the number of columns; again to stop |
| `\csthreshold 20` | Ask from a larger number of columns (kept in the configuration) |
| `\clrcs` | Forget the choices |
| `\resetview` | Turn off `\x`, `\e` and the chosen columns, for the next starts too |

`column_selection_default_all` starts the list with every column selected.

## Page through long results

A result longer than the screen opens in the pager. `\pager` turns it off and on. `pager_command` chooses the program and `pager_threshold_lines` the number of lines that starts it. The pager never runs with `-c`, `-f` or a pipe.

## JSON, arrays and vectors

Long nested values are shortened in tables. `\cd` chooses how:

| Type | A nested value is shown |
|---|---|
| `\cd full` | Complete |
| `\cd truncated` | Its first elements (the default) |
| `\cd summary` | Its size and shape |
| `\cd viz` | As a small drawing |

`\cdj` indents JSON. For pgvector values use `\vd` with the same four modes, `\vs` to add statistics and `\vdc` to see the current settings. Lengths and widths are under `[complex_display]` and `[vector_display]` in the [configuration](/dbcrust/reference/configuration-reference/).

## Query plans

Ask for the plan of one query with `\er`:

```text
unknown@shop=> \er SELECT * FROM orders WHERE id = 1
id | parent | notused | detail
---+--------+---------+--------------------------------------------------
 2 |      0 |       0 | SEARCH orders USING INTEGER PRIMARY KEY (rowid=?)
(1 row)
```

| Type | What it does |
|---|---|
| `\er SELECT …` | The plan as the server writes it |
| `\ef SELECT …` | The plan with remarks, in color in a terminal |
| `\ex SELECT … plan.txt` | Writes the formatted plan to a text file |
| `\ecopy` | Copies the last plan to the clipboard |
| `\e` | Turns EXPLAIN mode on and off |
| `\ev` | Opens plans in a full-screen viewer (PostgreSQL) |

The plan is an estimate. These commands do not run the query, so they show no real times. The [desktop app](/dbcrust/desktop/workspace/) can run a PostgreSQL read and show its times.

In EXPLAIN mode you see the plan of each `SELECT` and `WITH` instead of its rows. An `UPDATE`, a `DELETE` or any other write is refused. Statements such as `SHOW`, `BEGIN` and `COMMIT` still run, and so does `USE` on MySQL.

| Engine | What you get |
|---|---|
| PostgreSQL | JSON plan, with the viewer |
| MySQL, MariaDB | JSON plan |
| SQLite | `EXPLAIN QUERY PLAN` |
| ClickHouse | `EXPLAIN`; `\er` prints the rewritten query |
| MongoDB, Redis, White Dragon, S3, DynamoDB, CloudWatch Logs | Not available: `\e` is refused |

Other engines are described in their own page, from [the engine list](/dbcrust/engines/).
