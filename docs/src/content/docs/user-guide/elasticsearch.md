---
title: Elasticsearch
description: Query Elasticsearch indices with SQL, and see which fields can be filtered, sorted or grouped.
---

DBCrust sends SQL to Elasticsearch's own SQL API. It quotes index names for you and leaves out the fields that API cannot return.

| | |
|---|---|
| URL | `elasticsearch://`, `elastic://` or `es://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust; the SQL API only reads |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc elasticsearch://localhost:9200
dbc "elasticsearch://elastic@es.example.com:9200?ssl=true"
dbc docker://my-elasticsearch
```

- The port defaults to 9200.
- Without `ssl=true` the connection is plain HTTP, and the password travels unencrypted.
- With `ssl=true` the certificate is checked. `verify_certs=false` turns the check off; keep it for a local test server.
- `timeout=60` stops a request after 60 seconds, the first connection included. The most is 86400. The limit of a statement, 30 seconds by default, still applies: raise it with `--timeout`.
- Leave the password out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).
- For a container, DBCrust reads `ELASTIC_USERNAME`, `ELASTIC_PASSWORD` and `ELASTIC_INDEX`, or the same names with `ES_`.

## Run queries

Type an index name as it is, with its dots and dashes:

```sql
SELECT author.login, COUNT(*) AS commits
FROM commits-2026.01.01
GROUP BY author.login
ORDER BY commits DESC
LIMIT 10;
```

- A plain `SELECT` without `LIMIT` returns at most 100 rows. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- `~` matches a regular expression in Lucene syntax: `WHERE message ~ 'AKIA[0-9A-Z]{16}'`. Lucene has no flag to ignore case, so `~*` and `!~*` are refused.
- The SQL API cannot return arrays. For `SELECT *`, DBCrust looks at one sample document, leaves out its array and nested fields, and names them in a note. If you still get `Arrays are not supported`, name your fields.
- `\cs` lets you choose the columns of a wide index.
- `\e` shows the Elasticsearch query that the SQL becomes.

## Browse

| Command | Shows |
|---|---|
| `\dt` | Indices |
| `\d logs-2026.01.01` | Every field, with nested fields and variants such as `message.keyword`, and what you can do with it |

| Capability | You can |
|---|---|
| `select` | Return the field |
| `filter` | Use it in `WHERE` |
| `search` | Search its text |
| `group` | Use it in `GROUP BY` |
| `agg` | Aggregate it, for example with `COUNT` or `SUM` |
| `sort` | Use it in `ORDER BY` |
| `math` | Calculate with it |
| `range` | Compare it with `BETWEEN`, `<` and `>` |
| `geo` | Use it in geographic queries |

A `text` field cannot be grouped or sorted. Use its `.keyword` variant when it has one.

## Values

An object or an array in a result is compact JSON text in `json`, `jsonl`, `csv` and Python, and is formatted in tables. A null is `null` in JSON.

## Read-only

```bash
dbc elasticsearch://elastic@es.example.com --read-only
```

DBCrust then accepts only `SELECT`, `SHOW`, `DESCRIBE` and `EXPLAIN` (exit code 4 otherwise). The SQL API has no statement that writes, with or without the option.

## Agents

The broker does not accept Elasticsearch. An agent can use a session with `--read-only`, but then it runs as you and can reach the password. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- The SQL API has no `JOIN`.
- After `--timeout` or Ctrl-C DBCrust stops waiting. The server may finish the query on its own.
