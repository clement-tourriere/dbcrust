---
title: Give an AI agent a database alias
description: Let an AI agent query a database through the DBCrust broker, without the password. Install, enroll, connect MCP, read the log.
---

The broker is a small service that holds your database passwords. You give it a connection and a name, such as `prod`. Your agent uses the name. The broker runs the query, within limits you set, and returns the result.

The agent never receives the password or the address. It can read everything the database role can read, and the results may go to your model provider.

This page is for the person who owns the database. The commands an agent runs are in [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Choose a mode

| | Service mode | User mode |
|---|---|---|
| For | Real data | Trying it, throwaway databases |
| The broker runs as | Its own system account | You |
| Systems | macOS, Linux with systemd | macOS, Linux |
| Passwords are in | A directory only that account can read | Your [secret store](/dbcrust/user-guide/secret-storage/) |
| Starts | With the computer | When you run `dbcrust broker serve` |
| Needs `sudo` | Yes | No |

Windows has no broker.

**Can the agent read the password?**

- Service mode: no. Your account cannot read the broker's files, so neither can a program you run.
- User mode on macOS: not without a question from the keychain. Do not choose Allow for a program you do not know.
- User mode on Linux: possibly. A program that runs as you can read what you can read.

## Create a limited database account

The account you enroll is the real limit. The broker checks the text of each statement, but a function called by a `SELECT` can still write.

Create an account that can only read the tables the agent needs: [PostgreSQL](/dbcrust/user-guide/postgresql/#agents), [MySQL and MariaDB](/dbcrust/user-guide/mysql/#agents), [ClickHouse](/dbcrust/user-guide/clickhouse/#agents). For [SQLite](/dbcrust/user-guide/sqlite/#agents), give the broker a copy of the file that it can read and not write.

You can enroll these engines, and local [DuckDB files](/dbcrust/user-guide/duckdb/#agents) read-only if your build has DuckDB. Every other engine, Oracle included, is refused with `unsupported_engine`, because DBCrust cannot check from the client that the connection is limited to reads.

## Set up service mode

You need both `dbcrust` and `dbcrust-agent`. The [install script](/dbcrust/installation/#command-line) puts both on your computer. The Python package has only the first, and a source build needs [one more step](/dbcrust/user-guide/development/#build-the-agent-client).

Update `dbcrust` first: the service runs a copy of it.

1. See what it will do. Nothing is changed.

   ```sh
   dbcrust broker install-service --dry-run
   ```

2. Install and start the service.

   ```sh
   sudo dbcrust broker install-service
   ```

   When it asks, confirm that your user joins the `dbcrust-agents` group. Only its members can use the broker.

3. Log out and log in again, so that the group takes effect. Programs that are already open keep the old groups.

4. Enroll a database. Type the password when asked.

   ```sh
   sudo /usr/local/libexec/dbcrust-broker broker enroll prod \
     postgres://dbcrust_agent@db.example.com:5432/shop \
     --mode service --description "read replica"
   ```

5. Try it as the agent will.

   ```sh
   dbcrust-agent list
   dbcrust-agent query prod -c "SELECT count(*) FROM orders" -o json
   ```

The installer creates a system account (`_dbcrust` on macOS, `dbcrust` on Linux), copies the program to `/usr/local/libexec/dbcrust-broker`, and starts the service with launchd or systemd. Run it again after you update DBCrust. It keeps the enrolled databases.

**Why the long path?** In service mode, every administration command must be run from a program that only root can change. A `dbcrust` in your home directory could be replaced by any program you run, so it is refused.

## Set up user mode

```sh
dbcrust broker enroll scratch sqlite:///tmp/shop.db
dbcrust broker serve
```

Leave `serve` running and use another terminal:

```sh
dbcrust-agent query scratch -o json -c "SELECT id, total FROM orders"
```

```json
{"columns":["id","total"],"rows":[["1","49.9"],["2","12.5"],["3","8.25"]],"row_count":3,"truncated":false}
```

A write is refused:

```json
{"error":{"code":"read_only_violation","message":"this connection is read-only for agents; the statement would change data"}}
```

On Linux, the broker asks for the passphrase of your secret store when it starts.

## Connect MCP

MCP (Model Context Protocol) is how AI tools such as Claude Code call other programs. `dbcrust-agent mcp` is an MCP server: it needs no URL and no token.

### Claude Code

```sh
claude mcp add dbcrust -- dbcrust-agent mcp
```

This adds it for you in the current project. Add `--scope user` for all your projects, or `--scope project` to share it with the team in `.mcp.json`.

### Codex

Add this to `~/.codex/config.toml`:

```toml
[mcp_servers.dbcrust]
command = "dbcrust-agent"
args = ["mcp"]
```

### Cursor

Add this to `~/.cursor/mcp.json`, or to `.cursor/mcp.json` in one project:

```json
{
  "mcpServers": {
    "dbcrust": { "command": "dbcrust-agent", "args": ["mcp"] }
  }
}
```

### Another client

Register a server that uses standard input and output, with the command `dbcrust-agent` and the argument `mcp`.

### Tools

| Tool | Arguments |
|---|---|
| `list_connections` | none |
| `list_tables` | `alias` |
| `describe_table` | `alias`, `table` |
| `query` | `alias`, `sql`; optional `max_rows` and `timeout_secs`, only to lower the limits |
| `explain` | `alias`, `sql` |

If the broker uses another socket, set `DBCRUST_BROKER_SOCKET` to its path in the client's configuration.

Then [tell the agent how to use it](/dbcrust/ai-agents/quickstart/#give-the-agent-its-instructions), with a skill or a note in your project.

## Set the limits

| Limit | Default | Highest | Flag |
|---|---|---|---|
| Access | Read-only | | `--allow-writes` |
| Rows per query | 500 | 10,000 | `--max-rows` |
| Time per query | 30 seconds | 600 seconds | `--timeout` |
| Size of a result | 8 MiB | 64 MiB | `--max-bytes` (in bytes) |

Choose them when you enroll. The commands below are for user mode. In service mode, replace `dbcrust` with `sudo /usr/local/libexec/dbcrust-broker` and add `--mode service`. On Linux in user mode, they ask for the passphrase of your secret store.

To see the aliases and their limits, never the passwords:

```sh
dbcrust broker list
```

To lower a limit:

```sh
dbcrust broker policy scratch --max-rows 100 --timeout 10
```

To raise one, or to allow writes, enroll the alias again with the same name. DBCrust asks you to confirm, and to type the password again: it proves that you own the database. SQLite has no password, so there you only confirm. Changing the address works the same way.

`--allow-writes` lets the agent insert, update and delete, with no question for each one. These are refused in every case: `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `GRANT`, `SET ROLE`, `ATTACH`, `VACUUM`, `COPY … PROGRAM`, `SELECT … INTO`, and several statements in one query. A statement the broker does not understand is refused.

To remove an alias and its password:

```sh
dbcrust broker revoke scratch
```

A running broker notices these changes by itself.

## Read the log

Each request adds lines to `audit.jsonl`:

| Mode | File |
|---|---|
| Service, macOS | `/Library/Application Support/dbcrust-broker/audit.jsonl` |
| Service, Linux | `/var/lib/dbcrust-broker/audit.jsonl` |
| User | `~/.config/dbcrust/broker/audit.jsonl` |

```json
{"ts":"2026-12-16T08:22:43.916Z","seq":6,"phase":"end","client_label":"dbcrust-agent","peer_uid":1000,"peer_pid":872338,"alias":"scratch","op":"explain","decision":"allowed","code":null,"sql_sha256":"770159f9…","sql_len":33,"rows":1,"bytes":81,"truncated":false,"duration_ms":8}
```

- The log holds a hash and the length of the statement, never its text or its results.
- A line is written before the query runs and another one after. If the first cannot be written, the query does not run.
- DBCrust keeps five files of 10 MiB.
- In service mode the agent cannot change the log. In user mode it can.

## What the broker does not protect

- **Your own connections.** An agent that runs as you can still use `dbcrust` with the connections you saved for yourself. Do not keep an administrator's password in the account the agent uses.
- **Data the role can read.** Limits slow down a large copy. They do not prevent it.
- **The computer's administrator.** Root can read the broker's files and change the log.
- **A query that cannot be canceled.** The broker stops waiting at the time limit. Some engines finish the statement anyway.

## Uninstall

```sh
sudo dbcrust broker uninstall-service
```

This stops the service and keeps the enrolled databases. Add `--purge` to delete them too, with the system account and the group. It asks first.

## Fix a problem

`dbcrust-agent doctor` checks the connection to the broker, and `dbcrust broker status --mode service` checks the service, the socket and your group.

| You see | Do this |
|---|---|
| `no DBCrust broker socket found` | The broker is not running. Read `journalctl -u dbcrust-broker` on Linux or `/Library/Logs/dbcrust-broker.log` on macOS. In user mode, run `dbcrust broker serve`. |
| Permission denied on the socket | You are not in the `dbcrust-agents` group, or you joined it after you logged in. Log out and in again. To join: `sudo usermod -aG dbcrust-agents "$USER"` on Linux, `sudo dseditgroup -o edit -a "$USER" -t user dbcrust-agents` on macOS. |
| `broker_locked` | User mode on Linux: run `dbcrust secrets unlock`, then start the broker again. Service mode: the status command shows which file it cannot read. |
| `refusing to run the service-mode broker from an untrusted binary` | Use `sudo /usr/local/libexec/dbcrust-broker`. If the installer says it, a parent directory such as `/usr/local` belongs to a normal user, which happens with Homebrew on Intel Macs: give it back to root. |
| `unknown_alias` | The name is not enrolled: see `dbcrust-agent list`. |
| The service cannot open a SQLite file (Linux) | It has no access to `/home`, and it has its own `/tmp` and `/var/tmp`. Put the file elsewhere, for example in `/srv`. |
| macOS asks for the keychain after an update (user mode) | The program has changed. Choose Always Allow if you have just updated it. |

Exit codes and error codes are in [Stability](/dbcrust/reference/stability/#exit-codes-and-error-codes). All the flags are in the [command line reference](/dbcrust/reference/cli/#broker).
