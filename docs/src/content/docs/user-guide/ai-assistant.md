---
title: AI Assistant
description: Natural-language SQL generation with multi-provider AI support
---

DBCrust includes an opt-in AI assistant that turns natural language into SQL, directly in the interactive session. Type `??` followed by what you want, and the assistant generates the query using your database's actual schema as context.

> **Privacy at a glance:** AI is disabled by default. `??` sends your question, recent AI history, and schema metadata — not row data. `???` and Django "Investigate with AI" can send bounded query results, query plans, captured SQL, and source/model context to the configured provider. Generated SQL is shown before execution; use a local provider or read-only role for sensitive databases.

```sql
dbcrust postgres://localhost/shop

?? top 10 customers by total order value this year
```

```sql
SELECT c.name, SUM(o.total) AS total_value
FROM customers c
JOIN orders o ON o.customer_id = c.id
WHERE o.created_at >= date_trunc('year', now())
GROUP BY c.name
ORDER BY total_value DESC
LIMIT 10;
```

The generated SQL is shown first and only runs after you confirm (see [execution modes](#execution-modes)).

## Setup

AI features are **disabled by default**. Run the interactive wizard once:

```sql
\ai setup
```

The wizard walks you through:

1. **Provider** — Anthropic, OpenAI, Gemini, Ollama, Groq, DeepSeek, xAI, OpenRouter, Z.AI, GitHub Copilot, Cohere, or Together. The choice is saved (`provider` under `[ai]`) and drives authentication and routing.
2. **Authentication** — an API key stored in the [secret store](/dbcrust/user-guide/secret-storage/) (OS keychain, or a passphrase-encrypted file on Linux) or an environment variable. For OpenAI you can instead [sign in with ChatGPT](#sign-in-with-chatgpt) and use your subscription.
3. **Model** — picked from a **live list fetched from your provider** (so it reflects what your key can access), with type-to-filter and a free-text escape hatch. Falls back to curated suggestions when the list can't be fetched. When you run setup again, your current model is preselected and kept as written if it belongs to the chosen provider, or if the provider and endpoint are unchanged.

Local providers like Ollama need no API key — just a model name and optionally an `endpoint`.

Pressing `Ctrl-C` anywhere in the wizard cancels the whole setup without saving; `Esc` skips the current step where a skip makes sense.

## Using `??`

| Input | What happens |
|-------|--------------|
| `?? show all users created last week` | Generates SQL from your schema, asks to execute |
| `?? now only the active ones` | Follow-ups work — the last 5 exchanges are kept as conversation context |
| `\ai clear` | Reset the conversation history |

Schema context is built from your current database: table and column metadata for up to `max_schema_tables` tables (50 by default). For `??`, **row data is not sent to the provider** — only schema metadata, your question, and recent AI history.

Responses stream to the terminal as they arrive (`streaming = true`); press `Ctrl-C` to cancel a generation in progress.

## Investigating with `???`

Where `??` does one-shot text-to-SQL, `???` runs an **agentic investigation loop**: the assistant calls read-only tools, observes the results, and iterates until it can answer a question with evidence — ideal for "why is this slow?" questions.

```sql
??? counting rows on the orders table with a join is slow — why?
```

The agent works through tools and narrates its progress (dim lines), then prints a structured answer:

```
🔍 Investigating with claude-sonnet-4-6… (Ctrl-C cancels)
🔧 describe_table: orders
   🗂  orders: 9 cols
🔧 explain: SELECT count(*) FROM orders o JOIN customers c …
   📊 8 rows × 1 cols

## Finding
The join sequentially scans `orders` because `orders.customer_id` has no index.
## Evidence
The plan shows a Seq Scan on orders (rows=1.2M) feeding a Hash Join.
## Recommendation
CREATE INDEX idx_orders_customer_id ON orders (customer_id);
```

The agent has four tools: `list_tables`, `describe_table`, `run_sql`, and `explain`. Key properties:

- **Read-only.** Every query is gated — only `SELECT`/`WITH`/`SHOW`/`EXPLAIN` run; writes, DDL, and **many known side-effecting patterns** (sequence bumps, named/advisory locks, notifications, `SELECT … INTO`, file writes, mutating `PRAGMA`) are rejected back to the model, which self-corrects. So it runs without per-step confirmation. This is **best-effort SQL inspection, not a hard sandbox** — a `SELECT` can still call a user-defined side-effecting function. For sensitive databases, point the agent at a **read-only role or a replica** for real enforcement.
- **Bounded.** It takes at most `agentic_max_iterations` tool turns (8 by default), and each tool result is capped to `agentic_max_rows_per_tool` rows (50). If it hits the limit it is forced to summarize rather than stop silently.
- **Cancelable.** `Ctrl-C` stops the loop at any point.
- **Remembers its own context.** `???` keeps a conversation history **separate from `??`**, so follow-up investigations build on earlier ones without polluting text-to-SQL prompts. `\ai clear` resets both.
- **Works with API keys or a ChatGPT subscription.** The loop runs over streaming requests, so it works on the Codex/subscription backend (`\ai login`) as well as any API-key provider.

## Execution modes

The assistant never silently runs writes unless you explicitly opt in:

| Mode | Behavior |
|------|----------|
| `confirm` (default) | Always ask before executing. Defaults to **Yes** for `SELECT`, **No** for writes |
| `auto_select` | Run `SELECT` statements automatically; ask (default **No**) for anything else |
| `auto_execute` | Run everything without asking — use with care |

Set it in the config file (`execution_mode` under `[ai]`) or during `\ai setup`.

## `\ai` commands

| Command | Description |
|---------|-------------|
| `\ai` or `\ai status` | Show provider, model, credential status, and settings |
| `\ai setup` | Interactive setup wizard |
| `\ai provider [name\|auto]` | Set the active provider (`auto` = infer from the model name); a model prefixed for another provider loses that prefix |
| `\ai model [name]` | Switch model — without an argument, pick from the provider's live model list |
| `\ai login` | Sign in with ChatGPT (use your subscription instead of an API key) |
| `\ai logout` | Sign out of ChatGPT and return to API-key auth |
| `\ai on` / `\ai off` / `\ai toggle` | Enable / disable AI features |
| `\ai clear` | Clear the conversation history |

## Sign in with ChatGPT

If you have a ChatGPT plan (Plus, Pro, Business, …), the assistant can use it directly instead of a pay-per-use OpenAI API key:

```sql
\ai login
```

This opens your browser for an OAuth sign-in (the same flow Codex CLI uses), stores the tokens in the [secret store](/dbcrust/user-guide/secret-storage/) (as `oauth:chatgpt_oauth_tokens`; there is no weaker fallback), and routes requests through the ChatGPT Codex backend on your plan's quota. If you already ran `codex login`, the setup wizard also offers to **reuse your Codex CLI session** — no second sign-in needed.

Things to know:

- Model choice is limited to what that backend serves (`gpt-5.5`, `gpt-5-codex`, …); the picker shows the supported set.
- `\ai logout` deletes the stored tokens and returns to API-key auth.
- This rides an OpenAI surface that is tolerated but not officially documented for third-party tools — it can change or break without notice. dbcrust only ever *reads* `~/.codex/auth.json`, never writes it.

## Providers and models

Provider handling is delegated to the [genai](https://crates.io/crates/genai) crate (25+ providers over their native protocols). One rule decides where a request goes; `\ai status`, the key check, the model list and the request itself all use it. In order:

1. **ChatGPT subscription** (`\ai login`) — requests go to the Codex backend, whatever `provider` and the model say.
2. **A model with a `provider::` prefix** (`groq::llama-3.1-70b`, `zai_coding::glm-4.6`) — it goes where genai sends that prefix, even if `provider` says otherwise. A prefix genai does not know (a typo such as `typo::gpt-5.1`) is not a provider: genai infers the provider from the *whole* model string instead — `typo::gpt-5.1` goes to Ollama (local), but `gpt-typo::x` goes to OpenAI because the whole string starts with `gpt`. `\ai status` and `\ai model` warn about an unknown prefix and name where the request really goes. An unknown prefix in your current model is not carried over to a pick from the list.
3. **`provider` under `[ai]`** — when it names a valid provider.
4. **The model name** — with `provider = "auto"`: `claude-*` → Anthropic, `gpt-*` → OpenAI, `gemini-4*` → Gemini, …

```sql
\ai model groq::llama-3.1-70b
```

Because a prefix wins over `provider`, `\ai provider <name>` also rewrites a model prefixed for another provider, and says so: `\ai provider anthropic` turns `openai::gpt-4o` into `gpt-4o`. Run `\ai model` then to pick one of that provider's models. Only the first prefix is removed. The new name keeps the chosen provider's prefix where a bare one would go elsewhere (`\ai provider openai_resp` turns `openai::gpt-4o` into `openai_resp::gpt-4o`). `openai` and `openai_resp` count as different providers here. A prefix that already goes to the chosen provider (`zai_coding::` for `zai`), a bare name, and a prefix genai does not know are left as written, as is any model under `auto` or a ChatGPT subscription. A bare Chat Completions name such as `gpt-4o` stays on Chat Completions under `openai_resp`; `\ai model openai_resp::gpt-4o` moves it.

This rewrite happens only in `\ai provider`. If you change `provider` through `\config` or by editing the file, a prefixed model keeps deciding where requests go. `\ai model` always lists the models of the provider your requests go to now, so replace the model with `\ai model <name>` in that case.

`\ai status` shows the resolved provider, why it was chosen, and which key it will use.

OpenAI and OpenAI Responses (what genai uses for `gpt-5*`) are one credential, as are Gemini and Gemini Interactions: a key saved for `openai` also serves a `gpt-5*` model. This only applies to the provider's default endpoint — with a custom `endpoint`, only the exact provider's own *stored* key is used (the environment variable still applies), so a stored key never starts going to a gateway it was not sent to before.

A few providers can authenticate without a stored key (oMLX runs keyless; Bedrock's API adapter also reads `AWS_BEARER_TOKEN_BEDROCK`): for them a missing key is not an error, genai decides. Z.AI always uses its own endpoint for requests, and so does Baidu except for `baidu-coding-anthropic::…` models, so a custom `endpoint` is ignored for them: `\ai status` says the endpoint is ignored, and for Z.AI `\ai model` shows suggestions instead of querying the endpoint (the listing would otherwise send the provider's key there). `\ai provider` and `\ai status` print the endpoint as scheme, host and port only. Error messages (a failed request, a failed model listing, an error in the middle of a stream) depend on the `endpoint` setting (`ai.endpoint` only: an endpoint genai reads from `OMLX_ENDPOINT` or `GENAI_<N>_ENDPOINT` is not covered). For a **plain** endpoint, or none (or one genai ignores, since it is never contacted), you get the provider's own message (status, text and model name), with every URL in it cut down to scheme, host and port (a URL in quotes up to its closing quote), and the text is cut at 16 KiB. An endpoint is plain, judged as you typed it, when it is an `http(s)` URL with a host and no `@` in the authority, no backslash, no fragment, no query (except Azure's single `api-version`, with a value shaped like `2024-02-01`, `2024-05-01-preview`, `2025-01-01-preview.2`, `v1`, `latest` or `preview`) and no path segment that could be a credential: one with a character outside `A-Z a-z 0-9 . _ ~ -` (a percent-escape included), one that starts like an API key (`sk-`, `gsk_`, `xai-`, `AIza`…), one of 16 characters or more whatever it is made of, or `.`/`..` (`my-gpt4o-prod` is fine; `company-chat-production` is not, so a long Azure deployment name or project id gets the summary below even though it is no secret). For any **other** endpoint the provider's text is not shown at all: you get a one-line summary (cannot connect, timed out, HTTP error with its status code, invalid response, invalid endpoint, redirect not followed or request failed, plus the provider and the endpoint's scheme, host and port, or `<invalid endpoint>` when you did not write it as `http(s)://host…`, even if requests accept it; not the model name, which can be a deployment id) and a note to keep the API key out of the URL; use `\ai setup` to store the key and the details come back. A path segment under 16 characters with none of those marks (`/v1`, `/openai`) is not treated as secret, so a provider message that repeats it shows it, even if it is in fact a short token. The `genai` library's own log output is switched off at every `[logging]` level (it prints the raw request URL and response bodies); a program that embeds the `dbcrust-ai` crate and installs its own `tracing` subscriber should add `genai=off` to its filter too.

`\ai model` without an argument fetches the **live model list** from your provider's `/models` endpoint using your stored key — so restricted keys only show what they can use — and falls back to curated suggestions when the endpoint is unreachable. Baidu's list is built in, not fetched. Under a ChatGPT subscription it offers the Codex models instead (that backend has no listing). A pick is saved with its `provider::` prefix when a bare name would route somewhere else, so it keeps going where it was listed. This also applies to ids the listing itself returns with a `::`: unless the prefix is exactly the listed provider's own (`openai_resp::` is not `openai`'s), the whole id is kept as the model name behind the listed provider (a gateway's `zai::glm-4.6` is saved as `openai::zai::glm-4.6` and goes to the gateway, not to Z.AI). A model you type yourself is saved as typed. With a custom `endpoint`, OpenAI and OpenAI Responses count as different places: picking `gpt-5-mini` from a Chat Completions list saves `openai::gpt-5-mini`. On the default endpoint the same happens when you have stored two different keys under `openai` and `openai_resp`, so that a pick keeps using the key the list was fetched with. With `provider = "openai_resp"`, a pick from the Responses list is always saved for the Responses adapter. If the model you picked only works on the other API, type its bare name instead (it then uses the key stored for that API). If the secure store asks to be unlocked and you cancel, `\ai setup` and `\ai model` do not ask again during that command: they show suggestions where a key is required, and treat the stored keys as unknown (a pick is saved as if there were only one).

For self-hosted gateways, Ollama, LM Studio, or any OpenAI-compatible service, set a custom endpoint in the config. For Ollama's native API, the endpoint is the server root (requests go to `api/chat` and `api/tags` under it):

```toml
[ai]
provider = "ollama"
model = "llama3.2"
endpoint = "http://localhost:11434/"
```

For an OpenAI-compatible API (Ollama's included, or LM Studio on its own port), use the `openai` provider and the base that ends in `/v1/`:

```toml
[ai]
provider = "openai"
model = "llama3.2"
endpoint = "http://localhost:11434/v1/"
```

The `openai` provider needs a key even for a local server: if the server ignores it, set `OPENAI_API_KEY` to any placeholder. A real `OPENAI_API_KEY` or a stored `openai` key would be sent to that endpoint. A `gpt-5*` model name goes to the Responses API unless you write it as `openai::<model>`.

The endpoint is a base URL: it must be `http://` or `https://` with a host, and request paths are added under it, with or without a trailing `/` (`https://gw.example.com/v1` and `…/v1/` are the same). Do not include the request path itself (`…/chat/completions`). Anything else is refused before a key is read, and `\ai status` says the endpoint is invalid.

Because API keys travel in request headers, a redirect is followed only within the same origin (scheme, host and port). A server that redirects elsewhere, `http://` to `https://` included, makes the request fail: set `endpoint` to the final address.

## API key storage

Keys are resolved in order:

1. **Environment variable** — the provider's standard name (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, …)
2. **Secret store** — the OS keychain on macOS/Windows, or the Argon2id passphrase-encrypted `secrets.enc` on Linux (see [Secret Storage](/dbcrust/user-guide/secret-storage/)); stored as `ai:<provider>`
3. *Legacy locations (read-only)* — the old `dbcrust` keychain entries and the machine-key `ai_keys.enc`. They keep working until you run `dbcrust secrets migrate`.

Lookup order: the environment variable, the request's own provider in the secret store, its own provider in the legacy locations, then a provider sharing its credential (see above) in the secret store and in the legacy locations. Nothing is moved or rewritten.

`\ai setup` stores the key in the secret store (or shows the environment variable to set). There is **no automatic weaker fallback**: if the store is locked, you get an error telling you to run `dbcrust secrets unlock` (not a "missing key" message). Keys never appear in `config.toml`.

## Configuration reference

All settings live under `[ai]` in `~/.config/dbcrust/config.toml`:

```toml
[ai]
enabled = false                # opt-in; \ai setup or \ai on enables it
provider = "auto"              # "auto" infers from the model name, or e.g. "openai"
model = "claude-sonnet-4-6"    # model identifier
auth_method = "api_key"        # api_key | chatgpt_subscription (OpenAI, via \ai login)
# endpoint = "http://..."      # custom/self-hosted endpoint (optional)
max_tokens = 4096
temperature = 0.0
streaming = true               # stream responses as they arrive
max_schema_tables = 50         # cap on tables sent as schema context
show_generated_sql = true      # display SQL before/after generation
execution_mode = "confirm"     # confirm | auto_select | auto_execute
history_length = 5             # conversation exchanges kept for follow-ups
agentic_max_iterations = 8     # max tool-call turns for ??? investigations
agentic_max_rows_per_tool = 50 # rows from one ??? tool query fed back to the model
```

## Django-aware AI

In a Django project, the AI can investigate with your **models and ORM code** as context — not just the raw SQL schema — so it recommends Django-level fixes (`select_related` / `prefetch_related` / `only` / `db_index` / `Meta.indexes`) with exact `file:line` references.

A management command for ad-hoc questions:

```bash
python manage.py dbcrust_ai "why is the order list view slow?"
```

Or, inside an analysis block, so the agent also sees the **actual captured queries** and the code that issued them:

```python
from dbcrust.django import analyze

with analyze() as a:
    list(Order.objects.all())          # exercise the slow path
print(a.investigate_ai("why are there so many queries here?"))
```

Django AI entrypoints normally reuse your `\ai setup` configuration and run the same read-only agent against your Django database (API-key or ChatGPT-subscription auth — same as `???`). If Django runs with a different `HOME` than your shell, point it at the CLI config directory with `DBCRUST_CONFIG_DIR=/path/to/.config/dbcrust` (or `DBCRUST_CONFIG_DIR = "/path/to/.config/dbcrust"` in Django settings).

For Dockerized Django debug with a ChatGPT subscription, you can skip dbcrust config entirely: run `codex login` on the host, then make that Codex login available at the container user's normal `~/.codex/auth.json`. The Django AI entrypoints auto-detect it and use subscription auth.

```yaml
# docker-compose.yml — adjust /home/app to the container user's HOME
services:
  web:
    volumes:
      - ~/.codex:/home/app/.codex:ro
```

That's the only required mount. If you prefer file-based dbcrust configuration, a mounted `DBCRUST_CONFIG_DIR` still works.

## Privacy notes

What is sent to the configured provider depends on which feature you use:

- **`??` (text-to-SQL):** your question, recent conversation history, and schema **metadata** (table/column names and types). Query **results are never sent** — the generated SQL runs locally, after generation.
- **`???` (agentic) and the Django dashboard's "Investigate with AI":** the same metadata **plus the output of the read-only queries the agent runs** — i.e. up to `agentic_max_rows_per_tool` (default 50) **rows of actual data per query**, query plans, and (for the Django-aware paths) your **model definitions, source `file:line` locations, and the captured SQL** of flagged queries. This is what lets the agent reason with evidence, but it means real row data can leave the machine automatically. Lower `agentic_max_rows_per_tool`, or avoid `???` on sensitive tables, if that matters.
- For air-gapped or sensitive environments, use a local provider (Ollama / LM Studio) via `endpoint`.
