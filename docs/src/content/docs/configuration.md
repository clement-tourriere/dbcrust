---
title: "Configuration"
---

# Configuration

DBCrust stores its configuration in a TOML file located at `~/.config/dbcrust/config.toml` by default. Set `DBCRUST_CONFIG_DIR=/path/to/dbcrust-config-dir` to make both the CLI and Python/Django integration use a different directory. The file is created with sensible defaults when you first run DBCrust.

## 🎛️ Editing Configuration Interactively

You never have to hand-edit the file: the `\config` command (in a session) and the `dbcrust config` subcommand (no connection needed) provide an interactive menu and scriptable get/set access.

```bash
# From the shell — no database connection required
dbcrust config                          # interactive menu (sections, SSH tunnel manager)
dbcrust config show                     # read-only summary
dbcrust config get logging.level        # print one value
dbcrust config set default_limit 50     # set and persist a value
dbcrust config edit                     # open config.toml in $EDITOR, reload on close
```

```sql
-- Inside a session, the same via backslash commands
\config
\config get
\config set logging.level debug
\config edit
```

The interactive menu includes a dedicated **SSH tunnel patterns** manager: list, add, edit, and remove patterns with regex/target validation, and test a hostname to see which pattern (and tunnel) would apply. All writes preserve the documented config format, comments included.

## The file

`~/.config/dbcrust/config.toml` is created on first run, with every setting and a comment for each. Most settings are plain keys at the top of the file:

```toml
default_limit = 100
query_timeout_seconds = 30
read_only_default = false
pager_enabled = true

[logging]
level = "info"

[ssh_tunnel_patterns]
"^db\\.internal\\..*\\.com$" = "user@jumphost.example.com:2222"
```

The [configuration reference](/dbcrust/reference/configuration-reference/) lists every key.

## Other files

| File | Content |
|---|---|
| `sessions.toml` | Saved sessions (`\ss`), without passwords |
| `recent.toml` | Recent connections (`\r`) |
| `named_queries.toml` | Named queries (`\ns`) |
| `history`, `history_*` | Command history, one file per connection. The last 1,000 entries are kept in each. |
| `secrets_index.toml` | A list of what the secret store holds, never the values |

Passwords are in the system keychain, or in `secrets.enc` on Linux. See [Secret storage](/dbcrust/user-guide/secret-storage/).

## Another location

Set `DBCRUST_CONFIG_DIR` to use another directory. The command line, the desktop app and the Python and Django integrations all read it.
