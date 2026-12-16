# Security policy

DBCrust holds database passwords and runs queries for AI agents, so security reports are welcome and taken seriously.

## Supported versions

| Version | Security fixes |
|---|---|
| Latest 1.x release | Yes |
| Older 1.x releases | No. Upgrade to the latest release (`dbcrust --update`). |
| 0.x | No |

Fixes are released as a new version. They are not backported.

## Report a vulnerability

Report it privately through GitHub's private vulnerability reporting: open the *Security* tab of the repository and choose *Report a vulnerability* ([direct link](https://github.com/clement-tourriere/dbcrust/security/advisories/new)).

If that button or link is not there, private reporting is not switched on yet. Do not put the details in a public issue. Open an issue that only says you have a security report, with no details, and I will arrange a private way to receive it.

Never include real passwords, tokens or production data. A good report has:

- the DBCrust version (`dbcrust --version`), the operating system and how you installed it;
- the engine and the kind of connection (direct URL, saved session, broker alias, desktop app);
- the steps to reproduce, with the smallest statement or command that shows the problem;
- what you expected and what happened.

## What to expect

DBCrust is maintained by one person. There is no bug bounty and no guaranteed response time.

- I read every report and reply in that private channel.
- If I confirm the problem, I fix it, release a new version, and publish the advisory with credit to you unless you ask otherwise.
- If I decide it is not a vulnerability, I say why.
- If you plan to publish your findings, tell me the date in the report so we can agree on it.

## In scope

A report is in scope when it shows that DBCrust breaks one of its own promises:

- **Credential broker** (`dbcrust broker`, `dbcrust-agent`, the MCP server): an agent obtains a password, connection URL or host; reaches a database that was not enrolled; gets past an alias's read-only mode, row, byte or time limits; runs more than one statement or DDL; or avoids the audit log.
- **Broker service install** (`dbcrust broker install-service`): a local user who is not root and not the broker account reads the broker's secrets or state, or uses the install to gain privileges.
- **Read-only guard** (`--read-only`, `read_only_default`): a statement that writes or has side effects is accepted. See the limits below before reporting.
- **Secret store** (system keychain, or `secrets.enc` on Linux): a saved secret is written in clear text to a config, session, history or log file; a saved password is sent to a server other than the one it was saved for; a weakness in the encrypted file format.
- **Secret leaks in output**: a password, token or API key appears in an error message, a log line, `\config`, a URL printed back by the CLI or the Python API, or a request to an AI provider.
- **Connections**: TLS verification is skipped without the user asking for it; an SSH tunnel, Vault or Docker route sends credentials to the wrong place.
- **Desktop app, installers and release artifacts**: the install scripts, the signed macOS app, the published binaries and wheels.
- **Dependencies**: a vulnerable dependency that can be reached through DBCrust.

## Known limits

These are documented behavior, not vulnerabilities. A report that only restates one of them will be closed with a link to this section.

- **The database role is the real boundary.** `--read-only` and the broker classify the text of a statement. This is a best-effort guard. Use a read-only database role for a hard guarantee. A function or procedure that writes when called from a `SELECT` is not detected. A statement that is wrongly accepted is still worth reporting.
- **Server-side read-only is not available on every engine.** PostgreSQL and SQLite connections are also hardened on the server side. SQL Server has no session read-only mode. Redshift read-only is a read-only transaction. InfluxDB 1.x does not enforce it at all. This is why the broker enrolls only PostgreSQL, MySQL/MariaDB, SQLite and ClickHouse and, in a build with DuckDB, local DuckDB files read-only.
- **The broker protects only the passwords it holds.** An agent that runs as you can still use the connections you saved for yourself, and can read anything your account can read. Root can read everything.
- **`dbcrust broker serve` in same-user mode is for development.** The broker and the agent then run as the same user, so nothing separates them. Use `install-service`.
- **The secret store protects files at rest.** It does not protect you from a program that runs as you while the store is unlocked. Secrets are erased from memory where possible, not everywhere.
- **Query results reach your model provider** when an agent or the built-in AI assistant reads them. The built-in assistant also sends schema information to the provider you configured.
- **The audit log records a hash of each statement**, not its text and not its results.
- **Commands you configure run as you.** `password_command`, `vault_credential_process`, `$EDITOR` and the pager are run on purpose.
- **Development flags** such as `--allow-untrusted-binary`, `--allow-root` and `--allow-debugger` turn checks off on purpose.
- **Legacy files.** `~/.dbcrust` and old session files may hold passwords saved by 0.x versions. `dbcrust secrets audit` finds them and `dbcrust secrets migrate` moves them.
- **Accepted dependency advisories** are listed, with the reason, in [`.cargo/audit.toml`](.cargo/audit.toml).

The full threat model is in [Agent connections](https://clement-tourriere.github.io/dbcrust/user-guide/agent-connections/), [Secret storage](https://clement-tourriere.github.io/dbcrust/user-guide/secret-storage/) and [Query from an AI agent](https://clement-tourriere.github.io/dbcrust/ai-agents/quickstart/#read-only-limits).

## Out of scope

- Vulnerabilities in the database servers themselves.
- Attacks that need root, or that need the user to run a command or open a URL the attacker wrote.
- The documentation website.
