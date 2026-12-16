---
title: Command line
description: Every argument, flag, subcommand and environment variable of dbcrust, dbc and dbcrust-agent.
---

`dbcrust` and `dbc` are the same program. These pages use `dbc` for connections and `dbcrust` for subcommands.

```text
dbc [FLAGS] [URL]
dbcrust SUBCOMMAND
```

```sh
dbc ./shop.db -o json -c "SELECT id, total FROM orders"
```

`URL` is a [connection URL](/dbcrust/reference/url-schemes/) or the path of a file. With no `-c`, no `-f` and nothing on standard input, DBCrust opens [the prompt](/dbcrust/user-guide/basic-usage/).

## Input and output

| Flag | What it does |
|---|---|
| `-c`, `--command SQL` | Run SQL or one `\` command, then exit. Repeatable. |
| `-f`, `--file PATH` | Run a file of SQL, then exit. Repeatable. `-c` and `-f` run in the order you wrote them. |
| `-o`, `--format FORMAT` | `table` (default), `expanded`, `csv`, `json` or `jsonl`. `DBCRUST_FORMAT` sets it for every run. |
| `--no-input` | Never ask a question: fail instead. Already so when standard input is not a terminal. |

[Run scripts and read output](/dbcrust/guides/scripts/) explains the formats and [Stability](/dbcrust/reference/stability/#exit-codes-and-error-codes) lists the exit codes.

## Limits and safety

| Flag | What it does |
|---|---|
| `--read-only` | Refuse statements that could write. `--read-only=false` allows them again when `read_only_default` is on. The `=` is required. |
| `--timeout SECS` | Stop a statement after this many seconds. `0` means no limit. Default: `query_timeout_seconds`, 30. |
| `--max-rows N` | Print at most N rows of each result. `0` means no limit. A `LIMIT` at the end of the statement wins over it. Without this flag, [a plain `SELECT`](/dbcrust/guides/scripts/#get-all-the-rows) receives `LIMIT 100` (`default_limit`). |

`--read-only` is a check in DBCrust. On some engines the database enforces it too: see [read-only limits](/dbcrust/ai-agents/quickstart/#read-only-limits).

## Connection and program

| Flag | What it does |
|---|---|
| `--ssh-tunnel [USER@]HOST[:PORT]` | Connect [through an SSH server](/dbcrust/advanced/ssh-tunneling/) |
| `--completions SHELL` | Print the completion script for `bash`, `zsh`, `fish`, `powershell` or `nushell`. [Where to put it](/dbcrust/installation/#complete-commands-in-your-shell) |
| `--update` | Look for a newer release and install it |
| `-V`, `--version` | Print the version |
| `-h`, `--help` | Print the help. It also works after a subcommand. |

## Subcommands

| Subcommand | What it does |
|---|---|
| `dbcrust agents` | Print the guide that [an AI agent](/dbcrust/ai-agents/quickstart/) reads |
| `dbcrust config` | Show and change [the configuration](/dbcrust/reference/configuration-reference/) |
| `dbcrust secrets` | Manage [saved passwords and keys](/dbcrust/user-guide/secret-storage/) |
| `dbcrust broker` | Give agents [a database alias](/dbcrust/user-guide/agent-connections/) instead of a password |
| `dbcrust help` | Print the help, or the help of one subcommand |

None of them connects to a database, except `broker enroll`, which tries the connection first, and `broker serve`.

A file with one of these names needs its scheme: `dbc sqlite://./config`.

### Config

| Command | What it does |
|---|---|
| `dbcrust config` | Open the menu |
| `dbcrust config show` | Print a summary |
| `dbcrust config get [KEY]` | Print one value, or all of them |
| `dbcrust config set KEY VALUE` | Change a value and save it |
| `dbcrust config edit` | Open `config.toml` in `$EDITOR` |

### Secrets

| Command | What it does |
|---|---|
| `dbcrust secrets status` | Show where secrets are kept and what is saved. `-o json` for a program. |
| `dbcrust secrets audit` | Look for passwords left in files. Exits 1 when it finds a serious one. `-o json` for a program. |
| `dbcrust secrets migrate` | Move the passwords of DBCrust 0.x to the secret store. `--dry-run` shows the plan, `--yes` does not ask. |
| `dbcrust secrets unlock` | Ask for the passphrase of the encrypted file and remember it until you log out. Needs a terminal. Exits 2 when nothing can be remembered, as on macOS and Windows |
| `dbcrust secrets lock` | Forget that passphrase |
| `dbcrust secrets delete ID` | Delete one secret, for example `ai:openai` or `conn:postgresql:alice@db:5432/shop`. `--yes` does not ask. |

## Broker

These commands run on the side that holds the passwords, in a terminal, by a person. [Give an AI agent a database alias](/dbcrust/user-guide/agent-connections/) explains the steps.

| Command | What it does |
|---|---|
| `dbcrust broker install-service` | Install the broker as a system service. `--dry-run` prints every step and changes nothing. `--add-user NAME` lets a user call it, `--no-add-user` adds nobody. |
| `dbcrust broker uninstall-service` | Remove the service. `--purge` also deletes its aliases, passwords and log. `--dry-run` prints the steps. |
| `dbcrust broker enroll ALIAS URL` | Save a connection under an alias. The URL must not contain a password: it is asked for. |
| `dbcrust broker list` | List the aliases. `-o json` for a program. |
| `dbcrust broker policy ALIAS` | Lower the limits of an alias |
| `dbcrust broker revoke ALIAS` | Delete an alias and its password |
| `dbcrust broker serve` | Run the broker in the foreground |
| `dbcrust broker status` | Say if the broker answers. `-o json` for a program. |

An alias has 1 to 63 characters: lowercase letters, digits, `_` and `-`. It starts with a letter or a digit.

### Limits of an alias

| Flag | Default | Highest |
|---|---|---|
| `--max-rows N` | 500 | 10,000 |
| `--timeout SECS` | 30 | 600 |
| `--max-bytes N` | 8 MiB | 64 MiB |
| `--allow-writes` | Off | |

`enroll` takes all of them and `--description TEXT`. `policy` takes the first three and `--read-only`. It can only make an alias stricter, so it refuses `--allow-writes`: enroll the alias again with the same name.

### Where the broker keeps its data

| Flag | Commands | What it does |
|---|---|---|
| `--mode user`, `--mode service` | All but the two service commands | Choose your own broker or the system one |
| `--state-dir PATH` | All but the two service commands | Use another data directory |
| `--socket PATH` | `serve`, `status` | Use another socket. Default: `$XDG_RUNTIME_DIR/dbcrust/broker.sock`, or `broker.sock` in the data directory. |
| `--drop-to USER` | `serve` | Change to this user after starting as root |
| `--allow-root`, `--allow-debugger`, `--allow-untrusted-binary` | `serve`; the last one also `enroll`, `list`, `policy` and `revoke` | Turn off one protection. For development only. |

### Exit codes

`broker` and `secrets` exit 0 on success, 1 on a failure or a serious audit finding, and 2 when the request cannot be carried out as written.

## dbcrust-agent

The program an agent runs. It never sees a password.

| Command | What it does |
|---|---|
| `dbcrust-agent list` | List the aliases |
| `dbcrust-agent tables ALIAS` | List the tables |
| `dbcrust-agent describe ALIAS TABLE` | Show the columns of a table |
| `dbcrust-agent query ALIAS -c SQL` | Run one statement. `--max-rows N` and `--timeout SECS` can ask for less than the alias allows. |
| `dbcrust-agent explain ALIAS -c SQL` | Show the plan of a statement |
| `dbcrust-agent doctor` | Check the connection to the broker |
| `dbcrust-agent mcp` | Run as an [MCP server](/dbcrust/user-guide/agent-connections/#connect-mcp) |

The first five take `-o table`, `csv`, `json` or `jsonl`. Every command takes `--socket PATH`, and `--client LABEL` to name the agent in the broker's log.

Without `--socket` or `DBCRUST_BROKER_SOCKET`, it tries these sockets in order:

1. `/run/dbcrust/broker.sock` on Linux, `/var/run/dbcrust/broker.sock` on macOS
2. `$XDG_RUNTIME_DIR/dbcrust/broker.sock`
3. `broker/broker.sock` in the configuration directory

There is no broker on Windows. `dbcrust-agent` exits 2 there with `unsupported_platform`.

## Environment variables

| Variable | What it does |
|---|---|
| `DBCRUST_CONFIG_DIR` | Use this directory instead of `~/.config/dbcrust`. The desktop app and the Python package read it too. |
| `DBCRUST_FORMAT` | Output format when `-o` is absent |
| `DBCRUST_BROKER_SOCKET` | The only socket `dbcrust-agent` tries |
| `DBCRUST_PASSFILE` | Where the old `.dbcrust` password file of 0.x is |
| `DBCRUST_DATAFUSION_*` | [Limits for queries over files](/dbcrust/user-guide/file-formats/) |
| `EDITOR` | Editor for `\ed` and `config edit` |
| `PGPASSFILE`, `MYSQL_CONFIG` | Where the `.pgpass` and `.my.cnf` files are |
| `VAULT_ADDR`, `VAULT_TOKEN` | [Vault](/dbcrust/advanced/vault-integration/) server and token |
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, … | [AI provider](/dbcrust/user-guide/ai-assistant/) keys |

The installer reads [three variables of its own](/dbcrust/installation/#choose-a-version-or-a-directory).
