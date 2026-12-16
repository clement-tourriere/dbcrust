---
title: Query and inspect results
description: Browse tables, run and cancel queries, copy results, read plans and find every shortcut of the desktop app.
---

<img class="only-dark shot" src="/dbcrust/screenshots/gui-query.png" width="2880" height="1800" alt="Tables on the left, the SQL editor above the results" />
<img class="only-light shot" src="/dbcrust/screenshots/gui-query-light.png" width="2880" height="1800" alt="Tables on the left, the SQL editor above the results" />

## Browse tables

The sidebar lists the tables of every open connection. Press `⌘0` (`Ctrl+0`) and type to filter them.

- Open the arrow of a table to see its columns, types and keys.
- Double-click a table to inspect it: columns, indexes, constraints, what refers to it, the first rows and its definition (DDL). Click a foreign key to follow it.
- Right-click for **Select top 100**, **Count rows**, **Generate INSERT**, **Copy DDL** and the rest.
- Press `⌘R` (`Ctrl+R`) after a change made elsewhere.

![The inspector of a table, with columns, keys and foreign keys](/dbcrust/screenshots/gui-inspector.png)

Right-click a connection to open another database of the same server, save the connection, or turn its read-only mode on.

## Run a query

Open a tab with `⌘T` (`Ctrl+T`), choose the connection in the toolbar, and type. Completion knows your tables, columns and aliases.

| macOS | Linux and Windows | What it does |
|---|---|---|
| `⌘↵` | `Ctrl+Enter` | Run the statement under the cursor, or the selection |
| `⇧⌘↵` | `Ctrl+Shift+Enter` | Run all, and stop at the first error |
| `⌘.` | `Ctrl+.` | Cancel |
| `⌥⇧⌘F` | `Ctrl+Alt+Shift+F` | Format |

The statement that will run is highlighted. The **Run** button shows its number, for example "2 of 3".

**What separates two statements.** A `;` always does. A blank line does only between two `SELECT` queries: it never cuts an update or a statement in two. To use `;` only, go to **Settings → Queries → Statement separators**.

**What Cancel does.** On PostgreSQL the server stops the query. On the other engines DBCrust stops waiting, and tells you that the server may still finish the statement.

After an error, the previous results stay on screen under the message. If you change the SQL, a banner says that the results are from the previous run.

Your tabs come back when you start the app again, saved or not. Turn that off in **Settings → General**. **History** lists every run since the app started.

## Read and copy results

- Click a header to sort the rows that are loaded. A third click goes back to the order of the query.
- Double-click a row to see it field by field. JSON is indented, and NULL looks different from an empty text.
- `⌘C` (`Ctrl+C`) copies the selected cell, row or column.
- **Copy** and **Export** give you CSV, TSV, JSON or Markdown, and say which rows they include.

A plain `SELECT` without a limit receives [the default limit](/dbcrust/guides/scripts/#get-all-the-rows) of 100 rows. The bar above the results says so. Write your own `LIMIT`, or change it in **Settings → Queries**.

## Understand query plans

**Explain** (`⌘E`, `Ctrl+E`) shows the plan as a tree, with the cost of each step and what to look at: full scans, temporary sorts, wrong estimates. Click a remark to go to its step. **Raw** shows the text of the engine.

![A plan as a tree, with remarks and the details of one step](/dbcrust/screenshots/gui-explain.png)

**Explain analyze** (`⇧⌘E`, `Ctrl+Shift+E`) runs the query to measure real times. It is available on PostgreSQL, for queries DBCrust recognizes as reads.

| Engine | Plan |
|---|---|
| PostgreSQL | Tree with costs. Times and buffers with Explain analyze. |
| SQLite | Tree of `EXPLAIN QUERY PLAN` |
| MySQL, MariaDB | JSON or classic plan |
| Files | Logical and physical plans |
| Others | The text of the engine, where it has one |

**Copy plan** copies PostgreSQL's JSON, for tools that read it.

## Saved queries

Saved queries are the same as [on the command line](/dbcrust/guides/saved-queries/): type `by_status paid` and run it.

![A saved query called with its arguments](/dbcrust/screenshots/gui-saved-call.png)

- `⇧⌘S` (`Ctrl+Shift+S`) saves the tab, or the selected text, as a query. You choose where it is available.
- `⌘S` (`Ctrl+S`) saves a tab back to its query or to its `.sql` file.
- The **Saved** menu of the toolbar inserts a query into the tab. One with parameters is inserted as a call, one without as SQL.
- **Manage saved queries…**, in the command palette, opens the page to search, edit and delete them. Deleting one removes it from the command line too.

A call is a statement of its own. Put a `;` or a blank line around it. Next to a statement that writes, a blank line is not enough: DBCrust refuses to run the text, because the database would read both as one statement. A call with the wrong number of arguments stops **Run all** before anything is sent.

A query whose name has a space, or is an SQL word such as `order`, cannot be called by name. The menu inserts its SQL instead.

## Find a command

Press `⌘K` (`Ctrl+K`) and type a few letters of a command, a table, a connection, a tab or a saved query.

![The command palette](/dbcrust/screenshots/gui-palette.png)

| macOS | Linux and Windows | What it does |
|---|---|---|
| `⌘K` or `⇧⌘P` | `Ctrl+K` or `Ctrl+Shift+P` | Command palette |
| `⌘P` | `Ctrl+P` | Go to a tab |
| `⌘T`, `⌘W` | `Ctrl+T`, `Ctrl+W` | New tab, close the tab |
| `⇧⌘T` | `Ctrl+Shift+T` | Open the last closed tab again |
| `⌃Tab`, `⌃⇧Tab` | `Ctrl+Tab`, `Ctrl+Shift+Tab` | Next and previous tab |
| `⌘1` to `⌘8`, `⌘9` | `Ctrl+1` to `Ctrl+8`, `Ctrl+9` | Tab 1 to 8, the last tab |
| `F2` | `F2` | Rename the tab |
| `⌘N` | `Ctrl+N` | New connection |
| `⇧⌘H` | `Ctrl+Shift+H` | Connections |
| `⌘O` | `Ctrl+O` | Open a `.sql` file |
| `⌘B` | `Ctrl+B` | Show or hide the sidebar |
| `⌥⌘E` | `Ctrl+Alt+E` | Export the results |
| `⌘,` | `Ctrl+,` | Settings |
| `⌥⌘T` | `Ctrl+Alt+T` | Light or dark |
| `⌘Q` | `Ctrl+Q` | Quit |

In the editor, `⌃Space` (`Ctrl+Space`) opens completion, and Tab or Enter accepts. Tab and Shift+Tab indent the selected lines.

## Settings and files

**Settings** (`⌘,`, `Ctrl+,`) changes the same `config.toml` as the command line. Some parts only matter there: the AI assistant, the terminal, how nested values are printed, and logging. The app does not use the AI assistant.

![Settings](/dbcrust/screenshots/gui-settings.png)

- **SSH tunnels** edits the host patterns. **Test a host** shows which one a name would use, without connecting. Prefer keys or an agent: a password written in a pattern is stored as plain text and [is not used](/dbcrust/advanced/ssh-tunneling/).
- **Vault** shows what the credential cache holds, never the passwords, and clears it.
- **Files** shows where everything is stored, and reads it again after you edit a file yourself.

Everything is in `~/.config/dbcrust`, or in `DBCRUST_CONFIG_DIR`. The theme, the layout and your open tabs are in `gui_state.toml`. The other files are shared with the command line.

Schema requests wait at least 60 seconds in the app, whatever `metadata_timeout_seconds` says.

The screens, the shortcuts and `gui_state.toml` can change between versions. The shared files [do not](/dbcrust/reference/stability/#configuration-and-saved-data).
