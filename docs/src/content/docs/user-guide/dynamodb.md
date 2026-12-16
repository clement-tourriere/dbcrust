---
title: Amazon DynamoDB
description: Read DynamoDB tables with key lookups or a PartiQL SELECT, and see what each read costs. Needs a source build.
---

You can read DynamoDB with commands such as `query` and `get`, or with a PartiQL `SELECT`. DBCrust has no way to write to it.

| | |
|---|---|
| URL | `dynamodb://` or `ddb://`; `dynamodb+http://` without TLS |
| In the release binaries | No |
| Desktop app | No |
| Read-only | The client has no write |
| Broker for agents | No |

:::note
DynamoDB is not in the release binaries or the Python package. [Build DBCrust from source](/dbcrust/user-guide/development/#build-features) with Rust 1.94.1 or later. `aws` adds S3, DynamoDB and CloudWatch Logs; `dynamodb` adds only this one:

```bash
cargo install --path . --locked --features aws
```
:::

## Connect

In your shell:

```bash
dbc 'dynamodb://eu-west-1?profile=prod-ro'
dbc 'dynamodb://eu-west-1/Orders?profile=prod-ro'
dbc 'dynamodb+http://local:local@localhost:8000?region=us-east-1'   # DynamoDB Local
```

- The host is the region. Any other host is an endpoint. Without a host, the region comes from `?region=`, the profile or `AWS_REGION`.
- The path is the default table. `\c Orders` changes it.
- Credentials work as they do for [S3](/dbcrust/user-guide/s3/#credentials): prefer `?profile=`. A saved secret key belongs to this endpoint, region, table and access key.

| URL option | Default | Meaning |
|---|---|---|
| `consistent_read` | `false` | Strongly consistent reads. They cost twice as much and do not work on global indexes |
| `max_rows` | 1,000 | Items of a result, at most 100,000 |
| `max_pages` | 10 | Requests for one command, at most 1,000 |
| `scan_limit` | 1,000 | Tables listed by `\dt` and completion |

`region`, `endpoint`, `profile`, `session_token`, `role_arn`, `external_id`, `session_name`, `ca_cert`, `connect_timeout`, `operation_timeout` and `max_attempts` are the same as for [S3](/dbcrust/user-guide/s3/#credentials).

## Run queries

:::caution
DynamoDB bills what a request reads, not what it returns. `scan`, and a `SELECT` without a condition on the partition key, read the whole table up to the limit. Use `query` or `get` when you know the key.
:::

| Command | Result |
|---|---|
| `tables [-n N]` | Tables |
| `describe [TABLE]` | Keys, indexes, billing, approximate size |
| `get [TABLE] KEY=VALUE [SORTKEY=VALUE]` | One item |
| `query [TABLE] KEY=VALUE [SORTKEY=VALUE]` | The items of a partition. `SORTKEY^=PREFIX` matches a prefix; `--index`, `-n N` and `--desc` also work |
| `scan [TABLE] [--index I] [-n N]` | Items, read in no order |
| `SELECT … FROM "Orders" WHERE …` | PartiQL. `"Orders"."ByStatus"` reads an index |
| `help` | These commands |

You can leave the table out when the connection has a default one.

```text
query customer=acme --desc
```

```text
customer | ts | addr             | tags      | total
---------+----+------------------+-----------+------
acme     |  3 | {"city":"Paris"} | ["a","b"] |   3.5
acme     |  2 | {"city":"Paris"} | ["a","b"] |   2.5
acme     |  1 | {"city":"Paris"} | ["a","b"] |   1.5
(3 rows)
```

- You write key values as text. DBCrust converts them to the type of the key, and refuses a wrong key before it reads anything. Binary keys are base64.
- After each command, a message on standard error says how much capacity it used, and whether the result was cut.
- PartiQL has no `LIMIT`. `--max-rows` bounds the rows printed. To bound what is read, and billed, set `max_rows` and `max_pages` in the URL.
- In a script file, write one command per line. A `SELECT` may span lines and ends with `;`.

## Browse

| Command | Shows |
|---|---|
| `\dt`, `\l` | Tables of the region |
| `\c Orders` | Changes the default table |
| `\d Orders` | Keys and indexes. Other attributes are not listed, because finding them means reading items |

## Values

The columns are the keys, then every other attribute found in the result. Beyond 200 attributes, the rest goes into one JSON column named `_other`. When nothing matches, there are no columns.

| Type | You get |
|---|---|
| Number | The exact text DynamoDB sent |
| Binary | base64 |
| Set, list, map | Compact JSON |
| Null or missing attribute | `null` in JSON, `NULL` in tables and CSV |

## Read-only

There is no command that writes, with or without `--read-only`. The only PartiQL accepted is one `SELECT`. What the credentials could do elsewhere is decided by IAM. This policy can only read, and refuses full scans through PartiQL:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow",
      "Action": ["dynamodb:ListTables", "dynamodb:DescribeTable", "dynamodb:GetItem", "dynamodb:Query", "dynamodb:Scan"],
      "Resource": "*" },
    { "Effect": "Allow", "Action": "dynamodb:PartiQLSelect",
      "Resource": "arn:aws:dynamodb:eu-west-1:123456789012:table/Orders",
      "Condition": { "Bool": { "dynamodb:FullTableScan": "false" } } }
  ]
}
```

Leave `dynamodb:Scan` out to refuse the `scan` command too.

## Agents

The broker does not accept DynamoDB (`unsupported_engine`): it cannot prove what IAM allows. An agent can use `dbcrust` directly, but then it runs as you, with your AWS credentials. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- Not supported: writing, filters on `scan`, parallel scans, batches, streams and backups.
- DynamoDB Local accepts any credentials and knows only part of PartiQL. Test a statement against AWS before you rely on it.

| Message | What to do |
|---|---|
| `ResourceNotFoundException` | Check the region and endpoint; `tables` lists what is there |
| `UnrecognizedClientException`, `InvalidSignatureException` | Check the keys, and that they belong to this endpoint |
| `ExpiredTokenException` | Sign in again, for example with `aws sso login` |
| `AccessDeniedException` | The policy lacks the action of this command. Connecting works without `ListTables` and `DescribeTable` |
| `ThrottlingException`, `ProvisionedThroughputExceededException` | Wait, or lower the limit |
