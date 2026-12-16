---
title: Solve common problems
description: Find out what failed, and fix connections, passwords, missing rows and timeouts.
---

## Start here

Run one small query without the prompt:

```sh
dbc postgres://user@localhost/mydb -c "SELECT 1"; echo $?
```

| Exit code | What failed | Look at |
|---|---|---|
| 3 | The connection | [Connections](#it-does-not-connect) |
| 1 | The statement | The message from the database |
| 4 | `--read-only` refused the statement | [Read-only limits](/dbcrust/ai-agents/quickstart/#read-only-limits) |
| 124 | The statement was too slow | [Timeouts](#a-query-stops-after-30-seconds) |
| 2 | The command line | `dbcrust --help` |

These commands show the version, the settings in use and the state of the password store:

```sh
dbcrust --version
dbcrust config show
dbcrust secrets status
```

## It does not connect

| You see | Do this |
|---|---|
| `connection refused` | Check the host and the port, and that the server is running |
| A timeout | The server may be behind a bastion. Use [an SSH tunnel](/dbcrust/advanced/ssh-tunneling/). |
| A TLS error | Check the certificate options on the page of [your engine](/dbcrust/engines/) |
| A container is missing | `\docker` lists the containers DBCrust can see. See [Docker](/dbcrust/advanced/docker-integration/). |
| Old Vault credentials | `\vcr ROLE` gets new ones. See [Vault](/dbcrust/advanced/vault-integration/). |

DBCrust asks for a password only when the server rejected the login. For `permission denied`, a DNS error or an SSH key error, a password would not help: it shows the error as it is.

## It asks for the password every time

Save it: type `\savepass` at the prompt, or save the connection with `\ss shop` and open `session://shop`. On Linux, unlock the store once per login with `dbcrust secrets unlock`.

## I get only 100 rows

DBCrust adds `LIMIT 100` to a `SELECT` without a limit. Write your own `LIMIT`, use `--max-rows 0` for one run, or change `default_limit`. With `-o json`, `"truncated":true` says that rows were left out.

## A query stops after 30 seconds

That is `query_timeout_seconds`. Use `--timeout 300` for one run, or change the setting. `--timeout 0` means no limit.

## The prompt does something I do not want

| Problem | Type |
|---|---|
| It asks which columns to show | `\csthreshold 50`, or `\cs` if you turned that mode on |
| It forgot columns I need | `\clrcs` |
| Queries show a plan instead of rows | `\e` |
| Completion is slow or wrong | `\a` turns it off and on |
| Results open in another screen | `\pager` |

## My settings file is broken

`dbcrust config edit` opens it and checks it when you close the editor. To start again, move `~/.config/dbcrust/config.toml` somewhere else: DBCrust writes a new one.

## See what DBCrust is doing

```sh
dbcrust config set logging.file_output true
dbcrust config set logging.level debug
dbcrust config get logging.file_path
```

Run the command that fails, then read that file. It contains your queries. Set the level back to `info` when you are done.

## Report a bug

Open an [issue](https://github.com/clement-tourriere/dbcrust/issues) with the version, your system, the engine and the smallest command that shows the problem. Remove passwords and private data first.

For a security problem, follow the [security policy](https://github.com/clement-tourriere/dbcrust/blob/main/SECURITY.md) instead.
