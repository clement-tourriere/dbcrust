---
title: MongoDB
description: Query MongoDB with a subset of SQL or with shell-style find and aggregate commands.
---

You can query MongoDB with a `SELECT` or with `db.<collection>.find(…)` and `.aggregate([…])`. DBCrust does not insert, update or delete documents.

| | |
|---|---|
| URL | `mongodb://` or `mongodb+srv://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc mongodb://alice@db.example.com:27017/shop
dbc "mongodb://alice@db.example.com/shop?authSource=admin&tls=true"
dbc mongodb+srv://alice@cluster.example.mongodb.net/shop
dbc docker://my-mongo
```

- The port defaults to 27017.
- Leave the password out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).
- Options after `?` go to the MongoDB driver: `authSource`, `tls`, `replicaSet`, `retryWrites` and so on. If a correct password is refused, try `authSource=admin`.
- For a container, DBCrust reads `MONGO_INITDB_ROOT_USERNAME`, `MONGO_INITDB_ROOT_PASSWORD` and `MONGO_INITDB_DATABASE`.

## Run queries

### With SQL

A `SELECT` runs as one MongoDB `find`.

```sql
SELECT name, "addr.city" FROM users WHERE age >= 25 AND name LIKE 'a%';
```

```text
name | addr.city
-----+----------
Ada  | Paris
(1 row)
```

This is the whole grammar. Anything else is an error, before anything is sent:

```text
SELECT * | field [, field …] | count(*)
FROM collection
[WHERE condition] [ORDER BY field [ASC | DESC] [, …]] [LIMIT n] [OFFSET m]
```

- **Fields** are names or paths into nested documents (`addr.city`). Use double quotes for a name with `-`, spaces or a leading digit: `FROM "2024-logs"`. A name cannot start with `$`. `_id` is returned only if you ask for it or use `*`.
- A field may be written with its collection: `users.name` is `name`. A field that has the collection's own name is `users.users`.
- **Conditions** combine `AND`, `OR`, `NOT` and parentheses over `=  !=  <>  <  <=  >  >=`, `IN`, `NOT IN`, `BETWEEN`, `IS [NOT] NULL`, `LIKE`, `ILIKE` and the regex operators `~`, `~*`, `!~`, `!~*`.
- **Literals** are numbers, `'text'`, `true` and `false`. `'02134'` stays text. The one exception is `_id = '<24 hex digits>'`, which is an ObjectId. An integer beyond 64 bits is an error.
- `IS NULL` matches a null field and a missing field. `= NULL` is an error.
- `LIKE` ignores case and must match the whole value. In a regex the pattern is used as you wrote it.
- `count(*)` takes a `WHERE` but no `ORDER BY`, `LIMIT` or `OFFSET`.

A date needs the shell form below: `'2026-01-01'` is text and never matches a date.

### With shell commands

```text
db.users.find({"age": {"$gte": 30}}, {"name": 1, "age": 1}).sort({"age": -1}).limit(2)
```

```text
_id | name | age
----+------+----
  4 | NULL |  51
  1 | Ada  |  36
(2 rows)
```

| Command | Result |
|---|---|
| `db.users` or `users` | The first 100 documents |
| `db.users.find(filter, projection)` | Both arguments are optional |
| `.sort({…})`, `.skip(n)`, `.limit(n)` | After `find`, each at most once. Sort values are `1` or `-1`; `limit` is 1 or more |
| `db.users.aggregate([…])` | The result of a pipeline, one document per row |
| `db.stats()` | Database statistics. `dbStats` and `db.runCommand({ dbStats: 1 })` do the same |

Arguments are strict JSON: double quotes around every name and string, and no `ObjectId(…)` or `ISODate(…)`. Write typed values as Extended JSON:

```text
db.orders.find({"created_at": {"$gte": {"$date": "2026-01-01T00:00:00Z"}}})
db.orders.find({"_id": {"$oid": "507f1f77bcf86cd799439011"}})
```

`\find <collection> [filter] [projection] [limit]` and `\aggregate <collection> <pipeline>` run the same queries as backslash commands.

Without a limit of your own, you get at most 100 documents, from a pipeline too. A pipeline that writes is not limited. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).

### Collections, databases and indexes

These change the server. `DROP` deletes data at once, without a confirmation.

```sql
CREATE COLLECTION orders;
DROP COLLECTION IF EXISTS orders;
CREATE DATABASE shop;
DROP DATABASE IF EXISTS shop;
```

| Command | Effect |
|---|---|
| `\cmi orders status` | Creates an ascending index on one field |
| `\cmi orders created desc` | The same with a type: `desc`, `text` or `hash` |
| `\ddmi orders status_1` | Drops an index by name |

With `-o json`, `CREATE` and `DROP` print one row with a message.

The collection must exist. `_id_` cannot be dropped. For compound, unique, partial or TTL indexes use `mongosh`.

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases |
| `\c shop` | Switches to another database |
| `\collections` | Collections (`\dt` adds views and system collections) |
| `\dc users` | Fields found in a collection, with their types, and its indexes. `\d users` does the same |
| `\dmi` | Indexes of all collections, except `_id_` |
| `\mstats` | Number of documents and size of the database |
| `\search articles "query plan"` | At most 10 documents found by MongoDB text search. It needs a text index |

## Values

The columns of a result are all the fields found in the documents it returned. With a projection they are the fields you asked for, in your order.

| Type | In `json`, `jsonl`, `csv` and Python |
|---|---|
| Date | `2026-01-01T00:00:00Z`, with milliseconds when they are not zero |
| ObjectId | Its 24 hex digits |
| Document, array | Compact MongoDB Extended JSON |
| Binary | `{"$binary":{"base64":"…","subType":"00"}}` |
| `null` or a missing field | `null` |

A table shows documents and arrays in a shorter form. There, `null` prints as `NULL` and a missing field is an empty cell.

When nothing matches and you named no fields, DBCrust cannot know the columns: `columns` is `[]`.

## Read-only

```bash
dbc mongodb://alice@db.example.com/shop --read-only
```

DBCrust then refuses `CREATE`, `DROP`, `$out`, `$merge`, `\cmi` and `\ddmi`, with exit code 4. It checks the text only. MongoDB has no read-only session, so a user with the `read` role is the hard limit.

Without `--read-only`, `$out` and `$merge` in a pipeline do write to a collection.

## Agents

The broker does not accept MongoDB. An agent can use a session with `--read-only`, but then it runs as you and can reach the password. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- `SELECT` has no `JOIN`, subquery, `GROUP BY`, `DISTINCT`, alias, function or comparison of two fields. Use `aggregate`.
- There is no query plan: `\e` is refused.
- There is no `\du` and no document write.
