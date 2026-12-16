---
title: "Desktop GUI"
description: "DBCrust's native, GPU-rendered desktop app: connect, explore schemas, write SQL with schema-aware completion, browse results, and read query plans."
---

DBCrust ships a native desktop app built with [Rune](https://github.com/anomalyco/rune), a GPU-rendered UI framework written in Rust, in the OpenCode design language: a sidebar beside a framed panel, Inter for the interface and IBM Plex Mono for SQL, identifiers and values. It is pure Rust — no web view, no JavaScript runtime — and it is built on the same crates as the CLI, so the engines, connection URLs, SSH tunnel patterns, Vault setup, saved sessions and saved queries you use in the terminal work in the app too.

![The DBCrust desktop app: schema explorer, SQL editor and results grid](/dbcrust/screenshots/gui-query.png)

## Install on macOS

Download [DBCrust-macos-universal.dmg](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-macos-universal.dmg), open it and drag DBCrust to Applications. It runs on Apple Silicon and Intel Macs with macOS 13 or later, and is signed and notarized by Apple. The app does not update itself: download the new version the same way.

macOS may ask two things the first time: access to your local network, to reach databases on it, and access to the `dbcrust.store` keychain item, when the password was saved by the CLI.

## Build from source

On Linux and Windows, build the app yourself for now. You need a Rust toolchain ([rustup](https://rustup.rs/)); on Linux also install the libraries Rune builds against, for example on Debian/Ubuntu `sudo apt install libxkbcommon-dev libwayland-dev`, plus `libxkbcommon-x11-0` and a Vulkan driver to open the window. Without mise installed, run the same tasks with the repository's `./bin/mise` wrapper, e.g. `./bin/mise run gui:dev`.

```bash
mise run gui:dev        # run the app (dev build, optimised dependencies)
mise run gui:build      # optimised build → gui/target/gui-release/dbcrust-gui
mise run gui:install    # install dbcrust-gui into ~/.cargo/bin
mise run gui:bundle     # macOS: gui/target/gui-release/bundle/DBCrust.app
```

Builds run through [Mr Boxington](https://mr-boxington.jdx.dev/), so rebuilds — and builds in other worktrees and branches — restore cached crates instead of compiling them again. Without mise: `cargo run --manifest-path gui/Cargo.toml -p dbcrust-gui` from the repository root (uncached; `gui/` is its own Cargo workspace).

## Connections

![The Connections page: searchable list of saved, recent and Docker connections, with details and actions](/dbcrust/screenshots/gui-home.png)

The **Connections** page (`⇧⌘H`) is where every connection starts. On the left, one searchable list holds your **saved** connections, **recent** ones and the database **Docker containers** on this computer. Filter it with *All / Saved / Recent / Docker* and move through it with the arrow keys. On the right are the details of the selected entry — engine, target, environment, access, last use — and its actions: **Connect**, **Read-only**, **Edit**, **Test**, and under **More** *Duplicate* (or *Save as connection…* for a recent one), *Copy target* and *Delete…* (*Remove from Recent…*).

| Key | Action |
|---|---|
| `↑` / `↓` | Select the previous / next entry |
| `↵` / double-click | Connect |
| `⇧↵` | Connect read-only |
| `⌘↵` | Connect (also in the form) |
| `⌘E` | Edit the saved connection |
| `⌘⌫` | Remove it (asks first) |
| `Esc` | Cancel a connection attempt, or clear the search; in the form, close it |

### New connection

![New connection form](/dbcrust/screenshots/gui-home-new.png)

**New** (`⌘N`) opens the form:

- **Engine**: a searchable list grouped into *Servers* (PostgreSQL, MySQL, ClickHouse, MongoDB, Elasticsearch, White Dragon, Redis, SQL Server, Redshift, libSQL, InfluxDB) and *Files* (SQLite, Parquet, CSV, JSON, and DuckDB when the build includes it). The form lists the engines compiled into the app; the opt-in connectors are not part of it unless built in (the AWS connectors S3, DynamoDB and CloudWatch Logs: use the CLI; DuckDB: `cargo build --manifest-path gui/Cargo.toml -p dbcrust-gui --features duckdb`). The fields start with real defaults: `localhost`, the engine's port and default user. File engines get **Browse…**, and CSV a delimiter and a header switch.
- **Paste connection URL…** fills the form from any URL DBCrust understands (`postgres://…`, `docker://…`, `vault://…`, file paths), and keeps options the form has no field for. A pasted password or token is hidden at once and goes back only where it was: move or rename its field and you are asked for it again. A `mongodb+srv://` URL that says nothing about TLS gets `tls=true`, which is what SRV implies.
- **Name** is what the connection is called in the list when you save it.
- **Encryption** summarises the TLS/SSL mode; open it for the details.
- **Environment** (None, Local, Development, Staging, Production) labels the connection everywhere it appears, so production never looks like local.
- **Read-only** blocks writes with DBCrust's statement guard, and opens the connection read-only where the engine supports it (PostgreSQL `default_transaction_read_only`, SQLite `query_only`). Read-only connections show a lock wherever they appear. If **Open connections read-only** is on in Settings, every connection is read-only.

The footer shows the connection target (password and secret options masked) and three actions:

- **Test** runs the full connection setup, authentication included, then closes it. Nothing is opened or recorded.
- **Save** keeps it in `sessions.toml` without connecting. Passwords are never written there: as in the CLI, DBCrust finds them in its [secret store](/dbcrust/user-guide/secret-storage/), `~/.pgpass` or `~/.my.cnf`, or runs your `password_command`.
- **Connect** opens it and adds it to your recent connections; it does not save it.

While connecting, the page shows each step (for example *Checking direct access → Opening forwarding → Authenticating*) with the elapsed time and a **Cancel** button. A failure stays next to the connection it belongs to, with **Retry**, **Edit connection**, **Connection details** and **Copy error**.

### Docker containers

![A Docker container that can't be reached, with the reason and how to fix it](/dbcrust/screenshots/gui-home-docker-failed.png)

Database containers of the Docker daemon you use (`docker context`: OrbStack, Docker Desktop, Colima…) are listed with their image, whether they run, and whether their database port is published. Credentials come from the container's environment unless you set them in the form.

DBCrust picks the route itself, fastest first: a published port, an OrbStack domain, the container's address, and when none of them answers (a VPN that swallows container networks, or Docker Desktop on macOS), a relay through Docker itself. The details show which route a live connection uses. If nothing works, you learn why within seconds, and **Connection details** shows each route that was tried and the one-line `ports: ["127.0.0.1::5432"]` change that fixes it, ready to copy. See [Docker integration](/dbcrust/advanced/docker-integration/#how-dbcrust-reaches-a-container).

### HashiCorp Vault

**Connect with Vault…** (bottom of the list) opens a wizard — address, database, role — that asks Vault at each step what your token can use, then connects with dynamic credentials. Changing a choice while it connects drops that connection. An open Vault connection is reused, and restored drafts bind to it, only for the same Vault server.

### Several connections

You can keep **several connections open at once**. Each runs on its own worker thread, so a long query on one never blocks another. Every connection gets an accent colour shown next to its name in the explorer, the tabs and the editor toolbar, with its engine badge and environment.

### Keep it running in the menu bar or tray

With **Settings → General → Keep running in the menu bar** (macOS), **notification area** (Windows) or **system tray** (Linux) on, which is the default, closing the window hides it instead of quitting: connections, tabs and running queries stay as they are. The first time, DBCrust asks: **Keep running** or **Quit DBCrust**.

Bring the window back from the DBCrust icon, by starting DBCrust again, or on macOS from the Dock. On Windows and Linux a click on the icon opens the window; on macOS a click opens the menu. The menu offers:

- **Open DBCrust** and **New query**;
- **Connect**: your saved sessions (an open one is checked, and picking it shows it) and recent connections, **All connections…** when not all of them fit, and **New connection…**;
- **Connections**: every open one, with **Open**, **New query** and **Disconnect**;
- **Disconnect all**, **Settings…** and **Quit DBCrust**.

Its first line, like the icon's tooltip, says how many connections are open and whether a query is running. The menu shows names only, never URLs, hosts or credentials.

On macOS, **Hide the Dock icon while the window is closed** leaves only the menu bar icon.

**On Linux** the icon needs a tray that draws it (a StatusNotifierItem host: KDE Plasma and most bars have one, GNOME needs the AppIndicator extension). Without one, closing the window quits DBCrust, and Settings says so. If the tray goes away while the window is hidden, DBCrust waits five seconds for it to come back, then shows the window again.

Starting DBCrust a second time shows the running window instead of opening another one (each `DBCRUST_CONFIG_DIR` counts separately).

### Quitting

`⌘Q` / `Ctrl+Q`, **Quit DBCrust** in the tray menu and **Quit** in the Dock menu quit. If a query is still running, DBCrust shows its window and asks first; then it saves your settings and open queries (unless **Reopen unsaved queries** is off), lets files still being saved or exported finish, and closes every connection. If that save fails, or a query on the **Saved queries** page has unsaved edits, it says so and lets you keep working or quit anyway; quitting again while it asks only brings the question back. With **Keep running** off, closing the window quits the same way.

On macOS the menu bar holds every command — File, View, Query and Window menus, each entry with its shortcut — and the Dock icon's menu offers **New Query** and **New Connection…**. On Linux and Windows there is no native menu bar: the command palette and the shortcuts are the same everywhere.

## Explore schemas

The sidebar's **Open connections** section is the explorer: every open connection with its tables, views and collections, grouped by schema when there is more than one. Type in the filter box (`⌘0`) to search across all connections. Expand a table to see its columns with their type and primary-key and foreign-key markers; columns are read when the table opens. Move with `↑`/`↓`, expand and collapse with `→`/`←`, and press `↵` on a table to open it.

![The Explorer with a table expanded: columns with their types and PK / FK markers, and the row actions on hover](/dbcrust/screenshots/gui-explorer.png)

- **Double-click** a table to open the **table inspector**; hover a table for **Query data** (a `SELECT` of its first 100 rows in a new tab) and **More actions**.
- **Right-click** a table for *Open table*, *Select top 100*, *Count rows*, *Copy name*, *Copy qualified name*, *Generate SELECT*, *Generate INSERT* and *Copy DDL* (where the engine supports them); a column for *Copy column name* and *Copy table.column*.
- On a connection: *New query*, *Refresh schema* (`⌘R`), *Open database…* (opens another database of the same server as a new connection), *Save as session…*, the *Read-only guard*, and *Disconnect*.

![Table inspector showing columns, keys and foreign keys](/dbcrust/screenshots/gui-inspector.png)

The inspector shows **Columns** (*Fields* for MongoDB and Elasticsearch), **Indexes**, **Constraints**, **Referenced by**, a **Data** preview of the first rows (with **Open in query tab**) and a **DDL** rebuilt from the catalog, each where the engine can describe it. Foreign keys are links: click one to open the referenced table. **Count rows** runs only when you ask, and can be cancelled.

## Write and run SQL

Each query tab is bound to a connection (pick it in the toolbar). The editor has SQL syntax colours, line numbers, and **schema-aware completion**: tables after `FROM`/`JOIN`, columns of the tables in the statement (aliases and CTEs resolved — type `o.` after `FROM orders o`), keywords and functions of the engine's dialect. Identifiers are quoted correctly for each engine. Completion opens as you type, or with `⌃Space`; `Tab` or `↵` accepts. `Tab` indents and `⇧Tab` outdents the selected lines, `↵` keeps the indentation, and long lines scroll sideways instead of wrapping. The whole editor box is the text field: a click on empty space under the text, to the right of a short line or on the line numbers puts the caret at the nearest position, and dragging from there selects.

| Action | macOS | Linux |
|---|---|---|
| Run the statement under the caret (or the selection) | `⌘↵` | `Ctrl+Enter` |
| Run all statements (stops at the first error) | `⇧⌘↵` | `Ctrl+Shift+Enter` |
| Cancel the running query | `⌘.` (or `Esc` in the editor) | `Ctrl+.` |
| Explain / Explain analyze | `⌘E` / `⇧⌘E` | `Ctrl+E` / `Ctrl+Shift+E` |
| Format SQL | `⌥⇧⌘F` | `Ctrl+Alt+Shift+F` |
| Save (to the tab's file or saved query) | `⌘S` | `Ctrl+S` |
| Save as a saved query | `⇧⌘S` | `Ctrl+Shift+S` |
| Open a `.sql` file | `⌘O` | `Ctrl+O` |

- **Several queries in one tab.** Put the caret anywhere in a query and press `⌘↵`: only that query runs, and it is lightly highlighted so you can see what will run. Queries are separated by `;`, or simply by a blank line between `SELECT` queries:

  ```sql
  select * from orders where status = 'open'

  select count(*) from customers
  ```

  A blank line never splits anything else: `UPDATE`, `DELETE`, DDL and anything DBCrust can't parse as a plain read query need a `;` between them, so a blank line inside a statement can never cut it in two. Prefer `;` only? **Settings → Queries → Statement separators**.
- **The toolbar says what runs**: *Run* with the statement's position ("2 of 3"), *Run selection* with its lines, or *Run all*, which runs every statement of the selection, or of the editor. Selecting several queries and pressing `⌘↵` runs them one after another. The connection picker next to it decides where, and shows when the connection is read-only; it can't be switched while a statement runs.
- **Cancel** really cancels on PostgreSQL, server-side; other engines stop waiting for the result, and the app says the server may still finish the statement.
- **Run all** shows one result tab per statement, and stops at the first error.
- **History** keeps every run of the session (time, duration, row count, outcome); click an entry to load it back.
- **Saved queries** are the CLI's named queries (`named_queries.toml`), global or scoped to an engine or a session. Using one never binds a tab: the toolbar's saved queries menu and the palette put its **call** (`name `, for a query with parameters) or its SQL (without) on a line of its own in the editor; *Edit saved query…* in the palette (or *Open in new tab* in Settings) opens it in a new tab marked *Editing “name”*, and only that tab saves back to it with `⌘S`; `⇧⌘S` saves the tab as a new one, or only the selected text when there is a selection. A tab opened from a saved query or a `.sql` file saves back to it with `⌘S`; *Save to a .sql file…* is under the toolbar's **More** menu. A dot on the tab marks unsaved changes.
- **Drafts are saved automatically** and restored on the next launch, still bound to their file or saved query (turn this off in **Settings → General**). A restored tab binds to its connection again as soon as you connect to it.
- **Tabs name their connection** (accent dot and name), so two tabs on different databases never look alike; a tab without one says *No connection*. Hover a tab for its connection and whether it is modified.
- **Rename a tab**: double-click its title, press `F2`, or right-click → *Rename tab*. `↵` keeps the name, `Esc` cancels. Renaming only changes the tab's label; `⌘S` still saves to the same file or saved query. The same menu has *Close other tabs* and *Close tabs to the right*, which ask before they cancel a running query.
- **Jump to a tab**: `⌘1`…`⌘8`, `⌘9` for the last one, or `⌘P` to search tabs by title or connection.
- **Closed a tab by mistake?** `⇧⌘T` reopens it, with its SQL and connection.
- **A failed run keeps what you had:** the error — the engine's message and the statement — shows above the previous results, or above the statements that completed in a *Run all*. Statements blocked by read-only mode say so.
- **Results say when they are old:** after you edit the SQL or switch connection, a banner marks them *Results from the previous run*.

## Read results

- A virtualized grid that stays smooth with tens of thousands of rows, with sticky row numbers and resizable columns. Numbers are right-aligned, `NULL` is shown distinctly from an empty string, and clicking a header sorts the loaded rows (numeric-aware, NULLs last; a third click restores the query's order).
- Move between cells with the arrow keys, `Home`/`End` and `PgUp`/`PgDn`; `⌘C` copies the selected cell, row or column.
- When DBCrust adds its default `LIMIT` (see **Default row limit** in **Settings → Queries**), the result bar says so, and says when more rows may exist — add an explicit `LIMIT` to fetch more.
- One duration per statement; a *Run all* also shows the total.
- **Copy** everything as CSV, TSV, JSON or Markdown; **Export** (`⌥⌘E`) to a file in the same formats. Both menus say exactly which rows they include, and in which order. Right-click a cell to copy its value, its column's name or values, or its row as TSV or JSON.
- **Double-click a row** (or press `↵` or `Space`) to inspect it field by field, with JSON values pretty-printed and NULL told apart from empty text.

## Understand query plans

![EXPLAIN visualizer with plan tree, warnings and node details](/dbcrust/screenshots/gui-explain.png)

**Explain** renders the plan as a tree with the cost share of each node and estimated vs. actual rows (with **Explain analyze** on PostgreSQL), under a summary of cost, rows, nodes and observations. The side panel shows the **selected operation** and the **plan observations**: full scans, temporary B-trees, badly misestimated row counts, each listed once and with advice that says when it matters. Click an observation to jump to its node. *Plan / Raw* switches to the engine's own output, and **Copy plan** copies PostgreSQL's JSON plan, ready for tools like explain.dalibo.com (the text of the plan for other engines).

- PostgreSQL: full tree with costs, timings and buffers.
- SQLite: `EXPLAIN QUERY PLAN` tree.
- MySQL: JSON or classic plans.
- DataFusion files: logical and physical plans.
- Other engines show their native explain output.

**Explain analyze** executes the statement, so it is only available on PostgreSQL, and only for statements DBCrust classifies as read-only.

## Command palette and keyboard

![Command palette](/dbcrust/screenshots/gui-palette.png)

Press `⌘K` (`Ctrl+K`) to search, fuzzily, every command, open tab, connection (open ones, saved sessions and recent ones), table of the active connection and saved query. Every command has an entry in the palette, and on macOS in the menu bar, with its shortcut. `Ctrl` replaces `⌘` on Linux:

| macOS | Linux | Command |
|---|---|---|
| `⌘K` / `⇧⌘P` | `Ctrl+K` / `Ctrl+Shift+P` | Command palette |
| `⌘P` | `Ctrl+P` | Go to tab… (search by title or connection) |
| `⌘T` / `⌘W` | `Ctrl+T` / `Ctrl+W` | New query tab / close tab |
| `⇧⌘T` | `Ctrl+Shift+T` | Reopen the last closed tab |
| `⌃Tab` / `⌃⇧Tab`, `⇧⌘]` / `⇧⌘[` | `Ctrl+Tab` / `Ctrl+Shift+Tab`, `Ctrl+Shift+]` / `Ctrl+Shift+[` | Next / previous tab |
| `⌘1`…`⌘9` | `Ctrl+1`…`Ctrl+9` | Go to tab 1–8 / the last tab |
| `F2` | `F2` | Rename the current tab |
| `⌘N` | `Ctrl+N` | New connection |
| `⇧⌘H` | `Ctrl+Shift+H` | Connections page |
| `⌘B` | `Ctrl+B` | Toggle sidebar |
| `⌘0` | `Ctrl+0` | Filter tables in the explorer |
| `⌘R` | `Ctrl+R` | Refresh schema |
| `⌥⌘E` | `Ctrl+Alt+E` | Export results |
| `⌘,` | `Ctrl+,` | Settings |
| `⌥⌘T` | `Ctrl+Alt+T` | Toggle light / dark |
| `⌘Q` | `Ctrl+Q` | Quit |

*Save connection as session…*, *Disconnect*, *Toggle read-only mode*, *Manage saved queries…* and *About DBCrust* have no shortcut: find them in the palette (and the menu bar on macOS). Saving a connection under the name of an existing session asks before replacing it.

## Settings

![Settings](/dbcrust/screenshots/gui-settings.png)

**Settings** (`⌘,`) covers every setting of `config.toml`, plus the data saved next to it:

- **General:** reopen unsaved queries at launch (when off, query text is not saved to disk).
- **Appearance:** System, Light or Dark (follows the OS by default), and the editor's font size. The app barely animates: switching tabs, pages and results, opening and closing menus and changing the theme happen at once, the command palette and dialogs fade in over a tenth of a second and close at once, and the sidebar slides once. With Reduce Motion on in the system settings, even that fade and slide are replaced by an immediate change.
- **Queries:** default row limit, query timeout and schema timeout (`metadata_timeout_seconds`: the desktop app waits for at least 60 seconds per schema request, longer if you set more; applied to connections opened afterwards), shared with the CLI; statement separators (`;` and blank lines between `SELECT` queries, or `;` only).
- **Saved queries:** every saved query, in every scope (see below).
- **Connections:** open new connections read-only, how many recent connections to keep, and **Clear recent connections…**. Saved connections are managed on the Connections page.
- **SSH tunnels:** host patterns and their SSH servers (see below).
- **Vault:** credential caching and the credential process, and what the encrypted cache holds — mount, database, role and expiry, never a secret — with **Clear cached credentials…**.
- **Results display:** how vectors, JSON and other complex values are formatted by the command line.
- **AI assistant**, **Terminal (CLI)** and **Logging:** settings of the `dbcrust` command line (AI assistant, prompt, pager, EXPLAIN mode, history, log files); the desktop app does not use the AI assistant yet. Settings read when a session starts say so.
- **Files:** where every storage file lives (copy a path or show it in its folder), **Reload from disk** after editing them by hand or with the CLI, **Open config.toml** in your editor, and the version and documentation links.

Changes apply as you make them and are written to `config.toml` a moment later, with its documentation comments preserved. Desktop-only state (theme, sidebar, editor size, drafts, connection labels) lives in `gui_state.toml` next to it.

### Saved queries

The **Saved queries** page (*Manage saved queries…* in the command palette or at the bottom of a query tab's saved queries menu) lists global, per-engine and per-session queries together. Search names, SQL and descriptions, filter the list by scope, and edit a query's name, scope, description and SQL, with the parameters it takes (`$1`, `$2`, `$*`). **New saved query** starts one and **Duplicate** copies the one in the editor. **Save changes** (or `⌘S`) refuses to overwrite another query of the same name and scope; renaming keeps the creation date. Moving to another query with unsaved edits asks first. **Open in new tab** opens the SQL as edited in a query tab that saves back to the query, on a connection the query's scope covers, and **Delete…** asks first: a saved query is removed for every connection, in the app and the command line (`\n name`).

#### Calling a saved query

A saved query runs by name, written as in the command line: `name arg1 "arg 2"`. Run it like any statement (`⌘↵`); the saved SQL is filled in with the arguments and sent through the normal path, so the read-only guard, the history and the results all see the SQL that ran, never the call. The statement's Run hint says *saved query*.

- **Completion** offers saved queries where a statement starts, after the keywords you are typing; accepting one inserts `name ` and leaves the caret where the first argument goes. A card beside the list shows the highlighted query's parameters, scope and SQL; under the caret, while you write the arguments, it shows which one you are on (`Esc` hides it).
- A call is a statement of its own: put a blank line or `;` between it and other SQL. A call on its own paragraph next to complete read queries is cut out as its own statement (`select 1`, a blank line, `count_people` is two); next to a statement that is not a read (`delete from users`) it is refused and nothing is sent, and between the halves of one query (`select a,` / `count_people` / `from t`) it is just SQL. Whatever the splitting did, one last check is made on the exact text about to be sent (Run, Run all, a selection, Explain, a rerun, and the command line's prompt): if a paragraph of it is only calls of saved queries and the whole is not a read for the engine, it is refused, comments, `/*! … */` and size included — `delete from people returning id`, a blank line, `count_people` is one `DELETE` with an alias for the database, never a delete followed by a call. A real alias after a blank line is refused too; remove the blank line. `-c` and `-f` are not changed by saved queries. With *Run all*, one call that cannot run (wrong number of arguments) stops the whole batch before anything is sent. *Explain* works on a call that expands to one statement. A saved query that holds no statement (only comments) runs nothing and keeps the results you had.
- Only a name that reads as one word can be called, so the palette and the *Saved* menu insert the SQL of one that cannot (`Active users`, `vacuum`), and the same when the tab is on a connection the query does not belong to. A tab bound to a file or a saved query, or one whose save is still being written, never receives the pick: it opens in a new tab, so `⌘S` cannot overwrite what you saved. A pick goes after the whole statement the caret is in (never at the end of the caret's line, which may be the middle of it), with a `;` after that statement when it has none. When no way of writing the pick there keeps the statements as they were (its own text holds a `'` or a `/*` that would swallow what follows), it opens in a new tab instead. A saved query named like a clause (`order`, `where`, `limit`…) is a call only at the start of its region: after other text, `order by id` on a paragraph of its own is the rest of that statement.
- A saved query of a session is callable only on that session's connections, one of an engine only on that engine, a global one anywhere; the most specific wins when names collide. A name that is also the first word of SQL (`select`, `show`, `vacuum`, `use`, … 52 words) is always SQL.
- *Format* leaves a call as written.

![A saved query called with arguments](/dbcrust/screenshots/gui-saved-call.png)

Saved queries are stored in `named_queries.toml`. Unscoped queries from an older `config.toml` move there as global queries the next time DBCrust starts.

### SSH tunnels

A pattern is a regular expression matched against a database host; a connection to a matching host goes through the pattern's SSH server (`[user[:password]@]host[:port]`). A target in backticks runs a command each time a matching host connects — the app never runs it while you edit. Passwords are stored in plain text in `config.toml`: prefer SSH keys or an agent. **Test a host** shows which pattern a hostname would use without connecting; keep patterns from overlapping, since only one of several matching patterns is used.

![The app in light mode](/dbcrust/screenshots/gui-query-light.png)

## Files

| File | Contents |
|---|---|
| `~/.config/dbcrust/config.toml` | DBCrust settings, shared with the CLI |
| `sessions.toml`, `recent.toml`, `named_queries.toml` | Saved sessions, recent connections and named queries, shared with the CLI |
| `gui_state.toml` | Desktop app only: theme, sidebar, editor font size, statement separators, open drafts, connection labels |

Set `DBCRUST_CONFIG_DIR` to use another directory, exactly as with the CLI.

## Under the hood

```
gui/
├── core/   dbcrust-gui-core — no UI framework: per-connection workers, storage, query/result/plan models
└── src/    dbcrust-gui      — the Rune app: one state, a pure view, headless scenes, end-to-end tests
```

- **Workers:** each connection runs on its own thread with its own async runtime. Queries are serialized per connection, and cancellation is per request. Nothing blocks the window: background work lands on the UI thread between frames.
- **Tests:** `mise run gui:test` runs the backend tests and end-to-end tests that drive the real app in Rune's headless runtime against a SQLite file — no GPU, no display.
- **Screenshots:** the images on this page are headless scenes of the app with demo data, rendered by `mise run gui:screenshots` (`dbcrust-gui --snap out.png --scene query`). A headless run never reads your files.

See `gui/ARCHITECTURE.md` in the repository for the module map and the design language.
