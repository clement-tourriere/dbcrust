---
title: "Advanced Features Guide"
---

# Advanced Features Guide

DBCrust provides powerful advanced features that go beyond basic database connections. This guide covers named queries, session management, external editor integration, column selection, and other productivity-enhancing capabilities.

## 🔧 Named Queries with Scoping

Save frequently used queries with parameter substitution and intelligent scoping.

### Basic Named Queries

```sql
-- Save a query with parameters
\ns daily_sales SELECT * FROM orders WHERE created_at >= current_date - interval '$1 days';

-- Execute with parameter
daily_sales 7  -- Shows orders from last 7 days
daily_sales 30 -- Shows orders from last 30 days

-- List saved queries
\n
```

### Advanced Parameter Patterns

```sql
-- Multiple parameters with $1, $2, etc.
\ns user_orders SELECT * FROM orders WHERE user_id = $1 AND status = '$2' ORDER BY created_at DESC;

-- Use query
user_orders 123 'completed'

-- Parameter expansion with $* (all parameters)
\ns bulk_update UPDATE products SET category = '$1' WHERE id IN ($*);

-- Use with multiple values
bulk_update electronics 1 2 3 4 5

-- Array-style parameters with $@
\ns product_report SELECT * FROM products WHERE category IN ($@);

-- Use with comma-separated values
product_report 'electronics','books','clothing'
```

### Scoped Named Queries

Scope flags can be placed before the name or after the query.

**Session-local queries (default):**
```sql
-- Only available in current session
\ns session_temp SELECT COUNT(*) FROM temp_analysis_table;
```

**Global queries (available across all databases):**
```sql
-- Available everywhere (flag before name - recommended)
\ns --global connection_info SELECT current_database(), current_user, version()

-- Flag after query also works
\ns connection_info SELECT current_database(), current_user, version() --global
```

**Database-type specific queries:**
```sql
-- Only available for PostgreSQL connections
\ns --postgres pg_stats SELECT schemaname, tablename, n_tup_ins, n_tup_del FROM pg_stat_user_tables

-- Only available for MySQL connections
\ns --mysql mysql_processlist SHOW PROCESSLIST

-- Only available for SQLite connections
\ns --sqlite sqlite_tables SELECT name FROM sqlite_master WHERE type='table'
```

**Check query scoping:**
```sql
\n  -- Shows all queries with scope indicators

-- Output:
-- Named queries:
--   daily_sales      [session]    - SELECT * FROM orders WHERE...
--   connection_info  [global]     - SELECT current_database()...
--   pg_stats         [postgres]   - SELECT schemaname, tablename...
```

## 📄 External Editor Integration

Use your favorite editor for complex queries.

### Basic Editor Usage

```sql
-- Open query in external editor
\ed

-- Edit, save, and close - query executes automatically
-- Empty Enter key executes the last edited query
```

### Editor Configuration

DBCrust uses your `$EDITOR` environment variable:

```bash
# VS Code (waits for editor to close)
export EDITOR="code --wait"

# Vim
export EDITOR="vim"

# Nano
export EDITOR="nano"

# Sublime Text
export EDITOR="subl --wait"

# Emacs
export EDITOR="emacs"
```

### Advanced Editor Features

**Syntax highlighting:** DBCrust creates temporary `.sql` files, so your editor provides SQL syntax highlighting automatically.

**Query templates:**
```sql
-- Use \ed with existing query to edit it
SELECT * FROM users WHERE status = 'active';
\ed  -- Opens editor with above query pre-loaded
```

**Multi-statement scripts:**
```sql
-- Editor supports multiple statements
BEGIN;
UPDATE users SET last_login = NOW() WHERE id = 123;
INSERT INTO user_activity (user_id, activity) VALUES (123, 'login');
COMMIT;
```

## 📊 Intelligent Column Selection

Handle wide result sets with interactive column selection.

### Automatic Column Selection

```toml
# ~/.config/dbcrust/config.toml
column_selection_threshold = 10  # Auto-trigger when >10 columns
column_selection_default_all = false  # Opt-in selection behavior
```

**Behavior:**
- Queries returning more columns than threshold show selection interface
- Use arrow keys to navigate, Space to select/deselect, Enter to confirm
- Ctrl+C returns to REPL without executing query

### Manual Column Selection

```sql
-- Force column selection for any query
\cs

-- Now all queries show column selection interface
SELECT * FROM users;  -- Shows column selection even for few columns

-- Toggle off
\cs
```

### Column Selection Commands

```sql
-- Set threshold dynamically
\csthreshold 15  -- Changes threshold to 15 columns

-- Clear saved column selections
\clrcs

-- Reset all view settings
\resetview
```

### Session Persistence

Column selections are remembered per table structure:

```sql
-- First query on 'users' table - shows selection interface
SELECT * FROM users;
-- Select: id, name, email (deselect others)

-- Later query on same table structure - uses saved selection
SELECT * FROM users WHERE active = true;
-- Automatically shows only: id, name, email

-- Different table structure - new selection
SELECT u.id, u.name, p.title FROM users u JOIN posts p ON u.id = p.author_id;
-- Shows new selection interface (different columns)
```

## 💾 Session Management

Save and reuse database connections.

### Basic Session Management

```sql
-- Save current connection as session
\ss production_db

-- Save with a dynamic password command
\ss chpprd --password-command vault kv get -mount=secret -field=password preprod/gim/admin/clickhouse/default-user

-- List saved sessions
\s

-- Connect to saved session
\s production_db

-- Delete saved session
\sd old_session
```

### Session URL Scheme

```bash
# Connect via command line
dbcrust session://production_db

# Interactive session selection
dbcrust session://
```

### Session Configuration

Sessions store connection parameters (not passwords):

```toml
# ~/.config/dbcrust/sessions.toml

[sessions.production]
host = "prod.example.com"
port = 5432
user = "app_user"
dbname = "myapp_prod"
database_type = "PostgreSQL"

# Optional dynamic password retrieval command.
[sessions.production.options]
password_command = "vault kv get -mount=secret -field=password prod/db/app_user"
```

### Password Integration

Sessions integrate with credential stores and dynamic password commands:

```bash
# PostgreSQL: Uses ~/.pgpass
prod.example.com:5432:myapp_prod:app_user:secret_password

# MySQL: Uses ~/.my.cnf
[client]
host=analytics.company.com
user=analyst
password=analyst_password
```

## 🕐 Connection History

Automatic tracking of recent database connections.

### Recent Connection Features

```sql
-- List recent connections
\r

-- Clear connection history
\rc
```

### Recent URL Scheme

```bash
# Interactive recent connection selection
dbcrust recent://
```

## 🎨 Output Formatting & Display

Customize how query results are displayed.

### Display Modes

```sql
-- Toggle expanded display (vertical layout)
\x

-- Before (horizontal):
-- | id | name        | email                |
-- |----|-------------|----------------------|
-- | 1  | John Smith  | john@example.com     |

-- After (vertical):
-- -[ RECORD 1 ]-------------------
-- id    | 1
-- name  | John Smith
-- email | john@example.com
```

### EXPLAIN Mode

```sql
-- Toggle EXPLAIN mode
\e

-- Now all queries show execution plans
SELECT * FROM users WHERE email = 'user@example.com';

-- Output includes:
-- ○ Execution Time: 1.23 ms • Planning Time: 0.15 ms
-- Index Scan
-- │ Optimized lookup using email_idx
-- │ ○ Duration: 0.96 ms • Cost: 4 • Rows: 1
-- └► id • name • email • created_at
```

### Copy to Clipboard

```sql
-- Copy EXPLAIN output to clipboard
\ecopy
```

## 🎯 Complex Data Display

Intelligent formatting for JSON, arrays, vectors, and other complex data types.

### Automatic Data Type Detection

DBCrust automatically detects and formats complex data types:

```sql
-- PostgreSQL JSON/JSONB with syntax highlighting
SELECT user_profile FROM users WHERE id = 1;
-- {"name": "John", "settings": {"theme": "dark"}, "tags": ["admin", "power_user"]}

-- PostgreSQL arrays with proper formatting
SELECT tags FROM posts WHERE published = true;
-- {technology, programming, rust, database}

-- Geographic data (GeoJSON) with coordinate summaries
SELECT location FROM stores;
-- GeoJSON Point: [-122.419, 37.775] (San Francisco, CA)

-- Vector data (pgvector extension)
SELECT embedding FROM documents WHERE title = 'Machine Learning Basics';
-- Vector[384]: [0.123, -0.456, 0.789, ...] (similarity search ready)
```

### Display Modes

Configure how complex data is displayed:

```toml
# ~/.config/dbcrust/config.toml
[complex_display]
display_mode = "truncated"          # Options: "full", "truncated", "summary", "viz"
truncation_length = 8               # Characters shown in truncated mode
show_metadata = true                # Display type information
```

**Display Mode Examples:**

**Full Mode** - Shows complete data structure:
```json
{
  "user_id": 12345,
  "preferences": {
    "theme": "dark",
    "notifications": true,
    "language": "en-US"
  },
  "recent_activity": [
    {"action": "login", "timestamp": "2024-01-15T10:30:00Z"},
    {"action": "update_profile", "timestamp": "2024-01-15T10:35:00Z"}
  ]
}
```

**Truncated Mode** - Shows first N characters with ellipsis:
```json
{"user_id": 12345, "preferences": {"theme": "dark"...}} [124 chars]
```

**Summary Mode** - Shows structure overview:
```
JSON Object (3 keys): user_id, preferences, recent_activity
├─ preferences: Object (3 keys)
└─ recent_activity: Array (2 elements)
```

**Visualization Mode** - ASCII art representation:
```
┌─ JSON Object ─┐
│ user_id: 12345│
│ preferences ──┤
│ activity[2] ──┤
└───────────────┘
```

### Intelligent Mode Switching

DBCrust automatically selects the best display mode based on data size:

```toml
[complex_display]
size_threshold = 30                 # Auto-switch modes for data >30 elements
display_mode = "truncated"          # Default mode for small data
```

**Auto-switching behavior:**
- **Small data (≤30 elements)**: Uses configured `display_mode`
- **Large data (>30 elements)**: Automatically switches to more compact modes
- **Very large data (>100 elements)**: Switches to summary mode

These display settings shape what a person sees in tables and the expanded display. `-o json`, `-o jsonl`, `-o csv` and the Python API ignore them and always get the whole value (see [Stability](/dbcrust/reference/stability/#values)).

### Database-Specific Formatting

DBCrust handles different database formats intelligently:

**PostgreSQL:**
```sql
-- Array format detection
SELECT ARRAY[1,2,3]::integer[];     -- Displays as: {1, 2, 3}
SELECT '[1,2,3]'::json;             -- Displays as: [1, 2, 3] (JSON syntax)

-- JSONB with syntax highlighting
SELECT '{"status": "active"}'::jsonb;
-- {
--   "status": "active"  ✓ (formatted with colors)
-- }
```

**MongoDB:**
```javascript
// BSON document formatting
db.users.findOne()
// {
//   "_id": ObjectId("507f1f77bcf86cd799439011"),
//   "name": "John Doe",
//   "settings": {
//     "notifications": true
//   }
// }
```

**ClickHouse:**
```sql
-- Tuple formatting
SELECT (1, 'hello', [1,2,3]) AS complex_tuple;
-- Tuple(3): (1, "hello", [1, 2, 3])
```

### Complex Display Commands

DBCrust follows a **configuration-first philosophy** - most settings are configured via `~/.config/dbcrust/config.toml` with minimal interactive commands for essential runtime control:

```toml
# ~/.config/dbcrust/config.toml - Primary configuration
[complex_display]
display_mode = "truncated"          # full, truncated, summary, viz
truncation_length = 8               # Characters shown in truncated mode
show_metadata = true                # Display type information
json_pretty_print = false           # Compact JSON by default
size_threshold = 30                 # Auto-switch threshold
show_dimensions = true              # Show array dimensions
viz_width = 60                      # Width for visualization mode
max_width = 100                     # Maximum display width
full_elements_per_row = 10          # Elements per row in full mode
full_show_numbers = false           # Show element numbers
```

**Essential Interactive Commands:**

```sql
-- Display mode control
\cd                     -- Show current display mode
\cd full               -- Set to full mode
\cd truncated          -- Set to truncated mode
\cd summary            -- Set to summary mode
\cd viz                -- Set to visualization mode

-- JSON formatting toggle
\cdj                   -- Toggle JSON pretty printing on/off
```

**Configuration-driven approach benefits:**
- Persistent settings across sessions
- Team-shareable configuration files
- Clean command interface (only 2 commands vs many)
- Full control over all display aspects via config

### Performance Considerations

Complex display formatting is optimized for performance:

```toml
[complex_display]
# Performance tuning
max_width = 100                     # Limit display width
size_threshold = 30                 # Smaller threshold = less processing
show_metadata = false               # Disable for faster display
```

**Performance tips:**
- Use `truncated` mode for large datasets
- Set lower `size_threshold` for faster processing
- Disable `show_metadata` for maximum speed
- Use `summary` mode for exploring large JSON structures

### Examples by Data Type

**JSON Analytics:**
```sql
-- E-commerce analytics with complex JSON
SELECT
    order_id,
    customer_data,           -- JSON with nested preferences
    item_details,           -- Array of product objects
    shipping_address        -- GeoJSON location data
FROM orders
WHERE created_at > current_date - interval '1 day';

-- Results automatically formatted:
-- customer_data: {"id": 12345, "tier": "gold", "preferences"...} [234 chars]
-- item_details: Array[3]: [{"sku": "ABC-123", "qty": 2...}]
-- shipping_address: GeoJSON Point: [-74.006, 40.714] (New York, NY)
```

**Machine Learning Vectors:**
```sql
-- Vector similarity search with readable results
SELECT
    title,
    content_summary,
    embedding                -- Vector[1536] from OpenAI embeddings
FROM documents
ORDER BY embedding <-> '[0.1, -0.2, 0.3, ...]'::vector
LIMIT 5;

-- Results show:
-- embedding: Vector[1536]: [0.123, -0.456, 0.789, ...] (cosine similarity ready)
```

**Geographic Analysis:**
```sql
-- Spatial data with intelligent coordinate formatting
SELECT
    store_name,
    location,               -- PostGIS geometry
    service_area           -- GeoJSON polygon
FROM retail_locations
WHERE ST_DWithin(location, ST_Point(-122.4194, 37.7749), 1000);

-- Results show:
-- location: POINT(-122.4194 37.7749) → San Francisco, CA
-- service_area: GeoJSON Polygon: 4 vertices, ~2.3 km²
```

## 🔍 Advanced Query Features

Enhanced query execution and analysis capabilities.

### Transaction Management

```sql
-- DBCrust handles transactions transparently
BEGIN;
UPDATE users SET last_login = NOW() WHERE id = 123;
-- Connection remains in transaction state
SELECT * FROM users WHERE id = 123;  -- Shows updated data
COMMIT;
```

### Batch Operations

```sql
-- Load and execute SQL files
\i /path/to/script.sql

-- Save queries to files
\w /path/to/query.sql
```

## 🛠️ Configuration

See [Configuration](/dbcrust/configuration/) and the [configuration reference](/dbcrust/reference/configuration-reference/).

## 🚨 Troubleshooting Advanced Features

### Named Queries Issues

**Query not found:**
```sql
-- Check available queries
\n
```

**Parameter substitution not working:**
```sql
-- Check parameter syntax - use $1, $2, not {1}, {2}
\ns test_query SELECT * FROM users WHERE id = $1;  -- Correct
```

### Editor Integration Issues

**Editor not opening:**
```bash
# Check EDITOR environment variable
echo $EDITOR

# Test editor directly
$EDITOR test.sql
```

**Query not executing after editing:**
- Make sure to save the file in your editor
- Press Enter after closing editor to execute

### Column Selection Issues

**Selection interface not showing:**
```bash
# Lower the threshold
dbcrust config set column_selection_threshold 5
```

### Session Management Issues

**Session not saving:**
```bash
# Check config directory permissions
ls -la ~/.config/dbcrust/
chmod 755 ~/.config/dbcrust/
```

**Password prompts despite saved session:**
- Sessions do not store passwords. Save one with `\savepass`.

### Complex Display Issues

**Data not formatting correctly:**
```sql
-- Check complex display settings
\cd  -- Show current display mode

-- Try different modes
\cd full      -- Show complete data
\cd summary   -- Show structure overview
\cdj          -- Toggle JSON pretty printing
```

**Performance issues with large JSON:**
```toml
# Optimize for performance
[complex_display]
display_mode = "truncated"
truncation_length = 6
size_threshold = 20        # Lower threshold
show_metadata = false      # Disable for speed
json_pretty_print = false  # Use compact JSON
```

**Array format confusion:**
- PostgreSQL arrays: `{1,2,3}` format (native)
- JSON arrays: `[1,2,3]` format (JSON/JSONB columns)
- DBCrust automatically detects and formats each type correctly

## 📚 See Also

- **[Configuration Reference](/dbcrust/reference/configuration-reference/)** - Complete configuration options
- **[Backslash Commands](/dbcrust/reference/backslash-commands/)** - All interactive commands
- **[Troubleshooting](/dbcrust/user-guide/troubleshooting/)** - Common issues and solutions
