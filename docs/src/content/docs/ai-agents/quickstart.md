---
title: Agent Quickstart
description: Install DBCrust and teach your coding agent to use it in two minutes
---

## 1. Install

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://clement-tourriere.github.io/dbcrust/install.sh | sh
# or: uv tool install dbcrust · pipx install dbcrust
```

Verify: `dbcrust --version && dbcrust agents | head`.

## 2. Teach your agent

The binary documents its own contract — an agent can bootstrap itself with one call:

```bash
dbcrust agents
```

### Install the skill (recommended)

DBCrust ships an [Agent Skill](https://agentskills.io) in `skills/dbcrust`. It tells the agent to read `dbcrust agents`, prefer broker aliases, and keep direct connections read-only with limits:

```bash
npx skills add clement-tourriere/dbcrust --skill dbcrust -g -a codex        # Codex, all projects
npx skills add clement-tourriere/dbcrust --skill dbcrust -g -a claude-code  # Claude Code, all projects
```

Omit `-g` to install for the current project only. `--skill dbcrust` matters: the repository also holds a maintainer-only release skill. `skills` is a third-party installer that sends anonymous telemetry; set `DISABLE_TELEMETRY=1` to turn it off.

Manual install: copy the `skills/dbcrust` directory into `~/.agents/skills/` (Codex) or `~/.claude/skills/` (Claude Code).

A skill is instructions, not enforcement: the agent can still ignore it. The real safeguards are a read-only database role or the [credential broker](/dbcrust/user-guide/agent-connections/).

### Or paste a memory block

Without an installer, paste this block into your project's agent memory file — `CLAUDE.md` (Claude Code), `AGENTS.md` (Codex and others), or your Cursor rules:

```markdown
## Database access (dbcrust)

Use `dbcrust` for all database work — one CLI for PostgreSQL, MySQL, SQLite,
ClickHouse, MongoDB, Elasticsearch, and Parquet/CSV/JSON files.

- Connect: `dbcrust 'session://dev'` (saved session) or any URL
  (`postgres://…`, `mysql://…`, `./data.csv`, `./app.sqlite`)
- Default flags: `--read-only --no-input --timeout 30 --max-rows 500 -o json`
  (drop `--read-only` only when the user explicitly asks for that write)
- Discover schema first: `dbcrust <url> -c '\ddl'` → compact DDL for all tables
- Query: `dbcrust <url> -o json -c "SELECT …"` → one single-line
  `{"columns":[…],"rows":[[…]],"row_count":n,"truncated":bool}` envelope per statement
- Exit codes: 0 ok · 1 SQL error · 2 usage · 3 connection · 4 blocked by --read-only · 124 timeout
- `truncated:true` means rows were cut by `--max-rows`; narrow the query instead of paging
- Errors under `-o json` arrive as `{"error":{"code","message"}}` on stderr
- Full contract: run `dbcrust agents`
```

**Claude Code tip:** approve `dbcrust` calls per use. Avoid a blanket `Bash(dbcrust *)` allow rule: it also pre-approves writes, `config set` and `secrets` commands. If you use the [credential broker](/dbcrust/user-guide/agent-connections/), `Bash(dbcrust-agent *)` is a narrower rule to allow: the broker applies each alias's policy to every call. Keep those aliases read-only. The install scripts include `dbcrust-agent`; the Python package (pip, uv, pipx) does not.

## 3. Set up credentials once

Agents should never paste passwords into argv. Pick one:

```bash
dbcrust postgres://user@host/db        # prompts once, saves to the secure store (keychain / encrypted file)
# then inside the REPL:  \ss dev      → saved session
```

From then on the agent connects with `dbcrust session://dev` — no secrets in shell history, no prompts to hang on (`--no-input` fails fast with a hint if anything would prompt).

Vault users: `vault://role@mount/database` gets short-lived dynamic credentials, so no long-lived password is stored. The agent still runs as you, on your machine; use the broker when credentials must stay out of its reach.

## 4. The loop in practice

A typical agent exchange looks like:

```bash
# 1. Ground yourself in the schema (one call, token-compact)
dbcrust session://dev -c '\ddl'

# 2. Query with structured output and guardrails
dbcrust session://dev --read-only --no-input -o json \
  -c "SELECT status, count(*) AS n FROM orders GROUP BY status"
# → {"columns":["status","n"],"rows":[["paid","9421"],["refunded","103"]],"row_count":2,"truncated":false}

# 3. Branch on exit codes
dbcrust session://dev --read-only -o json -c "$SQL" || case $? in
  1) echo "SQL error — read stderr JSON";;
  3) echo "connection problem";;
  4) echo "write blocked — ask the user before changing anything";;
  124) echo "timeout — narrow the query";;
esac
```

Works identically against files (`dbcrust ./export.parquet -o json -c "SELECT …"`) and every other backend.

## 5. Going further

- `-o jsonl` streams one object per row — handy for `jq`-style row processing.
- `-f migration_check.sql` runs script files; stdin pipes work too.
- Named queries give agents parameterized, pre-approved shortcuts: `dbcrust <url> -c "top_users 10"`.
- The [Python API](/dbcrust/python-api/overview/) exposes the same engine (`dbcrust.run_command([...])`) when your agent framework prefers in-process calls.
- Full guardrail details: [Safety & guardrails](/dbcrust/ai-agents/safety/).
