---
title: AI assistant
description: Turn a question into SQL at the prompt, choose a provider and know what is sent to it.
---

Type `??` and a question at the prompt. DBCrust sends the question and your table definitions to the AI provider you chose, shows the SQL it gets back, and asks before it runs it.

```text
?? top 10 customers by total order value this year
```

The assistant is off until you set it up. It is not needed to connect an AI agent such as Claude Code: for that, see [Give an AI agent a database alias](/dbcrust/user-guide/agent-connections/).

## Set it up

```text
\ai setup
```

The wizard asks for:

1. **A provider**: Anthropic, OpenAI, Gemini, Ollama, Groq, DeepSeek, xAI, OpenRouter, Z.AI, GitHub Copilot, Cohere or Together.
2. **A key.** It goes to your [secret store](/dbcrust/user-guide/secret-storage/), never to `config.toml`. You can also set the provider's environment variable, for example `ANTHROPIC_API_KEY`. With OpenAI you can [sign in with ChatGPT](#sign-in-with-chatgpt) instead. Ollama needs no key.
3. **A model**, from the list your key can use. If the list cannot be read, you get suggestions, and you can always type a name.

Esc skips a step. Ctrl+C leaves without saving anything.

## Ask a question

| Type | What happens |
|---|---|
| `?? users created last week` | Writes a query from your tables |
| `?? only the active ones` | Continues: the last 5 exchanges are kept |
| `??? why is the orders list slow` | Investigates with several read-only queries |
| `\ai clear` | Forgets both conversations |

Ctrl+C stops an answer.

### When the SQL runs

| `execution_mode` | Behavior |
|---|---|
| `confirm` (default) | Always asks. Yes is preselected when the SQL looks like a read, No for the rest. |
| `auto_select` | Runs what looks like a read without asking, asks for the rest |
| `auto_execute` | Runs everything without asking, writes included |

Change it with `\config set ai.execution_mode auto_select`. DBCrust decides from the text: one `SELECT`, `WITH`, `EXPLAIN`, `SHOW`, `DESCRIBE` or `PRAGMA` without a word that writes. Do not use `auto_execute` on data you cannot lose: the model can write a `DROP`, and it would run.

### Investigate

`???` lets the model list tables, describe them, run queries and read plans, for at most 8 turns. Each query gives it at most 50 rows. It then prints what it found.

:::caution
`???` sends rows from your tables to the provider, without asking for each query. DBCrust refuses statements it recognizes as writes, but it only reads the text of the query. A `SELECT` can call a function that writes. For private or important data, connect with a read-only role and use a local model.
:::

## Privacy notes

| Feature | What is sent to the provider |
|---|---|
| `??` | Your question, the last exchanges, and the definition of up to 50 tables: names, types and default values. On Redis, the definition of a key contains some of its values. |
| `???` | Your question, the last investigations, the name and version of the database and the names of all its tables. Then what the model asks for: table definitions, query plans and query results, up to 50 rows each. |
| "Investigate with AI" in [Django](/dbcrust/django/dashboard/) | The same as `???`, the captured SQL, your model definitions and the source lines that sent the queries |

`max_schema_tables` changes the number of tables for `??`. `agentic_max_rows_per_tool` and `agentic_max_iterations` change the rows and the steps of `???`. With [a model on your own machine](#use-a-local-model-or-a-gateway), nothing leaves it.

## Commands

| Type | What it does |
|---|---|
| `\ai` or `\ai status` | Show the provider, why it was chosen, the model and the key in use |
| `\ai setup` | Run the wizard |
| `\ai provider NAME` | Choose a provider; `auto` guesses it from the model name |
| `\ai model` | Choose from the provider's list |
| `\ai model NAME` | Use a model by name |
| `\ai login`, `\ai logout` | Sign in to ChatGPT, sign out |
| `\ai on`, `\ai off`, `\ai toggle` | Turn the assistant on or off |
| `\ai clear` | Forget the conversations |

## Sign in with ChatGPT

`\ai login` opens your browser and uses your ChatGPT plan instead of an OpenAI key. The tokens go to the secret store. If you have already run `codex login`, the wizard offers to use that session: DBCrust reads `~/.codex/auth.json` and never changes it.

- Only the models of that service are offered.
- `\ai logout` deletes the tokens and goes back to keys.
- OpenAI does not document this access for other programs. It can stop working without notice.

## Which provider receives a request

DBCrust uses the first rule that applies. `\ai status` shows the answer.

1. You are signed in with ChatGPT: the request goes there.
2. The model has a provider prefix, as in `groq::llama-3.1-70b`: it goes to that provider.
3. `provider` in the configuration names one.
4. The model name decides: `claude-…` is Anthropic, `gpt-…` is OpenAI, `gemini-…` is Gemini.

**A misspelled prefix is not an error.** The provider is then guessed from the whole name: `typo::gpt-5.1` goes to Ollama, and `gpt-typo::x` to OpenAI. `\ai status` and `\ai model` warn about it.

**Changing provider.** `\ai provider anthropic` also removes a prefix that points to another provider, and tells you. Then choose a model with `\ai model`. If you change `provider` in the file or with `\config`, the prefix stays and still decides.

**Choosing from the list.** A model you pick is saved with a prefix when its bare name would go elsewhere. A name you type is saved as typed.

**OpenAI has two APIs.** `gpt-5…` models use the Responses API (`openai_resp`), the others Chat Completions (`openai`). One key serves both on OpenAI's own address. Write `openai::gpt-5-mini` or `openai_resp::gpt-4o` to choose. The two Gemini APIs share a key in the same way.

## Use a local model or a gateway

For Ollama:

```toml
[ai]
enabled = true
provider = "ollama"
model = "llama3.2"
endpoint = "http://localhost:11434/"
```

For LM Studio, or any server with an OpenAI-compatible API:

```toml
[ai]
enabled = true
provider = "openai"
model = "llama3.2"
endpoint = "http://localhost:11434/v1/"
```

The `openai` provider always needs a key. If your server ignores it, set `OPENAI_API_KEY` to any text. A real key, from that variable or stored for `openai`, is sent to the endpoint you configured.

- `endpoint` is the base address, `http://` or `https://`. Do not add `/chat/completions`.
- A redirect to another scheme, host or port is refused, so that your key does not follow it. Set the final address.
- Z.AI always uses its own address, and Baidu does except for `baidu-coding-anthropic::` models. `\ai status` says so when `endpoint` is ignored.
- With your own endpoint, only the key stored for that exact provider is used, or its environment variable.

Do not put a key in the endpoint. If the address looks as if it could hold one (a user name, a query, a path part of 16 characters or more), DBCrust hides the provider's error text and prints a one-line summary instead. A long deployment name has the same effect.

## Where a key is looked up

1. The provider's environment variable
2. The [secret store](/dbcrust/user-guide/secret-storage/), as `ai:<provider>`
3. The places used before 1.0, until you run `dbcrust secrets migrate`

If the store is locked, DBCrust stops and tells you to run `dbcrust secrets unlock`.

Every `[ai]` setting and its default is in the [configuration reference](/dbcrust/reference/configuration-reference/).
