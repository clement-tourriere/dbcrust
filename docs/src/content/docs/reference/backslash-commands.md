---
title: "Backslash Commands Reference"
---

# Backslash Commands Reference

DBCrust provides a comprehensive set of backslash commands (meta-commands) that help you navigate and manage your database sessions efficiently. These commands are inspired by PostgreSQL's `psql` but enhanced with modern features.

## 📚 Command Categories


**Navigation & Info**


| Command | Description | Example |
|---------|-------------|---------|
| `\l` | List databases | `\l` |
| `\dt` | List tables | `\dt` |
| `\d [table]` | Describe table or list all tables | `\d users` |
| `\ddl [table ...]` | Dump compact schema DDL (all tables by default, capped at 100) | `\ddl users orders` |
| `\c <database>` | Connect to database | `\c production` |
| `\du` | List database users and roles (PostgreSQL, MySQL; SQLite has no user accounts and answers with an error) | `\du` |
| `\di` | List indexes of the current database | `\di` |
| `\dp` | List SQLite pragmas and their values | `\dp` |
| `\sv` | Interactive schema viewer (full-screen TUI; needs a terminal, not available in one-shot runs) | `\sv` |
| `\ps` | Show the connection status (detailed pool statistics no longer exist) | `\ps` |
| `\pgpass` | Show where the `.pgpass` file is and whether it exists | `\pgpass` |
| `\myconf` | Show the `.my.cnf` file in use, if any | `\myconf` |
| `\docker` | List running Docker containers that hold a database (builds with the `docker` feature) | `\docker` |
| `\config` | Interactive configuration menu (TTY) | `\config` |
| `\config show` | Read-only configuration summary | `\config show` |
| `\config get [key]` | Print one value, or all keys | `\config get logging.level` |
| `\config set <key> <value>` | Set and persist a value | `\config set default_limit 50` |
| `\config edit` | Open config.toml in `$EDITOR`, reload on close | `\config edit` |


**Display & Output**


| Command | Description | Example |
|---------|-------------|---------|
| `\x` | Toggle expanded display | `\x` |
| `\e` | Toggle EXPLAIN mode | `\e` |
| `\ecopy` | Copy last EXPLAIN to clipboard | `\ecopy` |
| `\cs` | Toggle column selection mode | `\cs` |
| `\csthreshold <n>` | Set column selection threshold | `\csthreshold 15` |
| `\clrcs` | Clear saved column selections | `\clrcs` |
| `\resetview` | Reset all view settings | `\resetview` |
| `\serverinfo` | Toggle server info display | `\serverinfo` |
| `\er <query>` | Run `EXPLAIN` on a query and print the raw plan | `\er select * from users` |
| `\ef <query>` | Run `EXPLAIN` on a query and print the formatted, analysed plan | `\ef select * from users` |
| `\ex <query> <file>` | Run `EXPLAIN` on a query and write the formatted plan to a file (the last word is the file name) | `\ex select * from users plan.txt` |
| `\cd [mode]` | Show or set how complex values are displayed: `full`, `truncated`, `summary` or `viz` | `\cd summary` |
| `\cdj` | Toggle pretty printing of JSON values | `\cdj` |
| `\vd [mode]` | Show or set how vectors are displayed: `full`, `truncated`, `summary` or `viz` | `\vd viz` |
| `\vdc` | Show the vector display settings | `\vdc` |
| `\vs` | Toggle vector statistics | `\vs` |
| `\pager` | Toggle the pager for long output | `\pager` |
| `\banner` | Toggle the startup banner | `\banner` |
| `\a` | Toggle autocomplete | `\a` |
| `\setmulti <text>` | Set the prompt indicator for continuation lines (takes effect at the next start) | `\setmulti ->` |


**File Operations**


| Command | Description | Example |
|---------|-------------|---------|
| `\w <file>` | Write last script to file | `\w query.sql` |
| `\i <file>` | Execute SQL file | `\i setup.sql` |
| `\ed` | Edit query in external editor | `\ed` |


**Named Queries**


| Command | Description | Example |
|---------|-------------|---------|
| `\n` | List named queries | `\n` |
| `\ns [--scope] <name> <query> [--scope]` | Save named query with scope | `\ns --global users SELECT * FROM users` |
| `\nd <name>` | Delete named query | `\nd users` |


**Sessions & History**


| Command | Description | Example |
|---------|-------------|---------|
| `\s [name]` | List saved sessions or connect | `\s` or `\s prod` |
| `\ss <name> [--password-command <cmd>]` | Save current connection as session | `\ss production` |
| `\sd <name>` | Delete saved session | `\sd oldprod` |
| `\r` | List recent connections | `\r` |
| `\rc` | Clear recent connections | `\rc` |
| `\hc [session_hash]` | Clear the command history of the current session, or of the session with that hash | `\hc` |


**Vault Management**


| Command | Description | Example |
|---------|-------------|---------|
| `\vc` | Show vault credential cache status | `\vc` |
| `\vcc` | Clear all cached vault credentials | `\vcc` |
| `\vcr [role]` | Force refresh vault credentials | `\vcr` or `\vcr my-role` |
| `\vce` | Show expired vault credentials | `\vce` |


**Password Management**


| Command | Description | Example |
|---------|-------------|---------|
| `\savepass` | Save the password in the [secret store](/dbcrust/user-guide/secret-storage/) (interactive) | `\savepass` |
| `\listpass` | List stored passwords (without showing passwords) | `\listpass` |
| `\deletepass` | Delete stored password (interactive selection) | `\deletepass` |


**MongoDB Operations**


| Command | Description | Example |
|---------|-------------|---------|
| `\collections` | List collections in current database | `\collections` |
| `\dc <collection>` | Describe collection structure | `\dc users` |
| `\dmi` | List MongoDB indexes | `\dmi` |
| `\cmi <collection> <field> [type]` | Create a single-field index (`type`: `desc`, `text` or `hash`; default ascending); disabled with `--read-only` | `\cmi users email` |
| `\ddmi <collection> <index>` | Drop an index by name (`_id_` cannot be dropped); disabled with `--read-only` | `\ddmi users email_1` |
| `\mstats` | Show MongoDB database statistics | `\mstats` |
| `\find <collection> [filter] [projection] [limit]` | Execute MongoDB find query: up to two JSON objects, then a positive limit (default 100) | `\find users {"active": true}` |
| `\aggregate <collection> <pipeline>` | Execute MongoDB aggregation (the pipeline is one JSON array) | `\aggregate users [{"$match": {"active": true}}]` |
| `\search <collection> <term>` | MongoDB text search | `\search articles "mongodb tutorial"` |


**AI Assistant**


| Command | Description | Example |
|---------|-------------|---------|
| `\ai [status]` | Show AI configuration and key status | `\ai` |
| `\ai setup` | Interactive AI setup wizard | `\ai setup` |
| `\ai provider [name\|auto]` | Set the active AI provider | `\ai provider anthropic` |
| `\ai model [name]` | Select AI model (live picker without argument) | `\ai model gpt-4o` |
| `\ai login` | Sign in with ChatGPT (subscription instead of API key) | `\ai login` |
| `\ai logout` | Sign out of ChatGPT, back to API-key auth | `\ai logout` |
| `\ai toggle\|on\|off` | Enable/disable AI features | `\ai on` |
| `\ai clear` | Clear AI conversation history | `\ai clear` |

Natural-language queries use the `??` prefix (not a backslash command): `?? top 10 customers by revenue`. See the [AI Assistant guide](/dbcrust/user-guide/ai-assistant/) for setup, execution modes, and privacy notes.


**Help & Control**


| Command | Description | Example |
|---------|-------------|---------|
| `\h` | Show help | `\h` |
| `\q` | Quit DBCrust | `\q` |

## 🔍 Detailed Command Reference

### Navigation Commands

#### `\l` - List Databases

Lists all databases on the current server.

```sql
\l
```

**Output:**
```
╭──────────────┬───────────┬──────────┬───────────────╮
│ Name         │ Owner     │ Encoding │ Description   │
├──────────────┼───────────┼──────────┼───────────────┤
│ myapp_dev    │ postgres  │ UTF8     │ Development   │
│ myapp_prod   │ postgres  │ UTF8     │ Production    │
│ analytics    │ analyst   │ UTF8     │ Data warehouse│
╰──────────────┴───────────┴──────────┴───────────────╯
```

#### `\dt` - List Tables

Lists all tables in the current database.

```sql
\dt
```

**Output:**
```
╭─────────────┬──────────┬──────────┬─────────────╮
│ Schema      │ Name     │ Type     │ Owner       │
├─────────────┼──────────┼──────────┼─────────────┤
│ public      │ users    │ table    │ postgres    │
│ public      │ orders   │ table    │ postgres    │
│ public      │ products │ table    │ postgres    │
╰─────────────┴──────────┴──────────┴─────────────╯
```

#### `\d [table]` - Describe Table

Without arguments, lists all tables. With a table name, shows detailed table structure.

```sql
-- List all tables
\d

-- Describe specific table
\d users
```

**Output for `\d users`:**
```
Table "public.users"
╭─────────────┬─────────────────────┬───────────┬─────────┬─────────────╮
│ Column      │ Type                │ Nullable  │ Default │ Description │
├─────────────┼─────────────────────┼───────────┼─────────┼─────────────┤
│ id          │ integer             │ not null  │ nextval │ Primary key │
│ name        │ character varying   │ not null  │         │ Full name   │
│ email       │ character varying   │ not null  │         │ Email addr  │
│ created_at  │ timestamp           │ not null  │ now()   │ Created     │
│ status      │ character varying   │           │ active  │ User status │
╰─────────────┴─────────────────────┴───────────┴─────────┴─────────────╯

Indexes:
    "users_pkey" PRIMARY KEY, btree (id)
    "users_email_key" UNIQUE CONSTRAINT, btree (email)
    "idx_users_status" btree (status)
```

#### `\ddl [table ...]` - Dump Compact Schema DDL

Prints a compact `CREATE TABLE`-style summary (columns, keys, indexes,
foreign keys) for the named tables — or for every table when called without
arguments (capped at 100 tables). This is the same token-efficient
serialization DBCrust's AI assistant uses, which makes it the fastest way for
an AI coding agent to load a database's schema in one call:

```sql
-- Everything (up to 100 tables)
\ddl

-- Specific tables (schema-qualified names work too)
\ddl users orders analytics.events
```

**Output:**
```sql
CREATE TABLE users (
  id integer NOT NULL DEFAULT nextval('users_id_seq'),
  email character varying NOT NULL,
  created_at timestamp NOT NULL DEFAULT now()
);
-- PRIMARY KEY: users_pkey (id)
-- UNIQUE: users_email_key (email)
-- FK: orders.user_id -> users.id
```

Works in one-shot mode: `dbcrust session://prod -c '\ddl users orders'`.

#### `\c <database>` - Connect to Database

Switches to a different database on the same server.

```sql
\c production_db
```

**Output:**
```
You are now connected to database "production_db" as user "postgres".
```

**SQLite:** a connection is one file, so `\c` cannot switch databases. `\c <name>` succeeds only for the database you are already on (its file name without extension, or `main`); any other name fails with an error and nothing is created or attached. Open the other file with `dbcrust <path>` or a saved session (`\s`).

### Configuration Management

#### `\config` - Interactive Configuration Menu

Opens an interactive menu over every section of `~/.config/dbcrust/config.toml` — browse sections, edit values with type-aware prompts (toggles for booleans, pickers for enums, validated text for numbers), and manage SSH tunnel patterns without hand-editing the file. Changes are saved immediately, preserving the documented config format.

```
> \config
? Configuration — select a section:
❯ Display settings          (limit=100, expanded=off)
  Pager                     (enabled, less -R)
  Features                  (autocomplete=on, explain=off)
  Timeouts                  (query=30s, metadata=10s)
  Vault credential cache    (cache=on)
  Vector display            (mode=truncated)
  Complex data display      (mode=truncated)
  AI assistant              (disabled, model=claude-sonnet-4-6)
  Logging                   (level=info)
  History                   (per-session=on)
  SSH tunnel patterns       (2 patterns)
  Open config.toml in $EDITOR
```

The **SSH tunnel patterns** submenu lists configured patterns and offers:

- **Add / Edit / Remove** — prompts validate that the regex compiles and the target parses (`[user[:password]@]host[:port]`; backtick command substitution is accepted without being executed)
- **Test a hostname** — shows which pattern(s) match a hostname and optionally resolves the tunnel target (asks before executing backtick commands)

In non-interactive contexts (piped output, `-c` command mode), `\config` prints the read-only summary instead of opening the menu.

#### `\config get` / `\config set` - Scriptable Access

```sql
-- Print every key (passwords in tunnel targets are sanitized)
\config get

-- Print a single value (bare, script-friendly)
\config get logging.level

-- Set a value (the value is the rest of the line — spaces allowed)
\config set logging.level debug
\config set pager_command less -RFX

-- Clear an optional value
\config set ai.endpoint ""
```

Unknown keys suggest the closest matches (`Did you mean: logging.level?`), and values are validated per field: booleans accept `true/false`, `on/off`, `yes/no`, `1/0`; enums list their valid options on error; numbers are range-checked. Display-related changes apply immediately; others note `(takes effect next session)`.

#### `\config edit` - Edit in $EDITOR

Opens `config.toml` in `$EDITOR` (falling back to vim/nano), then reloads the configuration and re-applies runtime settings when the editor closes.

#### `dbcrust config` - CLI Access Without a Connection

The same functionality is available from the shell, with no database connection — useful for adjusting tunnel patterns *before* connecting:

```bash
dbcrust config                          # interactive menu
dbcrust config show                     # read-only summary
dbcrust config get logging.level
dbcrust config set default_limit 50
dbcrust config edit                     # open in $EDITOR
```

Note: a relative SQLite file literally named `config` must be opened as `sqlite://config`.

#### `dbcrust secrets` - Secret Store, Audit and Migration

Inspect and manage saved passwords, AI keys and tokens, with no database connection and without ever printing a value (see [Secret Storage](/dbcrust/user-guide/secret-storage/)):

```bash
dbcrust secrets status [-o json]      # backend, lock state, record counts, index drift
dbcrust secrets audit [-o json]       # scan known locations; exit 1 on high-severity findings
dbcrust secrets migrate [--dry-run] [--yes]   # move legacy .dbcrust / ai_keys.enc / session secrets
dbcrust secrets unlock                # Linux file backend: passphrase once per login session
dbcrust secrets lock                  # forget the cached unlock key
dbcrust secrets delete <id> [--yes]   # e.g. ai:openai, conn:postgresql:alice@db:5432/app
```

Exit codes: `0` ok · `1` audit found high-severity items / an operation failed · `2` cannot run here (non-interactive, unknown id, locked store).

#### `dbcrust broker` - Credential Broker for AI Agents

The broker holds database credentials so agents never see them; agents reach it through the credential-free `dbcrust-agent` client over a Unix socket. No database connection is needed to run these commands (Unix only; Windows reports "not supported yet"):

```bash
dbcrust broker enroll <alias> <url> [--allow-writes] [--max-rows N] [--timeout SECS] [--max-bytes N] [--description TEXT]
dbcrust broker serve [--mode user|service] [--state-dir PATH] [--socket PATH]
dbcrust broker list [-o json]         # aliases and their policy, never credentials
dbcrust broker policy <alias> [--max-rows N] [--timeout SECS] [--max-bytes N] [--read-only]
dbcrust broker revoke <alias>
dbcrust broker status [-o json]       # mode, state, whether a broker answers on the socket
```

The enrollment URL must not contain a password: it is asked for interactively (never from arguments, the environment or a pipe; SQLite needs none). Aliases are read-only by default, DDL/DCL/admin statements are always refused, and `policy` can only tighten — loosening needs `enroll` again. Exit codes: `0` ok · `1` failure · `2` cannot be done as asked (invalid or forbidden input, no terminal).

### Display Commands

#### `\x` - Toggle Expanded Display

Switches between table and expanded (vertical) display formats.

```sql
\x
```

**Before (table format):**
```
╭────┬──────────┬──────────────────────╮
│ id │ name     │ email                │
├────┼──────────┼──────────────────────┤
│ 1  │ John Doe │ john@example.com     │
╰────┴──────────┴──────────────────────╯
```

**After (expanded format):**
```
-[ RECORD 1 ]----------
id    | 1
name  | John Doe
email | john@example.com
```

#### `\e` - Toggle EXPLAIN Mode

Enables or disables automatic EXPLAIN for all queries.

```sql
\e  -- Enable EXPLAIN mode

SELECT * FROM users WHERE email = 'john@example.com';
```

**Output with EXPLAIN enabled:**
```
○ Execution Time: 0.89 ms
○ Planning Time: 0.12 ms

Index Scan using email_idx on users
│ Index Cond: (email = 'john@example.com'::text)
│ ○ Cost: 0.29..8.31 ○ Rows: 1 ○ Width: 156
└─ Returns: id, name, email, created_at, status

╭────┬──────────┬──────────────────────╮
│ id │ name     │ email                │
├────┼──────────┼──────────────────────┤
│ 1  │ John Doe │ john@example.com     │
╰────┴──────────┴──────────────────────╯
```

#### `\ecopy` - Copy EXPLAIN to Clipboard

Copies the last EXPLAIN plan in JSON format to your clipboard.

```sql
\ecopy
```

**Output:**
```
EXPLAIN plan copied to clipboard (JSON format)
```

#### `\cs` - Toggle Column Selection Mode

Enables or disables interactive column selection for all queries. When enabled, all queries will prompt for column selection regardless of the number of columns.

```sql
\cs  -- Toggle column selection mode on/off
```

**Output:**
```
Column selection is now enabled.
```

:::note[Auto-Trigger vs Manual Mode]
- **Auto-Trigger**: Column selection appears automatically when queries return more than the configured threshold (default: 10 columns)
- **Manual Mode** (`\cs` enabled): Column selection appears for ALL queries, regardless of column count
:::

#### `\csthreshold <number>` - Set Column Selection Threshold

Configures the number of columns that triggers automatic column selection. This setting is saved to your configuration file.

```sql
-- Set threshold to 15 columns
\csthreshold 15

-- Set threshold to 5 columns for detailed work
\csthreshold 5
```

**Output:**
```
Column selection threshold set to: 15
```

**Default threshold:** 10 columns

#### Interactive Column Selection Interface

When column selection is triggered (either automatically or via `\cs` mode), an interactive interface appears:

**Features:**
- **Visual Selection**: Checkbox-style interface with arrow key navigation
- **Multi-Select**: Use spacebar to select/deselect multiple columns
- **Keyboard Controls**:
  - ↑/↓ Arrow keys: Navigate between columns
  - Space: Toggle column selection
  - Enter: Confirm selection and show results
  - **Ctrl+C: Abort query and return to prompt** (doesn't exit DBCrust)

**Example Usage:**
```sql
-- This query has 11 columns, exceeds default threshold of 10
SELECT * FROM users_detailed;
```

**Interactive Interface:**
```
? Select columns to display:
❯ ◯ id
  ◯ username
  ◯ email
  ◯ first_name
  ◯ last_name
  ◯ created_at
  ◯ updated_at
  ◯ last_login
  ◯ is_active
  ◯ phone
  ◯ address
[↑↓ to move, space to select, enter to confirm, ctrl+c to abort]
```

After selection (e.g., selecting id, username, email):
```
Showing 3 of 11 columns
╭────┬──────────┬──────────────────────╮
│ id │ username │ email                │
├────┼──────────┼──────────────────────┤
│ 1  │ john_doe │ john@example.com     │
│ 2  │ jane_doe │ jane@example.com     │
╰────┴──────────┴──────────────────────╯
```

#### Session Persistence

Column selections are automatically remembered during your session:

**Behavior:**
- Selections saved per table structure (based on column names)
- Subsequent queries on same table use saved selection automatically
- Persists until you clear selections or reset views

**Example:**
```sql
-- First time: interactive selection appears
SELECT * FROM users_detailed;
-- [Select id, username, email]

-- Second time: uses saved selection automatically
SELECT * FROM users_detailed WHERE created_at > '2024-01-01';
-- Shows only id, username, email columns
```

#### `\clrcs` - Clear Column Selections

Removes all saved column selections, returning to fresh selection state for all tables.

```sql
\clrcs
```

**Output:**
```
Column views cleared.
```

After clearing, the next query on any table will prompt for column selection again.

#### `\resetview` - Reset All View Settings

Resets all display settings to defaults, including:
- Column selections (clears all saved selections)
- Expanded display mode (`\x`)
- EXPLAIN mode (`\e`)

```sql
\resetview
```

**Output:**
```
View settings reset to defaults.
```

### File Operations

#### `\w <filename>` - Write Script to File

Saves the last executed query or script to a file.

```sql
-- Execute a query
SELECT * FROM users WHERE created_at > '2024-01-01';

-- Save it to file
\w recent_users.sql
```

**Output:**
```
Script written to 'recent_users.sql' (156 bytes)
```

#### `\i <filename>` - Execute SQL File

Loads and executes SQL commands from a file.

```sql
\i setup_tables.sql
```

**File contents (`setup_tables.sql`):**
```sql
CREATE TABLE IF NOT EXISTS users (
    id SERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    email VARCHAR(255) UNIQUE NOT NULL,
    created_at TIMESTAMP DEFAULT NOW()
);

INSERT INTO users (name, email) VALUES
('Alice Johnson', 'alice@example.com'),
('Bob Smith', 'bob@example.com');
```

**Output:**
```
Executing setup_tables.sql...
CREATE TABLE
INSERT 0 2
Script execution completed successfully.
```

#### `\ed` - External Editor

Opens your default editor to write or edit a query.

```sql
\ed
```

**Process:**
1. Opens `$EDITOR` (vim, nano, code, etc.)
2. Edit your query
3. Save and close
4. Script is loaded and ready - press Enter to execute

**Editor integration:**
```bash
# Set preferred editor
export EDITOR="code --wait"  # VS Code
export EDITOR="vim"          # Vim
export EDITOR="nano"         # Nano
```

**Workflow tip:** After using `\ed` or `\i`, press Enter on an empty line to re-execute the last loaded script.

### Named Queries

DBCrust provides a powerful scoped named query system that allows you to organize queries by visibility scope: **global**, **database-type specific**, or **session-local**.

#### Query Scopes

**Global Scope** - Available across all database connections and sessions
**Database-Type Scope** - Available only for specific database types (PostgreSQL, MySQL, SQLite)
**Session-Local Scope** - Available only for the current database session (host+port+database+user)

#### `\n` - List Named Queries

Shows all named queries available in the current context, with scope indicators.

```sql
\n
```

**Output:**
```
Named queries:
  active_users     [global]     - SELECT * FROM users WHERE status = 'active'
  pg_stats         [postgres]   - SELECT * FROM pg_stat_activity
  daily_summary    [session]    - SELECT DATE(created_at), COUNT(*) FROM orders
  user_report      [global]     - SELECT u.*, COUNT(o.id) FROM users u LEFT JOIN orders o ON u.id = o.user_id
```

**Scope Priority:** Session-local queries take precedence over database-type queries, which take precedence over global queries when names conflict.

#### `\ns [--scope] <name> <query> [--scope]` - Save Named Query with Scope

Saves a query with a name and optional scope specification. Supports parameter substitution.

**Scope Options:**
- `-g` / `--global` - Available for all database connections
- `--postgres` - Available only for PostgreSQL connections
- `--mysql` - Available only for MySQL connections
- `--sqlite` - Available only for SQLite connections
- No flag (default) - Session-local scope (current database session only)

Scope flags can be placed before the name, between the name and query, or after the query.

**Basic Examples:**
```sql
-- Session-local query (default)
\ns active_users SELECT * FROM users WHERE status = 'active'

-- Global query - flag before name (recommended)
\ns --global count_all SELECT COUNT(*) FROM $1

-- Global query - flag after query (also works)
\ns count_all SELECT COUNT(*) FROM $1 --global

-- PostgreSQL-specific query
\ns --postgres pg_activity SELECT * FROM pg_stat_activity

-- MySQL-specific query
\ns --mysql mysql_status SHOW GLOBAL STATUS LIKE 'Connections'

-- SQLite-specific query
\ns --sqlite sqlite_tables SELECT name FROM sqlite_master WHERE type='table'
```

**Parameter Substitution:**
```sql
-- Single parameter
\ns --global user_by_id SELECT * FROM users WHERE id = $1

-- Multiple parameters
\ns user_orders SELECT * FROM orders WHERE user_id = $1 AND status = '$2'

-- All remaining parameters (space-separated)
\ns --global search_users SELECT * FROM users WHERE name ILIKE '%$*%'

-- All remaining parameters (single string)
\ns full_search SELECT * FROM users WHERE CONCAT(first_name, ' ', last_name) ILIKE '%$@%'
```

**Advanced Scope Examples:**
```sql
-- Database-type specific reporting queries
\ns --postgres pg_table_sizes SELECT schemaname, tablename, pg_size_pretty(pg_total_relation_size(schemaname||'.'||tablename)) as size FROM pg_tables

\ns --mysql mysql_table_info SELECT table_name, table_rows, data_length FROM information_schema.tables WHERE table_schema = DATABASE()

-- Global utility queries
\ns --global today_records SELECT * FROM $1 WHERE DATE(created_at) = CURRENT_DATE

-- Session-specific queries (no flag needed)
\ns my_analysis SELECT customer_id, SUM(amount) FROM local_sales_data GROUP BY customer_id
```

**Query Execution:**
```sql
-- Execute named queries with parameters
active_users
user_by_id 123
user_orders 123 completed
search_users John Doe
is_django_migration_applied "accounts_core" "001"   -- quotes keep an argument with spaces together
pg_table_sizes
```

Arguments are split on spaces; `"…"` and `'…'` group words, and a trailing `;` is ignored. A parameter inside quotes in the saved SQL (`'$2'`) receives the argument as a value (quotes removed, escaped for the quote around it); a bare parameter (`$1`) receives it as typed. A parameter in a comment or a dollar-quoted body is text. Giving too few or too many arguments is an error and nothing runs, for example `is_applied needs 2 arguments, got 1. Usage: is_applied <$1> <$2>`. The desktop app runs the same calls (see [the desktop app](/dbcrust/user-guide/gui/#saved-queries)).

**Save Confirmation:**
```
Named query 'active_users' saved successfully (scope: session-local).
Named query 'pg_activity' saved successfully (scope: postgres).
Named query 'count_all' saved successfully (scope: global).
```

#### `\nd <name>` - Delete Named Query

Removes a named query from the current context. Automatically detects the scope of the query to delete.

```sql
\nd active_users
```

**Output:**
```
Named query 'active_users' deleted successfully (scope: session-local).
```

**Scope Resolution:** When deleting, DBCrust follows the same priority order as execution - it will delete the session-local query first, then database-type, then global if multiple queries exist with the same name.

#### Practical Usage Patterns

**Development Workflow:**
```sql
-- Create session-specific analysis queries during development
\ns debug_orders SELECT * FROM orders WHERE created_at > '2024-01-01' AND status = 'pending'

-- Create global utilities for reuse across projects
\ns --global table_info SELECT table_name, table_rows FROM information_schema.tables WHERE table_schema = '$1'

-- Create database-specific maintenance queries
\ns --postgres pg_vacuum_analyze VACUUM ANALYZE $1
```

**Team Collaboration:**
```sql
-- Global queries shared across team
\ns --global daily_metrics SELECT DATE(created_at), COUNT(*), AVG(amount) FROM orders WHERE created_at >= CURRENT_DATE - INTERVAL '7 days' GROUP BY DATE(created_at)

-- Database-specific performance queries
\ns --postgres pg_slow_queries SELECT query, calls, total_time, mean_time FROM pg_stat_statements ORDER BY mean_time DESC LIMIT 10
```

**Multi-Database Projects:**
```sql
-- PostgreSQL analytics
\ns --postgres user_engagement SELECT user_id, COUNT(*) as actions FROM user_events WHERE created_at > $1 GROUP BY user_id

-- MySQL equivalent
\ns --mysql user_engagement SELECT user_id, COUNT(*) as actions FROM user_events WHERE created_at > '$1' GROUP BY user_id

-- Global fallback
\ns --global simple_count SELECT COUNT(*) FROM $1
```

#### Autocomplete Support

The named query system provides intelligent autocomplete:

**Query Name Completion:**
```sql
\n act[TAB]          -- Shows: active_users
\ns my_qu[TAB]       -- Shows existing query names for overwriting
\nd debug[TAB]       -- Shows: debug_orders
```

**Scope Flag Completion:**
```sql
\ns --glo[TAB]                     -- Shows: --global (at start)
\ns myquery SELECT 1 --post[TAB]   -- Shows: --postgres (at end)
```

**SQL Completion:**
```sql
\ns myquery SELE[TAB]              -- Shows: SELECT, SELECT *, etc.
\ns myquery SELECT * FROM use[TAB]  -- Shows: users table
```

#### Storage and Migration

Named queries are stored separately by scope:
- **Global**: Available across all sessions and database types
- **Database-type**: Available for all sessions of that database type
- **Session-local**: Available only for the specific database session

**Storage Location:** `~/.config/dbcrust/named_queries.toml`

**Migration:** Existing named queries from older versions are automatically migrated to the new scoped system as global queries during the first run.

### Session Management

#### `\s [name]` - List or Connect to Sessions

Without arguments, lists all saved sessions. With a session name, connects to that session.

```sql
-- List all saved sessions
\s
```

**Output:**
```
Saved Sessions:
  production - PostgreSQL postgres@prod.db.com:5432/myapp
  staging - PostgreSQL postgres@staging.db.com:5432/myapp_staging
  local_mysql - MySQL root@localhost:3306/testdb
  analytics - SQLite /data/analytics.db

Use 'session://<name>' to connect via command line
```

```sql
-- Connect to a saved session
\s production
```

**Output:**
```
🔗 Connecting to saved session 'production'...
Connected to session 'production'.
```

`\s <name>` opens the saved session as a new connection, so it can switch to a
different database engine (a PostgreSQL session to a SQLite file, for example).
The session's saved SSH tunnel, password command and Vault role are honoured, and
`--read-only`, the output format and the row limit keep applying, and so do the display toggles you set during the run (`\x`, `\e`, `\ev`, `\cs`, column views). The prompt,
completion and per-connection history follow the new connection, and any pending
`\ed`/`\i` script and AI conversation are dropped.

If the session does not exist, is cancelled, needs a feature this build lacks or
cannot connect, the **current connection stays active and unchanged** and the
error is printed (without credentials). With `-c '\s name' -c '…'` the status goes
to stderr, the following commands run on the new database, and a failed switch
stops the remaining commands with a non-zero exit code (3) so nothing runs on the
wrong database. Under `-o json`/`-o jsonl` an unknown session or a failed switch prints the same `{"error": {"code": "connection_error", …}}` object (on stderr) as a failed connect.

Switching to the embedded DuckDB file that is already open does nothing (one file cannot be opened twice in a process), and says so; two read-only openings are not affected.

#### `\ss <name> [--password-command <command>]` - Save Session

Saves the current connection as a named session for quick reconnection.

```sql
\ss production
```

For secrets that must be retrieved dynamically, store a password command instead of a password:

```sql
\ss chpprd --password-command vault kv get -mount=secret -field=password preprod/gim/admin/clickhouse/default-user
```

DBCrust runs the command only when reconnecting to the saved session, uses stdout as the password, and trims the trailing newline.

**Output:**
```
Session 'production' saved successfully
```

:::note[Password Security]
Sessions never store passwords in `sessions.toml`. DBCrust integrates with:
- The secret store (OS keychain / passphrase-encrypted file; see [Secret Storage](/dbcrust/user-guide/secret-storage/)) and, read-only, the legacy `.dbcrust` file
- PostgreSQL: `.pgpass` file
- MySQL: `.my.cnf` file
- Saved-session `password_command` for dynamic secret stores
- SQLite: No authentication needed
:::

#### `\sd <name>` - Delete Session

Removes a saved session.

```sql
\sd old_staging
```

**Output:**
```
Deleted session 'old_staging'
```

### Connection History

#### `\r` - List Recent Connections

Shows your recent connection history with full URLs (excluding passwords).

```sql
\r
```

**Output:**
```
Recent Connections:
  [1] ✓ docker://postgres@myapp-postgres/myapp_dev - 2024-01-15 14:22 (PostgreSQL)
  [2] ✓ postgres://user@localhost:5432/testdb - 2024-01-15 14:15 (PostgreSQL)
  [3] ✗ mysql://root@badhost:3306/db - 2024-01-15 14:10 (MySQL)
  [4] ✓ sqlite:///home/user/data.db - 2024-01-15 13:55 (SQLite)

Use 'recent://' to interactively select and connect to a recent connection
```

:::tip[Connection Status]
- ✓ = Successful connection
- ✗ = Failed connection attempt
:::

#### `\rc` - Clear Recent Connections

Clears all connection history.

```sql
\rc
```

**Output:**
```
Cleared all recent connections
Configuration saved
```

### Vault Management

DBCrust provides intelligent caching for HashiCorp Vault dynamic credentials to improve performance and reduce Vault API calls.

#### `\vc` - Show Vault Credential Cache Status

Displays all cached Vault credentials with their expiration status and remaining TTL.

```sql
\vc
```

**Output:**
```
Vault credential cache status (showing 2 entries):
  database/myapp-prod/readonly (v-user-prod--ABC123-1234567890) - 0h58m remaining - VALID
  database/myapp-dev/admin (v-user-dev--XYZ789-9876543210) - 0h02m remaining - EXPIRES SOON
```

**Status indicators:**
- **VALID**: Credentials have sufficient TTL remaining
- **EXPIRES SOON**: Credentials below renewal threshold (default: 25% of original TTL)
- **EXPIRED**: Credentials past expiration time (automatically cleaned up)

#### `\vcc` - Clear Vault Credential Cache

Removes all cached vault credentials, forcing fresh authentication on next vault:// connection.

```sql
\vcc
```

**Output:**
```
Cleared all cached vault credentials (2 entries removed)
```

:::caution[Cache Clearing]
This forces all subsequent Vault connections to fetch fresh credentials from Vault, which may impact performance and increase Vault API usage.
:::

#### `\vcr [role]` - Refresh Vault Credentials

With a role, forces **one** fresh issuance for that cached role, even if its cached credentials are still valid. Without an argument, reloads the cache from `vault_credentials.enc` (useful after another DBCrust process updated it); nothing is requested from Vault.

```sql
-- Reload the cache from disk (no Vault request)
\vcr

-- Force fresh credentials for one cached role
\vcr reader

-- The full cache key, when the role name is ambiguous
\vcr database/orders/reader
```

The role must already be in the cache (see `\vc`); the argument is the role name or the full key `mount/database/role` shown by `\vc`. If a role name matches several entries, DBCrust lists the candidates and changes nothing. Only the selected entry is replaced, other entries are left untouched. The command needs Vault authentication like a normal connection and is refused when `vault_credential_cache_enabled` is off. The old entry stays if the request, the lease or the write fails.

**Output:**
```
Refreshed Vault credentials for database/orders/reader (valid for 1h00m).
```

The credentials themselves are never printed. Connections that are already open keep the credentials they were opened with; the refreshed entry is used by the next connection.

**Use cases:**
- Get a fresh lease before a long-running operation
- Replace credentials that are near expiration without clearing the whole cache
- Update credentials after Vault policy changes

#### `\vce` - Show Expired Vault Credentials

Lists vault credentials that have expired but haven't been cleaned up yet.

```sql
\vce
```

**Output:**
```
Expired vault credentials (1 entry):
  database/myapp-staging/readonly - expired 0h15m ago
```

:::note[Automatic Cleanup]
Expired credentials are automatically removed during normal cache operations. This command is mainly useful for troubleshooting.
:::

#### Vault Credential Caching Behavior

**Automatic Caching:**
- Credentials are automatically cached when using `vault://` URLs
- Cache persists between DBCrust sessions
- Stored in encrypted file: `~/.config/dbcrust/vault_credentials.enc`

**Cache Validation:**
- Credentials are checked for expiration before use
- TTL threshold prevents using credentials that expire soon (default: 5 minutes minimum)
- Automatic cleanup removes expired credentials

**Security Features:**
- All cached credentials are encrypted using AES-256-GCM
- Encryption key derived from your Vault token
- Cache automatically invalidated if Vault token changes

**Configuration:**
```toml
# ~/.config/dbcrust/config.toml
vault_credential_cache_enabled = true          # Enable/disable caching
vault_cache_renewal_threshold = 0.25           # Renew when 25% TTL remaining
vault_cache_min_ttl_seconds = 300              # Minimum 5 minutes required
```

#### Example Workflow

```sql
-- First connection: fetches and caches credentials
dbcrust vault://readonly@database/myapp-prod

-- Check cache status
\vc
-- Output: database/myapp-prod/readonly (v-user--ABC123-1234567890) - 0h59m remaining - VALID

-- Reconnect quickly using cached credentials
dbcrust vault://readonly@database/myapp-prod
-- Uses cached credentials, no Vault API call

-- Force refresh if needed
\vcr readonly

-- Clear cache when done
\vcc
```

### MongoDB Operations

DBCrust provides comprehensive MongoDB support with both native MongoDB commands and familiar SQL-like syntax for database and collection management.

#### SQL Database Management Commands

MongoDB database and collection operations can be performed using familiar SQL syntax:

**Database Operations:**

```sql
-- Create a new database
CREATE DATABASE analytics;

-- Drop an existing database
DROP DATABASE old_analytics;
```

**Collection Operations:**

```sql
-- Create a new collection
CREATE COLLECTION user_profiles;

-- Drop an existing collection
DROP COLLECTION temp_data;
```

:::tip[MongoDB Database Creation]
MongoDB creates databases implicitly when you first create a collection. The `CREATE DATABASE` command creates a temporary collection to initialize the database and then removes it.
:::

#### `\collections` - List Collections

Lists the collections of the current MongoDB database, sorted, without the `system.*` ones.

```sql
\collections
```

**Output:**
```
╭─────────────────╮
│ Collection Name │
├─────────────────┤
│ orders          │
│ products        │
│ sessions        │
│ users           │
╰─────────────────╯
```

#### `\dc <collection>` - Describe Collection

Shows the structure and sample documents from a MongoDB collection.

```sql
\dc users
```

**Output:**
```
Collection: users
Sample Documents: 3

Field Structure:
╭─────────────────┬──────────────┬──────────────╮
│ Field           │ Type         │ Sample Value │
├─────────────────┼──────────────┼──────────────┤
│ _id             │ ObjectId     │ 507f1f77... │
│ email           │ String       │ user@email.com │
│ name            │ String       │ John Doe     │
│ active          │ Boolean      │ true         │
│ created_at      │ DateTime     │ 2024-01-15   │
╰─────────────────┴──────────────┴──────────────╯
```

#### MongoDB-Specific Commands

**`\dmi` - List MongoDB Indexes:**

```sql
\dmi
```

Shows the indexes of every collection in the current database (collection, index name, keys), except the default `_id_` index. If the indexes of any collection cannot be read (for example a missing `listIndexes` privilege) the command fails with that collection's name instead of leaving it out of the list.

**`\cmi` / `\ddmi` - Create / Drop Index:** `\cmi <collection> <field> [desc|text|hash]`
creates a single-field index and prints its name (`email_1`, `email_-1`, `bio_text`,
`email_hashed`); `\ddmi <collection> <index>` drops one by name. Both use the driver's
index API, refuse a missing collection or index, and are disabled with `--read-only`.
Other index kinds (compound, unique, TTL) need `mongosh`.

**`\find <collection> [filter] [projection] [limit]` - Find:**

```sql
\find users {"active": true, "age": {"$gte": 18}}
\find products {"category": "electronics"} {"name": 1, "price": 1} 20
```

The filter and projection are JSON objects (spaces allowed), the limit a positive
integer. A limit of `0`, a third object or leftover text is rejected before anything
is sent. See the [MongoDB guide](/dbcrust/user-guide/mongodb/#shell-commands) for the
`db.<collection>.find(…).sort().skip().limit()` form.

**`\search <collection> <term>` - Text Search:**

```sql
-- Search for documents containing specific terms
\search articles "mongodb tutorial"

-- Search with multiple terms
\search products "wireless bluetooth"
```

#### Advanced MongoDB Queries

DBCrust translates a defined subset of `SELECT` (fields, `WHERE`, `ORDER BY`, `LIMIT`/`OFFSET`) to a MongoDB `find` and rejects anything else with an error (see the [MongoDB guide](/dbcrust/user-guide/mongodb/#-sql-to-mongodb-query-translation)):

**LIKE Pattern Matching:**

```sql
-- SQL LIKE translates to MongoDB $regex
SELECT * FROM users WHERE name LIKE 'John%';
-- → MongoDB: {"name": {"$regex": "^John.*$", "$options": "is"}}
```

**IN Operator:**

```sql
-- SQL IN translates to MongoDB $in
SELECT * FROM orders WHERE status IN ('pending', 'processing');
-- → MongoDB: {"status": {"$in": ["pending", "processing"]}}
```

**OR Conditions:**

```sql
-- SQL OR translates to MongoDB $or
SELECT * FROM users WHERE age > 18 OR verified = true;
-- → MongoDB: {"$or": [{"age": {"$gt": 18}}, {"verified": true}]}
```

**BETWEEN Ranges:**

```sql
-- SQL BETWEEN translates to MongoDB $gte + $lte
SELECT * FROM products WHERE price BETWEEN 10 AND 100;
-- → MongoDB: {"price": {"$gte": 10, "$lte": 100}}
```

**NULL Handling:**

```sql
-- SQL IS NULL/IS NOT NULL translates to MongoDB $exists
SELECT * FROM users WHERE email IS NOT NULL;
-- → MongoDB: {"email": {"$exists": true, "$ne": null}}
```

#### MongoDB Workflow Example

```sql
-- Connect to MongoDB
dbcrust mongodb://localhost:27017/myapp

-- List collections
\collections

-- Examine a collection structure
\dc users

-- Query with advanced filtering
SELECT * FROM users
WHERE name LIKE 'John%'
  AND age BETWEEN 18 AND 65
  AND status IN ('active', 'verified');

-- Create collection with SQL syntax
CREATE COLLECTION user_sessions;

-- Drop collection when no longer needed
DROP COLLECTION temp_analytics;

-- Create index for better performance
\cmi users email

-- Perform text search
\search users "john developer"
```

## 💡 Advanced Usage Patterns

### Combining Commands

```sql
-- Switch database and list tables
\c analytics
\dt

-- Enable EXPLAIN and run query
\e
SELECT COUNT(*) FROM large_table;

-- Save result and write to file
\w large_table_count.sql
```

### Scripting Workflows

```sql
-- Create a setup script
\ed

-- In editor, write:
-- \c development
-- \i create_tables.sql
-- \i seed_data.sql
-- \dt

-- Save and execute automatically
```

### Query Development

```sql
-- Start with simple query
SELECT * FROM users LIMIT 5;

-- Refine in editor
\ed

-- Save final version
\w final_user_report.sql

-- Create named query for reuse
\ns user_report SELECT u.*, COUNT(o.id) as order_count FROM users u LEFT JOIN orders o ON u.id = o.user_id GROUP BY u.id
```

## 🚀 Pro Tips

:::tip[Command History]

All backslash commands are saved in your command history and can be recalled with ↑/↓ arrows or Ctrl+R search.
:::

:::tip[Tab Completion]

Most commands support tab completion:

```sql
\d us[TAB]  -- Completes to table names starting with 'us'
\ns my[TAB] -- Completes to existing named query names
```
:::

:::tip[Command Aliases]

Some commands have shorter aliases:

```sql
\? = \h = \help
```
:::

:::tip[File Paths]

File commands support both absolute and relative paths:

```sql
\i /home/user/scripts/setup.sql     -- Absolute
\i ../migrations/001_create.sql     -- Relative
\w ~/backups/current_query.sql      -- Home directory
```
:::

:::tip[Column Selection Shortcuts]

Efficient column selection workflows:

```sql
-- Temporarily adjust threshold for current session
\csthreshold 5          -- Lower threshold for detailed analysis

-- Enable manual mode for exploration
\cs                     -- Now all queries show column selection

-- Clear and reset when done
\clrcs                  -- Clear saved selections
\cs                     -- Disable manual mode
\csthreshold 10         -- Reset to default threshold
```
:::
