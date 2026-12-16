---
title: "Configuration Reference"
description: Every setting in config.toml, and how to read and change it.
---

# Configuration Reference

Every setting lives in `~/.config/dbcrust/config.toml`. You do not have to edit the file by hand:

```bash
dbcrust config show                 # a summary of the settings in use
dbcrust config get [KEY]            # one value, or all keys
dbcrust config set KEY VALUE        # set and save a value
dbcrust config edit                 # open the file in $EDITOR
```

Inside the prompt, `\config` opens an interactive menu, with the same `show`, `get`, `set` and `edit`. See [Configuration](/dbcrust/configuration/) for the other files and for `DBCRUST_CONFIG_DIR`.

## Keys

Nested keys are written `table.key`: `logging.level` is `level` in the `[logging]` table.

| Key | What it does |
|---|---|
| `default_limit` | Auto-LIMIT applied to SELECT queries; 0 disables (default: 100) |
| `expanded_display_default` | Use expanded (vertical) display mode by default (default: false) |
| `show_banner` | Print the DBCrust banner when starting (default: false) |
| `show_server_info` | Print server version/details after connecting (default: true) |
| `multiline_prompt_indicator` | Indicator shown on continuation lines (default: empty) |
| `column_selection_threshold` | Column count that triggers interactive column selection; 0 disables (default: 10) |
| `column_selection_default_all` | Pre-select all columns in the column picker (default: false) |
| `test_named_query_before_saving` | Validate named queries with EXPLAIN before saving (default: true) |
| `pager_enabled` | Page large outputs through an external pager (default: true) |
| `pager_command` | External pager command (default: \"less -R\") |
| `pager_threshold_lines` | Lines before the pager kicks in; 0 = terminal height (default: 0) |
| `autocomplete_enabled` | Enable SQL autocompletion (default: true) |
| `explain_mode_default` | Start sessions with EXPLAIN mode enabled (default: false) |
| `read_only_default` | Reject write statements unless --read-only=false is passed (best-effort guard; default: false) |
| `max_recent_connections` | Number of recent connections to remember (default: 10) |
| `query_timeout_seconds` | Query execution timeout (default: 30) — applies immediately |
| `metadata_timeout_seconds` | Time limit for each schema lookup made by autocomplete; range 1–86,400, anything else falls back to 10 (default: 10). `\d`, `\dt`, the schema browser and the desktop app wait at least 60 seconds whatever it says. The value is read when a connection is made, so a change applies to the next connection |
| `vault_credential_cache_enabled` | Cache HashiCorp Vault credentials between sessions (default: true) |
| `vault_cache_renewal_threshold` | Fraction of a renewable lease below which the next connection fetches fresh credentials; no renewal request is sent. Values outside 0–1 use the default (default: 0.25) |
| `vault_cache_min_ttl_seconds` | Leases with fewer seconds left are neither cached nor reused (default: 300) |
| `vault_credential_process` | Command run lazily for vault:// targets; prints a token or JSON credentials |
| `vector_display.display_mode` | How pgvector/embedding values are rendered (default: truncated) |
| `vector_display.truncation_length` | Elements shown at start/end when truncated (default: 5) |
| `vector_display.viz_width` | Width of the ASCII visualization (default: 40) |
| `vector_display.show_statistics` | Show summary statistics alongside other modes (default: false) |
| `vector_display.dimension_threshold` | Auto-switch to truncated mode above this dimension count (default: 20) |
| `vector_display.show_dimensions` | Show the dimension count in all modes (default: true) |
| `vector_display.full_elements_per_row` | Elements per row in full-mode matrix layout (default: 8) |
| `vector_display.full_show_row_numbers` | Show row numbers in full-mode matrix layout (default: true) |
| `complex_display.display_mode` | How arrays/JSON/composites are rendered (default: truncated) |
| `complex_display.truncation_length` | Maximum elements shown in truncated mode (default: 5) |
| `complex_display.viz_width` | Width for visualization modes (default: 40) |
| `complex_display.show_metadata` | Show metadata/statistics for complex values (default: false) |
| `complex_display.size_threshold` | Auto-switch to truncated mode above this element count (default: 20) |
| `complex_display.show_dimensions` | Show size/dimension information (default: true) |
| `complex_display.full_elements_per_row` | Elements per row in full mode (default: 8) |
| `complex_display.max_width` | Maximum display width (default: 80) |
| `complex_display.full_show_numbers` | Show row/field numbers in full mode (default: true) |
| `complex_display.json_pretty_print` | Pretty-print JSON values instead of compact (default: false) |
| `ai.enabled` | Enable ?? text-to-SQL and \\ai commands (default: false) |
| `ai.provider` | Provider key (anthropic, openai, ...), or \"auto\" to infer from the model |
| `ai.model` | Model id; provider inferred from the name, or use provider::model |
| `ai.auth_method` | api_key, or chatgpt_subscription to use a ChatGPT plan (default: api_key) |
| `ai.endpoint` | Custom endpoint (Ollama, gateways); empty uses the provider default |
| `ai.max_tokens` | Maximum output tokens per response (default: 4096) |
| `ai.temperature` | Sampling temperature, 0.0 = deterministic (default: 0.0) |
| `ai.streaming` | Stream responses as they are generated (default: true) |
| `ai.max_schema_tables` | Max tables included in schema context (default: 50) |
| `ai.show_generated_sql` | Display generated SQL before execution (default: true) |
| `ai.execution_mode` | What happens after SQL generation (default: confirm) |
| `ai.history_length` | Conversation exchanges to keep, 0 = stateless (default: 5) |
| `ai.agentic_max_iterations` | Max tool-call turns for ??? agentic mode (default: 8) |
| `ai.agentic_max_rows_per_tool` | Max rows from one agentic tool query fed to the model (default: 50) |
| `logging.level` | Logging verbosity (default: info) |
| `logging.console_output` | Write logs to the console (default: true) |
| `logging.file_output` | Write logs to a file (default: false) |
| `logging.file_path` | Path of the log file (default: ~/.config/dbcrust/logs/dbcrust.log) |
| `logging.max_file_size_mb` | Log size before rotation (default: 10) |
| `logging.max_files` | Number of rotated log files kept (default: 5) |
| `history.per_session_enabled` | Keep a separate history per connection (default: true) |
| `history.max_history_files` | Maximum history files to keep (default: 50) |
| `history.cleanup_after_days` | Delete unused history files after N days (default: 90) |
| `secrets.backend` | auto = OS keychain on macOS/Windows, encrypted file on Linux; no silent fallback (default: auto) |
| `secrets.file_unlock_cache` | Linux file backend: remember the unlocked key in the kernel session keyring (default: true) |

The AI and SSH tunnel settings are described below. The saved sessions and recent connections are not in this file: see [Configuration](/dbcrust/configuration/#other-files).

## `[ai]` - AI Assistant Configuration

Settings for the natural-language SQL assistant (`??` prefix and `\ai` commands). See the [AI Assistant guide](/dbcrust/user-guide/ai-assistant/) for setup.

```toml
[ai]
# Opt-in: disabled until \ai setup or \ai on
enabled = false

# Provider key (anthropic, openai, gemini, ollama, …); "auto" infers it
# from the model name (claude-* → Anthropic, gpt-* → OpenAI, …)
provider = "auto"

# Model identifier; provider::model syntax also forces a provider per-model
model = "claude-sonnet-4-6"

# Authentication: api_key, or chatgpt_subscription to ride a ChatGPT plan
# (OpenAI only — set up with \ai login)
auth_method = "api_key"

# Custom endpoint for self-hosted gateways, Ollama, LM Studio (optional)
# Ollama's native API takes the server root; an OpenAI-compatible API
# (provider = "openai") takes the base ending in /v1/
# endpoint = "http://localhost:11434/"

# Generation settings
max_tokens = 4096
temperature = 0.0
streaming = true                    # Stream responses as they arrive

# Context and display
max_schema_tables = 50              # Cap on tables sent as schema context
show_generated_sql = true           # Show SQL before/after generation

# Execution: confirm | auto_select | auto_execute
execution_mode = "confirm"

# Conversation exchanges kept for follow-up questions
history_length = 5

# Agentic ??? investigation loop
agentic_max_iterations = 8          # Max tool-call turns before forcing an answer
agentic_max_rows_per_tool = 50      # Rows from one tool query fed back to the model
```

**Settings:**

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `enabled` | Boolean | `false` | Enable AI features (opt-in) |
| `provider` | String | `"auto"` | Provider key, or `auto` to infer from the model name |
| `model` | String | `"claude-sonnet-4-6"` | Model identifier |
| `auth_method` | String | `"api_key"` | `api_key` / `chatgpt_subscription` (OpenAI, `\ai login`) |
| `endpoint` | String | unset | Custom endpoint (Ollama, LM Studio, gateways) |
| `max_tokens` | Integer | `4096` | Max tokens per generation |
| `temperature` | Float | `0.0` | Sampling temperature |
| `streaming` | Boolean | `true` | Stream responses to the terminal |
| `max_schema_tables` | Integer | `50` | Tables included as schema context |
| `show_generated_sql` | Boolean | `true` | Display generated SQL |
| `execution_mode` | String | `"confirm"` | `confirm` / `auto_select` / `auto_execute` |
| `history_length` | Integer | `5` | Conversation exchanges kept |
| `agentic_max_iterations` | Integer | `8` | Max tool-call turns for `???` investigations |
| `agentic_max_rows_per_tool` | Integer | `50` | Rows from one `???` tool query fed to the model |

API keys are **not** stored in `config.toml` — they resolve from environment variables, then the [secret store](/dbcrust/user-guide/secret-storage/) (with a read-only fallback to the legacy locations until `dbcrust secrets migrate`).

For Python/Django AI entrypoints, ChatGPT-subscription auth can also be auto-detected from `~/.codex/auth.json`. In Docker, run `codex login` on the host and mount the host `~/.codex` directory read-only to the container user's home to avoid a dbcrust-specific config volume.

## `[ssh_tunnel_patterns]` - SSH Tunnel Configuration

Automatic SSH tunnel patterns based on hostname matching.

```toml
[ssh_tunnel_patterns]
# Pattern = "ssh_connection_string"
"^db\\.internal\\..*\\.com$" = "user@jumphost.example.com:2222"
"^.*\\.prod\\.company\\.com$" = "deploy@bastion.company.com"
"^postgres-.*\\.docker\\.local$" = "docker@localhost:2222"

# Multiple patterns can be defined
"^staging-.*" = "staging-user@staging-jumphost:22"
"^dev-.*" = "dev-user@dev-jumphost:22"
```

**Pattern Format:**
- **Key**: Regular expression matching hostname
- **Value**: SSH connection string (`user@host:port`)

**Examples:**
```bash
# Connecting to db.internal.example.com automatically uses jumphost
dbcrust postgres://user@db.internal.example.com:5432/mydb
# → Tunnels through user@jumphost.example.com:2222
```
