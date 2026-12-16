---
title: Redis and Valkey
description: Type redis-cli commands in DBCrust, browse keys without blocking the server, and limit a session to reads.
---

With Redis you type the commands you know from `redis-cli`, and the replies come back as tables. Valkey, KeyDB and Dragonfly speak the same protocol.

| | |
|---|---|
| URL | `redis://` or `valkey://`; `rediss://` or `valkeys://` for TLS |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc redis://localhost:6379
dbc rediss://alice@cache.example.com:6380/2
dbc "redis+unix:///run/redis/redis.sock?db=2"
dbc docker://my-redis
```

- The address defaults to `127.0.0.1:6379` and the database number to 0.
- `alice` is an ACL user. Leave it out for the `default` user.
- Leave the password out of the URL: DBCrust asks for it when the server wants one, and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).
- `rediss://` always checks the certificate and the host name. This cannot be turned off.
- A container is recognized by its image name. Its password is read from `REDIS_PASSWORD`.

| URL option | Default | Meaning |
|---|---|---|
| `tls=true` | off | TLS on a `redis://` URL |
| `connect_timeout` | 10 | Seconds to wait for a connection |
| `max_rows` | 10,000 | Rows shown from one reply |
| `scan_limit` | 1,000 | Keys listed by `\dt` |
| `sample_size` | 20 | Members shown by `\d` |
| `db`, `user` | | Database and user of a Unix socket URL |

## Run queries

One line is one command, split the way `redis-cli` splits it:

```text
HGETALL user:42
SET greeting "hello world"
ZRANGE leaderboard 0 9 WITHSCORES
```

- `"double quotes"` understand `\n \r \t \b \a \\ \" \xHH`. `'single quotes'` only understand `\'`.
- In a script file, write one command per line. Blank lines and lines that start with `#` are skipped.
- A reply is read whole before any of it is shown. `max_rows` limits what you see, not what the server sends, so limit large collections in the command itself: `LRANGE k 0 99`.

:::caution
Redis cannot cancel a running command. Ctrl-C and `--timeout` only stop waiting: a slow `KEYS *` keeps the server busy.
:::

## Browse

| Command | Shows |
|---|---|
| `\dt` | Keys and their types, found with `SCAN`, never `KEYS` |
| `\d user:42` | Type, time to live, memory, length, encoding and the first members of a key |
| `\l` | Databases that hold keys |
| `\c 3` | Switches to database 3 |

Tab completes command names, then key names.

## Values

| Reply | Columns |
|---|---|
| Text, number, `OK`, nil | `value` |
| List | `index`, `value` |
| Set | `value` |
| `HGETALL`, `CONFIG GET`, `XINFO STREAM` | `field`, `value` |
| `… WITHSCORES`, `ZPOPMIN`, `ZPOPMAX` | `member`, `score` |
| `SCAN`, `SSCAN` | `cursor`, `value` |
| `HSCAN` | `cursor`, `field`, `value` |
| `ZSCAN` | `cursor`, `member`, `score` |
| `XRANGE`, `XREVRANGE` | `id`, `field`, `value`, one row per field |
| `XREAD` | `stream`, `id`, `field`, `value` |
| `XINFO GROUPS`, `XINFO CONSUMERS` | One column per field |
| `INFO` | `section`, `key`, `value` |

A nested reply is JSON text. Bytes that are not valid UTF-8 print as `\xNN`.

## Read-only

```bash
dbc redis://cache.example.com --read-only
```

DBCrust then accepts only the commands on this list. Everything else is refused with exit code 4, including commands it does not know.

| Kind | Accepted |
|---|---|
| Keys and strings | `GET MGET STRLEN GETRANGE SUBSTR LCS EXISTS TYPE TTL PTTL EXPIRETIME PEXPIRETIME DUMP RANDOMKEY DBSIZE SCAN SORT_RO` |
| Bitmaps, geo, HyperLogLog | `BITCOUNT BITPOS GETBIT BITFIELD_RO PFCOUNT GEOPOS GEODIST GEOHASH GEOSEARCH GEORADIUS_RO GEORADIUSBYMEMBER_RO` |
| Hashes | `HGET HMGET HGETALL HKEYS HVALS HLEN HEXISTS HSTRLEN HRANDFIELD HSCAN` |
| Lists | `LRANGE LLEN LINDEX LPOS` |
| Sets | `SMEMBERS SCARD SISMEMBER SMISMEMBER SRANDMEMBER SINTER SUNION SDIFF SINTERCARD SSCAN` |
| Sorted sets | `ZRANGE ZRANGEBYSCORE ZRANGEBYLEX ZREV* ZCARD ZCOUNT ZLEXCOUNT ZSCORE ZMSCORE ZRANK ZRANDMEMBER ZINTER ZUNION ZDIFF ZSCAN` |
| Streams | `XRANGE XREVRANGE XLEN XPENDING`, `XREAD` without `BLOCK`, `XINFO STREAM`, `GROUPS` and `CONSUMERS` |
| Server | `PING ECHO TIME INFO LASTSAVE ROLE`, `MEMORY USAGE`, `STATS` and `DOCTOR`, `OBJECT ENCODING`, `IDLETIME`, `REFCOUNT` and `FREQ`, `CLIENT INFO`, `GETNAME` and `ID`, `COMMAND`, `PUBSUB CHANNELS`, `NUMSUB` and `NUMPAT` |

Some refusals may surprise you: `KEYS` (use `SCAN`), `CONFIG` even with `GET`, `SORT` (use `SORT_RO`), scripts and functions, and every blocking command.

This check reads the text only. The hard limit is an ACL user that can only read. Create it on the server:

```text
ACL SETUSER dbcrust-ro on >PASSWORD ~* resetchannels -@all +@read -@dangerous +info +scan +type +ttl +pttl +object|encoding +memory|usage
```

## Agents

The broker does not accept Redis (`unsupported_engine`). An agent can use a session with `--read-only`, but then it runs as you and can reach the password. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- These commands would change the shared connection and are never sent: `SUBSCRIBE` and the like, `MONITOR`, `SYNC`, `MULTI`, `EXEC`, `WATCH`, `SELECT` (use `\c 3`), `AUTH`, `HELLO`, and `CLIENT REPLY`, `TRACKING` and `CACHING`. Use `redis-cli` for them.
- Not supported: Redis Cluster, Sentinel, client certificates, a private certificate authority (CA), RESP3 and query plans.
