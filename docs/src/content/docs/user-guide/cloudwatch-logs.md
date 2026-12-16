---
title: Amazon CloudWatch Logs
description: Run Logs Insights queries over a time window and see how much they scan. Needs a source build.
---

You can run Logs Insights queries and read recent log events. DBCrust has no way to write to CloudWatch.

| | |
|---|---|
| URL | `cloudwatch://` or `cwlogs://`; `cloudwatch+http://` without TLS |
| In the release binaries | No |
| Desktop app | No |
| Read-only | The client has no write |
| Broker for agents | No |

:::note
CloudWatch Logs is not in the release binaries or the Python package. [Build DBCrust from source](/dbcrust/user-guide/development/#build-features) with Rust 1.94.1 or later. `aws` adds S3, DynamoDB and CloudWatch Logs; `cloudwatch` adds only this one:

```bash
cargo install --path . --locked --features aws
```
:::

## Connect

In your shell:

```bash
dbc 'cloudwatch://eu-west-1?profile=prod-ro'
dbc 'cloudwatch://eu-west-1/aws/lambda/orders?profile=prod-ro&since=15m'
```

- The host is the region. Any other host is an endpoint. Without a host, the region comes from `?region=`, the profile or `AWS_REGION`.
- The path is a log group, here `/aws/lambda/orders`. If no group has exactly that name, it selects every group that starts with it, at most 50. Outside `/aws/`, write the leading slash twice: `cloudwatch://eu-west-1//my-app`.
- Credentials work as they do for [S3](/dbcrust/user-guide/s3/#credentials): prefer `?profile=`. A saved secret key belongs to this endpoint, region, log group and access key.

| URL option | Default | Meaning |
|---|---|---|
| `groups` | | More groups, separated by commas. `prefix*` works |
| `since` | `1h` | Time window of a query that names none |
| `max_window` | `7d` | The widest window allowed |
| `max_scan_gb` | No limit | Stop a running query that has scanned more than this. Not a limit on the bill |
| `query_timeout` | The configured one, 30 s | Seconds. `0` leaves the 60 minutes of the service |
| `max_rows` | 1,000 | Rows of a result, at most 10,000 |
| `max_pages` | 20 | Requests for one listing |
| `scan_limit` | 1,000 | Groups listed by `\dt` and completion |

`region`, `endpoint`, `profile`, `session_token`, `role_arn`, `ca_cert` and the connection timeouts are the same as for [S3](/dbcrust/user-guide/s3/#credentials).

## Run queries

:::caution
Logs Insights bills every gigabyte it scans. Keep the window short. `max_scan_gb` helps, but it is not a cap: DBCrust checks it from time to time, so a query can scan more, or end, before it is stopped.
:::

```text
since 1h fields @timestamp, @message | filter @message like /timeout/ | limit 3
between 2026-01-04 08:00 and 2026-01-04 09:30 stats count(*) by bin(5m)
--group /aws/lambda/orders,/aws/lambda/users* fields @message | limit 20
```

Put the window and the groups before the query. A duration is `90s`, `30m`, `2h`, `1d`, `1w` or a mix such as `1h30m`. A time is `2026-01-04T08:00:00Z`, `2026-01-04 08:00` or `2026-01-04` (both UTC), or `now`.

The query starts with `fields`, `filter`, `filterIndex`, `stats`, `parse`, `sort`, `limit`, `display`, `dedup`, `pattern`, `diff`, `unnest` or `anomaly`. It ends at `;`, at an empty line or at the end of the file.

- After each query, a message on standard error says how many records matched and how many bytes were scanned.
- Ctrl-C, `--timeout`, `max_scan_gb` and an error all stop the query on the server. The message says whether the stop was confirmed. If not, the query may run, and bill, for up to 60 minutes.
- A window wider than `max_window` is refused before anything is sent.

| Command | Result |
|---|---|
| `groups [PREFIX] [-n N]` | Log groups, with retention and size |
| `streams [GROUP] [-n N]` | The most recently active streams, 20 by default |
| `tail [GROUP] [--since 5m] [--filter PATTERN] [-n N]` | Recent events, oldest first, 100 by default. It does not follow. `PATTERN` is a [CloudWatch filter pattern](https://docs.aws.amazon.com/AmazonCloudWatch/latest/logs/FilterAndPatternSyntax.html) |
| `use [GROUP,GROUP…]` | Selects the groups of the next queries, or shows them |
| `help` | These commands |

## Browse

| Command | Shows |
|---|---|
| `\dt`, `\l` | Log groups |
| `\c GROUP` | Selects a group, or several with `prefix*` |
| `\d GROUP` | Retention, size, encryption and the five most recent streams |

None of these starts a billed query.

## Values

The columns are the fields of your query, in your order. A field that a row does not have is `NULL`. A name used twice gets `_2`. `@ptr` is hidden. A result that reaches `max_rows` has `truncated` set to `true` in JSON, even if there were no more rows.

## Read-only

There is no command that writes, with or without `--read-only`. What the credentials could do elsewhere is decided by IAM. For a hard limit, use a policy like this one:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow",
      "Action": ["logs:StartQuery", "logs:GetQueryResults", "logs:StopQuery", "logs:FilterLogEvents",
                 "logs:DescribeLogStreams"],
      "Resource": "arn:aws:logs:eu-west-1:123456789012:log-group:/aws/lambda/orders*:*" },
    { "Effect": "Allow", "Action": ["logs:DescribeLogGroups"], "Resource": "*" }
  ]
}
```

Logs often contain personal data and credentials. Read-only does not hide them: use CloudWatch data protection policies.

## Agents

The broker does not accept CloudWatch Logs (`unsupported_engine`): it cannot prove what IAM allows. An agent can use `dbcrust` directly, but then it runs as you, with your AWS credentials. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- Not supported: writing, SQL or PPL queries, live tail, groups of other accounts, and CloudWatch metrics.
- This connector is tested against a simulated server: no local emulator runs Logs Insights.

| Message | What to do |
|---|---|
| `no log group selected` | Add a group to the URL, type `use GROUP`, or start the query with `--group` |
| `MalformedQueryException` | The message says where the syntax error is |
| `ResourceNotFoundException` | Check the region; `groups` lists what is there |
| `LimitExceededException` | 30 queries already run in this region. Wait for one to end |
| `request timed out … the query was stopped` | Raise `query_timeout` |
| `AccessDeniedException` | The policy lacks an action from the list above |
