---
title: Configuration
description: Every setting, its default, how to change it, and the files DBCrust writes.
---

The settings are in `~/.config/dbcrust/config.toml`. DBCrust writes the file on first run, with a comment for each setting. The command line, the desktop app and the Python package share it.

## Change a setting

In your shell, without a connection:

```sh
dbcrust config                          # a menu
dbcrust config get default_limit
dbcrust config set default_limit 50
dbcrust config edit                     # open the file in $EDITOR
```

In the prompt, use `\config`, `\config get` and `\config set` the same way. The desktop app has a Settings view.

- The value is the rest of the line, spaces included. `""` clears a value that can be empty.
- A yes-or-no setting accepts `true` or `false`, `on` or `off`, `yes` or `no`, `1` or `0`.
- A wrong key is refused, with the closest names.

A flag such as `--max-rows` or `--timeout` wins over the file for one run.

## Queries

| Key | Default | What it does |
|---|---|---|
| `default_limit` | `100` | The `LIMIT` added to [a plain `SELECT`](/dbcrust/guides/scripts/#get-all-the-rows) that has none. `0` adds none. |
| `query_timeout_seconds` | `30` | Stops a statement after this many seconds, from 1 to 86,400. For no limit, use `--timeout 0`. |
| `metadata_timeout_seconds` | `10` | Time limit for each schema lookup made by completion, from 1 to 86,400. `\d`, `\dt`, the schema browser and the desktop app wait at least 60 seconds. Read when a connection opens. |
| `read_only_default` | `false` | Starts every run as if you wrote `--read-only` |
| `explain_mode_default` | `false` | Starts with `\e` on, where the engine has query plans |
| `test_named_query_before_saving` | `true` | Asks the database to plan a query before `\ns` saves it. A query with parameters is not tested |
| `max_recent_connections` | `10` | How many recent connections are kept |

## Display

| Key | Default | What it does |
|---|---|---|
| `expanded_display_default` | `false` | Starts with `\x` on |
| `show_banner` | `false` | Shows the start banner |
| `show_server_info` | `true` | Shows the server version after connecting |
| `multiline_prompt_indicator` | empty | Text before a continued line |
| `autocomplete_enabled` | `true` | Completion in the prompt |
| `column_selection_threshold` | `10` | Offers to choose columns above this number. `0` never offers. |
| `column_selection_default_all` | `false` | Selects every column at first in that list |
| `pager_enabled` | `true` | Sends long results to a pager |
| `pager_command` | `less -R` | The pager |
| `pager_threshold_lines` | `0` | Lines before the pager opens. `0` is the height of the terminal. |

### Arrays, JSON and vectors

`complex_display` is for arrays, JSON and composite values. `vector_display` is for vectors. They apply to tables only: `json`, `jsonl` and `csv` always print whole values.

| Key | Default | What it does |
|---|---|---|
| `complex_display.display_mode` | `truncated` | `full`, `truncated`, `summary` or `viz` |
| `complex_display.truncation_length` | `5` | Elements shown when shortened |
| `complex_display.size_threshold` | `20` | Shortens a value with more elements than this |
| `complex_display.max_width` | `80` | Widest display, in characters |
| `complex_display.viz_width` | `40` | Width of the `viz` mode |
| `complex_display.show_dimensions` | `true` | Shows the size |
| `complex_display.show_metadata` | `false` | Shows more facts about the value |
| `complex_display.full_elements_per_row` | `8` | Elements per line in `full` mode |
| `complex_display.full_show_numbers` | `true` | Numbers the lines in `full` mode |
| `complex_display.json_pretty_print` | `false` | Indents JSON |
| `vector_display.display_mode` | `truncated` | `full`, `truncated`, `summary` or `viz` |
| `vector_display.truncation_length` | `5` | Elements shown at each end when shortened |
| `vector_display.dimension_threshold` | `20` | Shortens a vector with more dimensions than this |
| `vector_display.viz_width` | `40` | Width of the `viz` mode |
| `vector_display.show_statistics` | `false` | Adds statistics |
| `vector_display.show_dimensions` | `true` | Shows the number of dimensions |
| `vector_display.full_elements_per_row` | `8` | Elements per line in `full` mode |
| `vector_display.full_show_row_numbers` | `true` | Numbers the lines in `full` mode |

## Passwords and Vault

| Key | Default | What it does |
|---|---|---|
| `secrets.backend` | `auto` | Where secrets are saved. `auto` is the system keychain on macOS and Windows and an encrypted file on Linux. [The other values](/dbcrust/user-guide/secret-storage/) |
| `secrets.file_unlock_cache` | `true` | On Linux, remembers the unlocked file until you log out, where the kernel has a keyring |
| `vault_credential_process` | empty | Command that prints a Vault token. It runs when you open a `vault://` connection or type `\vcr ROLE`, if `VAULT_TOKEN` is not set. |
| `vault_credential_cache_enabled` | `true` | Keeps Vault credentials for the next connection |
| `vault_cache_renewal_threshold` | `0.25` | Fetches new credentials when less than this part of their life is left. From 0 to 1. |
| `vault_cache_min_ttl_seconds` | `300` | Does not keep credentials with less time left than this |

## SSH tunnels

`[ssh_tunnel_patterns]` links host names to an SSH server. The left side is a regular expression:

```toml
[ssh_tunnel_patterns]
"^db\\.internal\\.example\\.com$" = "alice@bastion.example.com"
```

The menu of `dbcrust config` can add a pattern and test a host name against it. See [SSH tunnels](/dbcrust/advanced/ssh-tunneling/).

## AI assistant

`\ai setup` fills these in. See [AI assistant](/dbcrust/user-guide/ai-assistant/).

| Key | Default | What it does |
|---|---|---|
| `ai.enabled` | `false` | Turns on `??` and `???` |
| `ai.provider` | `auto` | Provider name. `auto` finds it from the model name. |
| `ai.model` | `claude-sonnet-4-6` | Model. `provider::model` names both. |
| `ai.auth_method` | `api_key` | `api_key`, or `chatgpt_subscription` to use a ChatGPT plan |
| `ai.endpoint` | empty | Another address, for a gateway or a local model |
| `ai.execution_mode` | `confirm` | What happens to the SQL: `confirm`, `auto_select` or `auto_execute` |
| `ai.show_generated_sql` | `true` | Shows the SQL before it runs |
| `ai.max_tokens` | `4096` | Longest answer |
| `ai.temperature` | `0.0` | Randomness of the answer |
| `ai.streaming` | `true` | Shows the answer as it arrives |
| `ai.max_schema_tables` | `50` | Most tables described to the model for a `??` question |
| `ai.history_length` | `5` | Earlier questions sent again. `0` sends none. |
| `ai.agentic_max_iterations` | `8` | Most steps of a `???` question |
| `ai.agentic_max_rows_per_tool` | `50` | Most rows of one `???` step sent to the model |

## Logs and history

| Key | Default | What it does |
|---|---|---|
| `logging.level` | `info` | `trace`, `debug`, `info`, `warn` or `error` |
| `logging.console_output` | `true` | Writes logs to standard error |
| `logging.file_output` | `false` | Writes logs to a file |
| `logging.file_path` | `~/.config/dbcrust/logs/dbcrust.log` | The log file |
| `logging.max_file_size_mb` | `10` | Starts a new file above this size |
| `logging.max_files` | `5` | Old log files kept |
| `history.per_session_enabled` | `true` | One command history per connection |
| `history.max_history_files` | `50` | Most history files kept |
| `history.cleanup_after_days` | `90` | Deletes a history file unused for this long |

## Files

All of these are in `~/.config/dbcrust`. Set `DBCRUST_CONFIG_DIR` to use another directory.

| File | Content |
|---|---|
| `config.toml` | The settings above |
| `sessions.toml` | Saved sessions, without passwords |
| `recent.toml` | Recent connections, without passwords |
| `named_queries.toml` | Saved queries |
| `history`, `history_*` | The last 1,000 commands of each connection |
| `secrets.enc` | Passwords, keys and tokens, encrypted. Only when the system keychain is not used. |
| `secrets_index.toml` | Names of the saved secrets, never their values |
| `vault_credentials.enc` | Cached Vault credentials, encrypted |
| `gui_state.toml` | Windows, tabs and drafts of the desktop app |
