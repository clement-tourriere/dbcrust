---
title: Backslash commands
description: Every command that starts with a backslash, by subject.
---

Type these at the DBCrust prompt. `\h` lists them too, and Tab completes their names.

```text
\d orders
```

They also work outside the prompt, in single quotes:

```sh
dbc ./shop.db -c '\dt'
```

A command that belongs to another engine, such as `\collections` on SQLite, answers with an error. Its exit code is then 1.

## Browse a database

| Command | What it does |
|---|---|
| `\l` | List databases |
| `\c NAME` | Switch to another database. SQLite has one database per file: open another file instead. |
| `\dt` | List tables |
| `\d TABLE` | Show the columns, indexes and keys of a table. Without a name, list the tables. |
| `\ddl [TABLE …]` | Print the schema as compact SQL: all tables, up to 100, or the ones you name |
| `\di` | List indexes, on MySQL, SQLite, SQL Server and DuckDB. On PostgreSQL use `\d TABLE`. |
| `\du` | List users and roles |
| `\dp` | List SQLite pragmas and their values |
| `\sv` | Open the schema browser, full screen. Terminal only. |

## Display results

| Command | What it does |
|---|---|
| `\x` | Show one value per line, or go back to tables |
| `\cs` | Choose columns for every result, or stop |
| `\csthreshold N` | Offer to choose columns above N columns. Saved. |
| `\clrcs` | Forget the columns you chose |
| `\resetview` | Turn off `\x`, `\e` and the chosen columns. Saved. |
| `\pager` | Turn the pager on or off |
| `\cd [MODE]` | Show or set how arrays and JSON are displayed: `full`, `truncated`, `summary` or `viz` |
| `\cdj` | Turn indented JSON on or off |
| `\vd [MODE]` | The same modes as `\cd`, for vectors |
| `\vdc` | Show the vector display settings |
| `\vs` | Turn vector statistics on or off |

[Read results and query plans](/dbcrust/user-guide/advanced-features/) shows them in use.

## Query plans

| Command | What it does |
|---|---|
| `\e` | Show the plan of each `SELECT` instead of its rows, or stop. While it is on, a write is refused. An engine without query plans refuses `\e`. |
| `\ev` | Open plans in a full-screen viewer, or stop. PostgreSQL, in a terminal. |
| `\er QUERY` | Print the raw plan of one query |
| `\ef QUERY` | Print its formatted plan |
| `\ex QUERY FILE` | Write its formatted plan to a file. The last word is the file name. |
| `\ecopy` | Copy the last plan to the clipboard |

## Write and save queries

| Command | What it does |
|---|---|
| `\ed` | Write a query in your editor |
| `\i FILE` | Load a file. Press Enter on an empty line to run it. |
| `\w FILE` | Write the script you edited or loaded to a file. Do it before you run the script: running clears it. |
| `\n` | List saved queries |
| `\n NAME [ARGUMENTS]` | Run a saved query |
| `\ns [SCOPE] NAME SQL` | Save a query |
| `\nd NAME` | Delete a saved query |

[Save and call a query](/dbcrust/guides/saved-queries/) covers scopes and arguments.

## Sessions and history

| Command | What it does |
|---|---|
| `\s` | List saved sessions |
| `\s NAME` | Switch to a saved session |
| `\ss NAME` | Save this connection. `--password-command "CMD"` sets a command that prints the password. |
| `\sd NAME` | Delete a saved session |
| `\r` | List recent connections |
| `\rc` | Clear the recent connections |
| `\hc [HASH]` | Clear the command history of this session, or of the one with that hash |

[Save and reopen connections](/dbcrust/guides/sessions/) has the details.

## Passwords and Vault

| Command | What it does |
|---|---|
| `\savepass` | Save the password of this connection |
| `\listpass` | List saved passwords, without their values |
| `\deletepass` | Choose a saved password and delete it |
| `\pgpass`, `\myconf` | Show which `.pgpass` or `.my.cnf` file is used |
| `\vc` | Show the cached Vault credentials |
| `\vce` | Show those that expired |
| `\vcr ROLE` | Fetch new Vault credentials for a cached role. Without a role, read the cache file again. |
| `\vcc` | Delete all cached Vault credentials |

See [Passwords and secret storage](/dbcrust/user-guide/secret-storage/) and [Vault](/dbcrust/advanced/vault-integration/).

## MongoDB

| Command | What it does |
|---|---|
| `\collections` | List collections |
| `\dc COLLECTION` | Show the fields of a collection |
| `\dmi` | List indexes |
| `\find COLLECTION [FILTER] [PROJECTION] [LIMIT]` | Find documents. The default limit is 100. |
| `\aggregate COLLECTION PIPELINE` | Run a pipeline, written as one JSON array |
| `\search COLLECTION TERM` | Search text. It needs a text index. |
| `\cmi COLLECTION FIELD [TYPE]` | Create an index on one field: ascending, or `desc`, `text`, `hash` |
| `\ddmi COLLECTION INDEX` | Drop an index by name |
| `\mstats` | Show database statistics |

`--read-only` refuses `\cmi` and `\ddmi` with exit code 4. Examples are in [MongoDB](/dbcrust/user-guide/mongodb/).

## AI assistant

| Command | What it does |
|---|---|
| `\ai` | Show the provider, the model and the key in use |
| `\ai setup` | Choose a provider and a model, step by step |
| `\ai provider [NAME]` | Choose a provider. `auto` finds it from the model name. |
| `\ai model [NAME]` | Choose a model |
| `\ai login`, `\ai logout` | Sign in to ChatGPT, or out |
| `\ai on`, `\ai off`, `\ai toggle` | Turn the assistant on or off |
| `\ai clear` | Forget the conversation |

A question itself starts with `??`. See [AI assistant](/dbcrust/user-guide/ai-assistant/).

## Settings and help

| Command | What it does |
|---|---|
| `\config` | Open the configuration menu. Outside a terminal, print a summary. |
| `\config show` | Print the summary |
| `\config get [KEY]` | Print one value, or all |
| `\config set KEY VALUE` | Change a value and save it |
| `\config edit` | Open `config.toml` in your editor, then read it again |
| `\a` | Turn completion on or off |
| `\banner` | Turn the start banner on or off |
| `\serverinfo` | Turn the server line shown after connecting on or off |
| `\setmulti TEXT` | Set the text before a continued line, from the next start |
| `\docker` | List running database containers |
| `\ps` | Show the connection status |
| `\h` | Show the help |
| `\q` | Quit |

The keys are in the [configuration reference](/dbcrust/reference/configuration-reference/).
