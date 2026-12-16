---
title: Save and call a query
description: Give a query a name, fill its parameters and choose where it is available.
---

Save a query with `\ns`, then call it by name.

```text
unknown@shop=> \ns by_status SELECT id, total FROM orders WHERE status = '$1'
Named query 'by_status' saved successfully (scope: session).
Not tested before saving: the query has parameters ($1, $*, $@), so its SQL is only known when it is called.
unknown@shop=> by_status paid
id | total
---+------
 1 |  49.9
 3 |  8.25
(2 rows)
```

| Type | What it does |
|---|---|
| `\ns name SQL` | Save a query, or replace the one with that name |
| `name arg "arg 2"` | Run it |
| `\n name arg` | Run it too |
| `\n` | List the saved queries |
| `\nd name` | Delete one |

Tab completes the names. The [desktop app](/dbcrust/desktop/workspace/) has the same queries. So does the command line, when the call is alone in its `-c`: `dbc ./shop.db -c 'by_status paid'`. In `-c`, all that follows the name is read as its arguments. With `-f`, the name is sent to the database as it is.

## Parameters

| In the SQL | What it receives |
|---|---|
| `'$1'`, in quotes | The argument as a value. Your quotes are removed and the text is escaped. |
| `$1`, without quotes | The argument exactly as you typed it, quotes included. It can be a number, a name or a piece of SQL. |
| `$2`, `$3`, … | The next arguments |
| `$*` or `$@` | All the arguments |

Arguments are separated by spaces. Put quotes around one that contains a space: `by_city "New York"`. A final `;` is ignored.

Prefer `'$1'` for text. `O'Brien` then becomes `O''Brien`, and the argument cannot change the query.

A `$1` in a comment or in a `$$` body is left alone.

The number of arguments must match. If it does not, nothing is sent:

```text
Named query error: by_status needs 1 argument, got 0. Usage: by_status <$1>
```

## Choose where it is available

A query belongs to the current connection unless you add a flag.

| Flag | Available on |
|---|---|
| none | This host, port, database and user |
| `--postgres`, `--mysql`, `--sqlite` | Every connection of that engine |
| `--global` or `-g` | Every connection |

```text
\ns --global today SELECT CURRENT_DATE
```

The flag goes before the name or after the query. If the same name exists in several places, the connection's own query wins, then the engine's, then the global one. `\nd` deletes in the same order.

## When a save or a call fails

**`Query test failed`.** DBCrust checks a new query against the database before it saves it. A mistake in the SQL, or a table that does not exist yet, makes it fail. A query with parameters is saved without a check. Turn the check off with `\config set test_named_query_before_saving false`.

**The name runs as SQL.** A name that is the first word of a statement (`select`, `show`, `insert` and so on) is always SQL. Choose another name.

**A call inside a longer script is refused**, at the prompt and in the desktop app. A call must be a statement of its own. DBCrust refuses text in which a call is stuck to a statement that writes, because it cannot tell where one ends.

The queries are in `named_queries.toml`, next to the [configuration file](/dbcrust/reference/configuration-reference/).
