# DBCrust

A database client for the terminal and the desktop, with a broker that lets AI agents query your databases without ever receiving the passwords.

[![CI](https://github.com/clement-tourriere/dbcrust/actions/workflows/ci.yml/badge.svg)](https://github.com/clement-tourriere/dbcrust/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/dbcrust.svg)](https://pypi.org/project/dbcrust/)
[![Documentation](https://img.shields.io/badge/docs-website-blue.svg)](https://clement-tourriere.github.io/dbcrust/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

![DBCrust desktop app: schema explorer, SQL editor and results](docs/public/screenshots/gui-query.png)

**Works with** PostgreSQL, MySQL/MariaDB, SQLite, ClickHouse, MongoDB, Elasticsearch, Redis/Valkey, SQL Server, Amazon Redshift, libSQL/Turso, InfluxDB and White Dragon, plus Parquet, CSV and JSON files. DuckDB, Oracle, S3, DynamoDB and CloudWatch Logs are available when you [build from source](https://clement-tourriere.github.io/dbcrust/user-guide/development/#build-features).

## Install

**Command line, macOS and Linux**

```bash
curl -fsSL https://clement-tourriere.github.io/dbcrust/install.sh | sh
```

**Command line, Windows**

```powershell
irm https://clement-tourriere.github.io/dbcrust/install.ps1 | iex
```

**Desktop app:**
- **macOS 13+:** [download the signed DMG](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-macos-universal.dmg) (Apple Silicon and Intel).
- **Linux (beta, unsigned):** [`.deb`](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-linux-amd64.deb) ([arm64](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-linux-arm64.deb)) or [`.tar.gz`](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-linux-x86_64.tar.gz) ([aarch64](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-linux-aarch64.tar.gz)) — see [Linux install notes](https://clement-tourriere.github.io/dbcrust/user-guide/gui/#install-on-linux-beta) for checksums, Vulkan drivers and GNOME tray setup.
- **Windows (beta, unsigned):** [per-user installer](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-windows-x86_64-setup.exe) or [portable zip](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-windows-x86_64.zip) — see [Windows install notes](https://clement-tourriere.github.io/dbcrust/user-guide/gui/#install-on-windows-beta) for SmartScreen, Smart App Control and checksums.

With Python, `uv tool install dbcrust` installs the command line too, without the agent client described below.

## Connect

Every target is a URL or a file path. `dbc` is short for `dbcrust`.

```bash
dbc postgres://alice@localhost/shop    # asks for the password if it needs one
dbc docker://                          # pick a running database container
dbc ./events.parquet                   # query a file with SQL, nothing to import
```

![Terminal session: connect, list the tables, run a query, then query a CSV file](docs/public/demo/cli.gif)

Inside, you get completion that knows your schema and psql-style commands; `\h` lists them. Add `-c "SELECT …"` to run one query and exit. The [quick start](https://clement-tourriere.github.io/dbcrust/quick-start/) goes further.

## Desktop app

A native app, not a web page in a window. It shares your saved connections, SSH tunnels and Vault setup with the command line.

![Press Ctrl+K, type a table name, and open its columns](docs/public/demo/gui.gif)

<p>
  <img src="docs/public/screenshots/gui-home.png" alt="Connections page" width="49%">
  <img src="docs/public/screenshots/gui-explain.png" alt="EXPLAIN visualizer" width="49%">
</p>

See the [desktop app guide](https://clement-tourriere.github.io/dbcrust/user-guide/gui/).

## AI agents, without the password

Give your agent a name like `prod` instead of a connection string. DBCrust's broker holds the password, runs the query and returns the result. Connections are read-only unless you decide otherwise.

![An agent lists its connections, queries prod, and has a DELETE and a DROP refused](docs/public/demo/agent.gif)

On macOS, or Linux with systemd, install the broker under its own system account:

```bash
sudo dbcrust broker install-service
```

Accept the invitation to join the `dbcrust-agents` group, then log out and back in. Now add a database and connect your agent, here Claude Code:

```bash
sudo /usr/local/libexec/dbcrust-broker broker enroll prod \
  postgres://dbcrust_agent@db.example.com:5432/shop --mode service    # asks for the password

claude mcp add dbcrust -- dbcrust-agent mcp
```

By default a query returns at most 500 rows and 8 MiB, and times out after 30 seconds. Each one is logged with a hash of the statement, not its text or its results. PostgreSQL, MySQL/MariaDB, SQLite and ClickHouse can be enrolled today.

Know the limits:

- **The database role is the real boundary.** Enroll a dedicated read-only role: the agent can read whatever that role can, and results may reach your model provider.
- **Only the broker's passwords are out of reach.** An agent running as you can still use the ordinary connections you saved for yourself, and root can read everything.

[Agent connections](https://clement-tourriere.github.io/dbcrust/user-guide/agent-connections/) covers Codex, Cursor, trying it without `sudo`, and the full threat model.

For local files and throwaway databases, agents can also call `dbcrust` directly, with JSON output, a read-only mode and stable exit codes. Start with the [agent quickstart](https://clement-tourriere.github.io/dbcrust/ai-agents/quickstart/), or install the skill: `npx skills add clement-tourriere/dbcrust --skill dbcrust`.

## Where your passwords live

In the system keychain on macOS and Windows. On Linux, in a file encrypted with a passphrase you choose (Argon2id and AES-256-GCM). Never in the session or config files.

A saved database password is tied to its engine, host, port, database and user, so pointing a saved connection at another server does not hand it over.

```bash
dbcrust secrets status     # where secrets are stored, never their values
dbcrust secrets audit      # find passwords left in old files
dbcrust secrets migrate    # move them into the store
```

This protects you if someone copies your files, not from a program running as you while the store is unlocked. That is what the broker is for. More in [Secret storage](https://clement-tourriere.github.io/dbcrust/user-guide/secret-storage/).

## Also in the box

- **Python:** `dbcrust.quick_query("postgres://alice@localhost/shop", "SELECT 1")` uses the same Rust core. See the [Python API](https://clement-tourriere.github.io/dbcrust/python-api/overview/).
- **Django:** find N+1 queries and missing `select_related` with the [Django analyzer](https://clement-tourriere.github.io/dbcrust/django-analyzer/).
- **AI assistant:** type `?? top customers this year` to get SQL you approve before it runs. It is off until you [set it up](https://clement-tourriere.github.io/dbcrust/user-guide/ai-assistant/).
- **Getting there:** [SSH tunnels](https://clement-tourriere.github.io/dbcrust/advanced/ssh-tunneling/), [HashiCorp Vault](https://clement-tourriere.github.io/dbcrust/advanced/vault-integration/) and [Docker](https://clement-tourriere.github.io/dbcrust/advanced/docker-integration/).

Everything else is in the [documentation](https://clement-tourriere.github.io/dbcrust/). What 1.x keeps stable: [Stability](https://clement-tourriere.github.io/dbcrust/reference/stability/).

## Development

With [mise](https://mise.jdx.dev/) and Rust 1.94 or later (1.99 for the desktop app):

```bash
mise install
mise run build:dev    # command line
mise run gui:dev      # desktop app
mise run test
```

[Build from source](https://clement-tourriere.github.io/dbcrust/user-guide/development/) lists the build features. See [CONTRIBUTING.md](CONTRIBUTING.md) to contribute and [SECURITY.md](SECURITY.md) to report a vulnerability. MIT licensed, see [LICENSE](LICENSE).
