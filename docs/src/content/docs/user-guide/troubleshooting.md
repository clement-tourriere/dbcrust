---
title: "Troubleshooting"
description: First checks, debug logging and the usual fixes.
---

# Troubleshooting

## First checks

```bash
dbcrust --version
dbcrust config show         # the settings in use
dbcrust secrets status      # where passwords are stored, and whether the store is locked
```

Run one statement without the prompt to see the exact error and exit code:

```bash
dbcrust postgres://user@localhost/mydb -c "SELECT 1"; echo $?
```

Exit code 3 means the connection failed, 1 means the statement failed, 124 means it ran past `--timeout`. See [Stability](/dbcrust/reference/stability/#exit-codes-and-error-codes).

## See what DBCrust is doing

```bash
dbcrust config set logging.level debug
dbcrust config set logging.file_output true
dbcrust config get logging.file_path
```

Set the level back to `info` when you are done.

## Common problems

- **It asks for a password you did not expect, or does not ask.** DBCrust looks up and prompts for a password only when the server rejected the credentials itself (`password authentication failed`, MySQL `Access denied for user … (using password: YES)`, SQL Server `Login failed`, Redis `WRONGPASS`/`NOAUTH`, HTTP 401). `connection refused`, `permission denied for table …`, SSH key errors, timeouts, DNS and TLS errors are shown as they are: fix the host, port, privileges or network first.
- **It asks for a password every time.** Save it with `\savepass`, or save the session with `\ss name` and connect with `session://name`. On Linux, unlock the store once per login with `dbcrust secrets unlock`.
- **The connection times out behind a bastion.** Use `--ssh-tunnel user@host`, or a pattern in `[ssh_tunnel_patterns]`. See [SSH tunneling](/dbcrust/advanced/ssh-tunneling/).
- **A container is not found.** `\docker` lists the database containers DBCrust can see. See [Docker](/dbcrust/advanced/docker-integration/).
- **Vault credentials are stale.** `\vc` shows the cache, `\vcr ROLE` fetches fresh credentials for one cached role (`\vcr` alone reloads the cache from disk), `\vcc` clears it.
- **A query returns exactly 100 rows.** That is the automatic `LIMIT`. With `-o json`, `"truncated":true` says there were more. Pass `--max-rows 0`, or change `default_limit`.
- **A query stops with exit 124.** It ran past `--timeout` (default: `query_timeout_seconds`). Narrow the query, or raise the limit; `--timeout 0` turns it off.
- **The column picker opens when you do not want it.** `\cs` turns it off, `\csthreshold N` changes when it appears, `\clrcs` forgets saved choices.
- **Completion is slow or wrong.** `\a` turns it off and on again.
- **The settings file is broken.** `dbcrust config edit` opens it and reloads it when you close the editor. To start over, move `~/.config/dbcrust/config.toml` away: DBCrust writes a new one.

## Report a bug

Open an [issue](https://github.com/clement-tourriere/dbcrust/issues) with `dbcrust --version`, your system, the engine, and the smallest command that shows the problem. Remove passwords first. For a security problem, follow the [security policy](https://github.com/clement-tourriere/dbcrust/blob/main/SECURITY.md).
