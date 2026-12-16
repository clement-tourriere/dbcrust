---
title: White Dragon
description: Search a White Dragon server with qualifiers, SQL or a JSON request.
---

White Dragon is a search server with one table, `documents`. DBCrust reads the fields and indexes of that table from the server.

| | |
|---|---|
| URL | `white-dragon://`, `whitedragon://` or `wd://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | The API can only search |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc white-dragon://127.0.0.1:7700
dbc "white-dragon://search.example.com:443?tls=true"    # HTTPS
```

- The port defaults to 7700, with plain HTTP. Add `?tls=true` for HTTPS, with the HTTPS port of the server.
- If the server wants a user and a password, put both in the URL: DBCrust does not ask for them here. Use `?tls=true` then, because plain HTTP sends them unencrypted. They also stay in your shell history.
- The server must offer version 3 of its schema API and version 6 of its search protocol (WDSP). An older one is refused.

## Run queries

You can write a search in three ways.

**Qualifiers** name a field or an index. A word alone searches the default set of the server.

```bash
dbc white-dragon://127.0.0.1:7700 -c 'headline:storage OR visibility:public'
dbc white-dragon://127.0.0.1:7700 -c 'patch.code:credential AND NOT patch.secrets:false-positive'
dbc white-dragon://127.0.0.1:7700 -c 'body.*:/Immutable\s+splits/ case:sensitive'
```

`body.*` searches the field and each of its indexes.

**SQL** returns the stored fields you choose, or counts:

```sql
SELECT headline, priority FROM documents
WHERE body.tokens MATCH 'Immutable' AND priority >= 8
  AND visibility IN ('public', 'internal')
LIMIT 20;

SELECT month(published), COUNT(*) FROM documents
WHERE headline MATCH 'Dragon'
GROUP BY month(published)
ORDER BY month(published) DESC
LIMIT 12;
```

`MATCH` needs a text index, equality an exact one, comparisons a range index, and `GROUP BY` a columnar field.

**JSON** is sent as the complete search request. Use it to sort by a field or to aggregate:

```json
{"q": "headline:Dragon", "limit": 10,
 "sort": {"named_field": "rating", "direction": "desc"}}
```

```json
{"q": "headline:Dragon",
 "aggregation": {"terms": {"field": "visibility", "size": 10, "order": "count_desc"}}}
```

```json
{"q": "headline:Dragon",
 "aggregation": {"date_histogram": {"field": "published", "interval": "month", "size": 12, "order": "key_desc"}}}
```

## Browse

`\d documents` lists every field with its type, then the indexes with their kind, tokenizer and transforms. Tab completes fields and indexes.

DBCrust reads the schema once, when it connects. If the server holds several schemas you see all their fields; a field with two definitions has the type `VARIANT<…>`.

## Values

- `SELECT *` returns `split_id`, `doc_id`, `id` and `score`, then every stored field, then `snippet` and `index`. A field with one of those names is shown as `fields.score`.
- Text and keyword fields can hold several values. They print as JSON text.
- A field that a document does not have is null.

## Read-only

The server's API only searches, so there is nothing to write with. `--read-only` is accepted and refuses an empty request.

## Agents

The broker does not accept White Dragon. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/) to use it directly.

## Limits

- There is one table, and query plans are not available.
