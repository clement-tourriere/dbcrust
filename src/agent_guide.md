# DBCrust for AI agents

One binary that talks to many databases (PostgreSQL, MySQL, SQLite, ClickHouse,
MongoDB, Elasticsearch, Redis, SQL Server and more, depending on the build) and
data files (Parquet/CSV/JSON) — with a one-shot mode built
for programmatic callers: structured output, stable exit codes, and a
read-only guard. No server to run, no wrapper needed: shell out to the CLI.

## Protected connections (preferred for production)

If `dbcrust-agent list` (or an MCP server named `dbcrust`) shows aliases, use
those — not a URL. A credential broker holds the password, enforces each alias's
access (read-only by default; `access` in `list` says which), caps rows/time and
audits every request. You never need, and must
never ask for, a password, URL, host or key.

    dbcrust-agent list                                  # aliases, engine, access, limits
    dbcrust-agent tables prod
    dbcrust-agent describe prod public.users
    dbcrust-agent query prod -c "SELECT …" -o json      # one statement per call
    dbcrust-agent explain prod -c "SELECT …"

MCP tools of the same server: `list_connections`, `list_tables`,
`describe_table`, `query`, `explain` — pass the alias, never credentials.
Results use the envelope below (`-o json`, NULL is `null`); errors are
`{"error":{"code","message"}}` on stderr.

| Exit | Code | What to do |
|---|---|---|
| 0 | | success |
| 1 | `query_error` | fix the SQL and retry |
| 3 | `connection_error`, `broker_locked` | the broker is down or locked; tell the user, don't retry in a loop |
| 4 | `read_only_violation`, `ddl_refused`, `multi_statement_refused` | final: the alias is read-only / DDL is never allowed / send one statement. Don't rewrite to sneak it past; ask the user |
| 5 | `denied`, `unknown_alias`, `limit_exceeded` | policy says no or the alias doesn't exist; check `list`, then ask the user |
| 124 | `timeout` | narrow the query (filters, fewer columns, an index-friendly predicate) |

Results are truncated at the alias's row/byte ceiling (`truncated: true`);
ask for aggregates or add filters instead of paging blindly. "Cannot find the
broker socket" or "permission denied" for an alias means the user must start the
broker or join the `dbcrust-agents` group — report it, don't work around it. With
no broker set up at all, use the direct connection the user named.

Everything below is for **direct connections** (URLs, `session://`), where the
agent runs as the user and the password path is the user's own.

## Connect

    dbcrust <url> [flags] -c "<sql>"

| URL | Connects to |
|---|---|
| `postgres://user:pass@host:5432/db` | PostgreSQL (`mysql://`, `clickhouse://`, `mongodb://`, `elasticsearch://` likewise) |
| `sqlite:////abs/to.db` (`sqlite:///name.db`: that absolute path, else `name.db` in the current directory), `./file.db`, `sqlite://:memory:` | SQLite (`:memory:` = a throw-away in-memory database; `?mode=ro` opens the file read-only, `mode=rw` is the default, other modes are an error) |
| `./data.csv` `./data.parquet` `./data.json` | SQL over files via DataFusion (globs: `'parquet:///data/*.parquet'`) |
| `session://name` | saved session — the password comes from the secret store (OS keychain, or a passphrase-encrypted file on Linux; locked = fails fast, never prompts); best option for agents |
| `docker://container/db` | database running in a Docker container |
| `vault://role@mount/db` | HashiCorp Vault dynamic credentials |
| `recent://`, bare `file://` | interactive pickers — do NOT use non-interactively |

List saved sessions with `dbcrust -c '\s'`. A file literally named like a
subcommand (`agents`, `config`) must be opened as `sqlite://./agents`.

## Execute

- `-c "<sql>"` — repeatable; one `-c` may hold several `;`-separated
  statements. Prefer one statement per `-c` for the simplest output parsing.
- `-c '\dt'` — backslash commands work non-interactively too.
- `-f file.sql` — repeatable, pure SQL only; runs interleaved with `-c` in
  command-line order.
- stdin: `echo "SELECT 1" | dbcrust <url>` runs the pipe as a SQL script.

## Output formats

`-o/--format table|expanded|csv|json|jsonl` (env: `DBCRUST_FORMAT`; default `table`).

`-o json` prints ONE single-line envelope per statement:

    {"columns":["id","name"],"rows":[["1","Alice"]],"row_count":1,"truncated":false}

- All values arrive as strings, and a SQL NULL is the JSON `null` on every
  engine, in `json` and in `jsonl` (a field a MongoDB document does not have is
  `null` too). An empty string and the text `"NULL"` are
  strings, never NULL. (`table` and `csv` still show the engine's own NULL text:
  empty on PostgreSQL, MySQL, SQLite and libSQL, `NULL` elsewhere, `\N` on
  ClickHouse. Use `json` or `jsonl` when it matters.)
- A value the table view decorates (JSON, arrays, vectors, GeoJSON,
  MongoDB documents) arrives whole and undecorated in `json`, `jsonl`, `csv`
  and Python. An engine with its own array syntax keeps the server's own text
  form, complete, so the server can read it back: PostgreSQL `{a,"b,c"}` (a
  multi-dimensional array by its dimensions, `{{1,2},{3,4}}`; arrays of
  enums, domains, composites, `citext` and `inet`/`cidr`/`macaddr` print the same way),
  ClickHouse `['a','b,c']` (a tuple `('a',1)`, a map `{'k':'v'}`), a pgvector
  `[1,2,3]`. The files engine (Parquet, CSV, JSON) prints Arrow's own text,
  not JSON: a list `[1, 2]`, a struct `{x: 1}`. JSON documents and the other
  engines give JSON text: MySQL JSON as compact JSON; a MongoDB array or document as MongoDB
  Extended JSON, relaxed (`{"$date":"2026-01-01T00:00:00Z"}` for the years
  1970–9999, `$numberLong` outside; ints and doubles are plain numbers;
  `{"$oid":"…"}` and
  `{"$binary":{"base64":"…","subType":"00"}}` inside a document). A MongoDB
  value on its own in a cell is plain: a date is RFC 3339
  (`2024-05-06T07:08:09.123Z`), an ObjectId its hex (`65a1b2c3d4e5f60718293a4b`),
  a binary Extended JSON. A table never changes.
- A SELECT that finds no row still prints its columns:
  `{"columns":["id"],"rows":[],"row_count":0,"truncated":false}` (`csv`: the
  header line, `jsonl`: nothing). A statement with no result set (DDL, INSERT,
  ClickHouse and DataFusion included; also a `WITH … INSERT/UPDATE/DELETE`
  without `RETURNING`) prints nothing.
- `truncated:true` means rows were left out: the automatic `--max-rows` limit
  was reached **and the engine had at least one more row** (the statement runs
  with one row of headroom to know), or the engine's own ceiling cut the result
  (its `max_rows` option on SQL Server, DuckDB, Oracle, Redis, InfluxDB, S3,
  DynamoDB, CloudWatch Logs; `datafusion_max_result_rows` / `datafusion_max_output_bytes`
  on files), or the 32 MiB output budget dropped rows. A statement with its own
  `LIMIT` is never marked truncated by `--max-rows`, and a result with exactly
  `--max-rows` rows and nothing behind them is `truncated:false`.
- `row_count` is the number of rows in `rows`, always. `json`, `jsonl` and `csv`
  have **no row cap of their own** (the 10,000-row cap is the table's): with
  `--max-rows 0` every row is printed, 12,000 of them too. What bounds the
  process then is the 32 MiB output budget (a result past it is cut and said so)
  and, in the files engine, `datafusion_max_output_bytes` (16 MiB); cells are
  complete in these formats (the files engine's 2,048-character cut is the
  table's) and its "dbcrust truncated" notice is never a row of the data. For
  the files engine `--max-rows 0` (or a limit above `datafusion_max_result_rows`)
  lifts that row ceiling.
- `-o csv` has no place for `truncated`: when the result was cut it prints one
  warning line on stderr (`warning: the csv output is incomplete: …`). Python
  gives `result.truncated` / `cursor.truncated` and a `UserWarning`.
- `-o jsonl` → one `{"col":"value"}` object per row; on truncation the final
  line is `{"_truncated":true,"_row_count":N}` (N = the rows printed above it).
- Errors (under `-o json|jsonl`) are a single JSON line, the last one on
  stderr (plain-text diagnostics may precede it, except a connection failure,
  which is that one line only):
  `{"error":{"code":"…","message":"…"}}`, with these codes:

  | `code` | Exit | Meaning |
  |---|---|---|
  | `query_error` | 1 | the statement failed (the batch stops there) |
  | `command_error` | 1 | a backslash command or named query failed, does not parse, or belongs to another engine (`\collections` on SQLite) |
  | `file_error` | 1 | a `-f` file could not be read |
  | `error` | 1 | any other failure |
  | `usage_error` | 2 | bad arguments (also: SQL/`-c` given without a connection) |
  | `connection_error` | 3 | connection or URL-resolution failure (also a failed `\s <name>`) |
  | `read_only_violation` | 4 | blocked by `--read-only` |
  | `timeout` | 124 | the statement ran past `--timeout` (any engine) |

- stdout holds results only. Under `-o json|jsonl` status sentences (`\x`
  toggles, `\s`, `\h`, "No saved sessions…") go to stderr, and a listing with
  nothing in it is an empty result, not a sentence. `\ddl` is plain SQL text.
- Statements with no result set (DDL/DML) print nothing — rely on the exit code.
  Exceptions: MongoDB `CREATE`/`DROP COLLECTION` print one message row, `COPY` on
  files a `count` row, SQL Server, DuckDB and Oracle a `Rows affected` or `Status` row.
- Diagnostics (logs) go to stderr, never stdout. `\er` and `\config show|get`
  are rows under `-o json|jsonl|csv`.
- Several `-c`/`-f` are one session on one connection: `-c BEGIN -c "INSERT …"
  -c ROLLBACK` really rolls back (SQLite, MySQL, PostgreSQL, Redshift, SQL
  Server). The run stops at the first failing source (exit 1/3/4/124). On
  PostgreSQL, MySQL and SQLite (not on SQL Server and Redshift: check there), if
  the connection is lost while a transaction is open (a timeout or Ctrl-C that
  costs it, the server dropping it, `SET autocommit=0` counts as open) the next
  statement is refused instead of being run in autocommit; `COMMIT` on a lost
  connection is an error, never a success. Every spelling counts as an open
  transaction on MySQL (`# comment` or `/*!50000 START TRANSACTION */` before
  it, `COMMIT AND CHAIN`, `SET autocommit='OFF'`). SQLite rolls the **whole**
  transaction back when a write inside it is interrupted (timeout, Ctrl-C): the
  next statement is refused once with "the open transaction was rolled back …
  the statement was not run" and the session then goes on in autocommit. MySQL
  gives up connecting or reconnecting after 10 s (exit 3); when it had to
  replace a healthy connection it prints one stderr notice (session variables,
  locks and temporary tables are gone). After `USE db` / `\c db` the same
  statement text means the new database on every engine (no stale prepared
  statements), also when the current database was dropped under the connection.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | a statement failed (the batch stops at the first failure) |
| 2 | usage / bad arguments |
| 3 | connection or URL-resolution failure |
| 4 | statement blocked by `--read-only` |
| 124 | a statement ran past `--timeout` (same code as `dbcrust-agent` and `timeout(1)`) |

Ctrl-C (SIGINT) is not caught in one-shot mode: the process dies from the signal,
prints no JSON error, and reports no exit status of its own. A shell shows
`130` (128 + 2); `subprocess.run` shows `-2`. A run that was interrupted has no
trustworthy output — treat it as failed.

## Safety flags (recommended defaults for agents)

    dbcrust <url> --read-only --timeout 30 --max-rows 500 --no-input -o json -c "…"

- `--read-only` — rejects statements that could write (DML/DDL, writing
  PRAGMAs, `SELECT … INTO`, sequence bumps, `$out`/`$merge` Mongo stages, …)
  plus connect-level hardening on SQLite (`query_only`, and the file is
  opened read-only) and PostgreSQL (`default_transaction_read_only`). A
  PRAGMA is judged by the broker's allowlist on the lexed statement: a read
  name bare (`PRAGMA table_info(t)` with the argument it takes), never a call
  that sets (`query_only(0)`, `user_version(7)`, `journal_mode(wal)`,
  `writable_schema(1)`), however it is quoted, prefixed or hidden behind
  comments or `EXPLAIN`; the same on libSQL. Best-effort textual guard: for hard
  guarantees connect with a read-only database role. `--read-only=false`
  overrides a `read_only_default = true` config.
- `--timeout SECS` — per-run query timeout (0 disables): a statement still
  running after it fails with `timeout` / exit 124 on every engine. SQLite is
  interrupted mid-statement (CPU-bound queries included); PostgreSQL, Redshift,
  ClickHouse, MongoDB (`maxTimeMS`) and MySQL SELECTs (`max_execution_time`,
  MariaDB `max_statement_time`) stop server-side; for other MySQL statements
  and Elasticsearch dbcrust gives up exactly at the limit (MySQL then sends
  `KILL QUERY`; Elasticsearch may keep running it) and a write may still commit.
- `--max-rows N` — given explicitly, bounds the rows of every result
  (`truncated:true` when rows were left out). Without the flag, the automatic
  limit of 100 covers plain SELECTs only (not `WITH`, not `count(`). It is an
  auto-LIMIT appended to top-level SELECTs and applied to MongoDB `find`, `aggregate` (a final `$limit` stage, not on a `$out`/`$merge`
  pipeline) and a bare collection name (0 disables, as does any value past
  9223372036854775807; default 100); a statement whose tail takes no LIMIT
  (`FETCH FIRST`, `FOR UPDATE`, ClickHouse `SETTINGS`) is cut on the rows
  instead. An **explicit** `--max-rows N` also bounds what the text is not
  rewritten for (a grouped `count(`, a `WITH … SELECT`, DynamoDB PartiQL, a
  non-SELECT with a result): the result is cut after the fetch to `N` rows and
  `truncated:true` says so; without the flag those keep the engine's own
  bound. A statement's own top-level `LIMIT` (not one inside a CTE or subquery) still wins. A ClickHouse statement with a trailing `FORMAT <name>` clause is
  refused: remove it and pick the output with `-o` (a column or alias that is
  merely called `format` is fine). `truncated:true` in `-o json|jsonl` says rows were
  cut. The one extra row it fetches to know can have side effects
  (`nextval()`).
- `--no-input` — never open an interactive prompt; fail fast with a hint
  instead (implied when stdin is not a terminal).

## Discover schema

    dbcrust <url> -c '\ddl'               # compact CREATE TABLE dump, all tables (cap 100)
    dbcrust <url> -c '\ddl users orders'  # specific tables (schema-qualified ok)
    dbcrust <url> -o json -c '\dt'        # table list as JSON
    dbcrust <url> -o json -c '\d users'   # full column/index/FK detail as JSON
    dbcrust <url> -c '\l'                 # list databases

`\ddl` is usually the best first call: one invocation loads the whole schema
mental model in a token-efficient form.

## Tips

- Save a session once (`\ss prod` inside the REPL) and use `session://prod`
  everywhere — no credentials on the command line or in shell history.
- Named queries are parameterized shortcuts: `dbcrust <url> -c "top_users 10"`
  (`$1`, `$*` substitution; manage with `\n`, `\ns`, `\nd`).
- House policy: the user can set `dbcrust config set read_only_default true`.
- Privacy: dbcrust only talks to your database. Its own AI assistant
  (`??`, `\ai`) is a separate opt-in feature that sends nothing to a provider
  unless you configure it. Query results do enter your context, and so go to
  your model provider: avoid secrets and personal data.
