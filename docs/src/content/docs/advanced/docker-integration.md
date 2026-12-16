---
title: Connect to a container
description: Open a database that runs in Docker by its container name, even when its port is not published.
---

Use the name of a container instead of an address:

```bash
dbc docker://                                # choose a running database container
dbc docker://my-postgres
dbc docker://alice@my-postgres/shop          # another user or database
```

DBCrust finds the engine from the image, the port from the container, and the user, password and database from its environment. Tab completes container names. In the prompt, `\docker` lists the database containers.

## What is recognized

| Engine | Image name contains | Environment variables read |
|---|---|---|
| PostgreSQL | `postgres`, `postgis`, `pgvector`, or `pg` as in `timescale/timescaledb:latest-pg16` | `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_DB`, or `PGUSER`, `PGPASSWORD`, `PGDATABASE` |
| MySQL, MariaDB | `mysql`, `mariadb`, `percona` | `MYSQL_USER`, `MYSQL_PASSWORD` or `MYSQL_ROOT_PASSWORD`, `MYSQL_DATABASE` |
| ClickHouse | `clickhouse` | `CLICKHOUSE_USER`, `CLICKHOUSE_PASSWORD`, `CLICKHOUSE_DB` |
| MongoDB | `mongo` | `MONGO_INITDB_ROOT_USERNAME`, `MONGO_INITDB_ROOT_PASSWORD`, `MONGO_INITDB_DATABASE` |
| Elasticsearch | `elastic` | `ELASTIC_USERNAME`, `ELASTIC_PASSWORD`, `ELASTIC_INDEX`, or the same with `ES_` |
| Redis, Valkey, KeyDB, Dragonfly | their names | `REDIS_PASSWORD` |
| SQL Server | `mssql`, `azure-sql-edge` | `MSSQL_SA_PASSWORD` or `SA_PASSWORD` |
| InfluxDB | `influxdb` | `INFLUXDB_ADMIN_USER`, `INFLUXDB_ADMIN_PASSWORD`, `INFLUXDB_DB`; for version 2 `DOCKER_INFLUXDB_INIT_USERNAME`, `DOCKER_INFLUXDB_INIT_ADMIN_TOKEN`, `DOCKER_INFLUXDB_INIT_BUCKET` |

For another image, publish the port and connect with the URL of the engine. Options of the engine go at the end, as in any URL: `docker://my-mssql/master?trustServerCertificate=true`.

With Docker Compose, use the container name that `docker ps` shows, for example `shop-db-1`.

## Which Docker is used

DBCrust talks to the same Docker as your `docker` command: the context in `DOCKER_CONTEXT`, then `DOCKER_HOST`, then your current context, then the default socket. Docker Desktop, OrbStack and Colima need no setup. Contexts over SSH or TLS are not supported.

## How the container is reached

DBCrust tries these routes and uses the first one that answers. The first three take about 2 seconds in all.

1. The published port, on this computer.
2. The container's OrbStack domain, with OrbStack.
3. The container's own address.
4. A relay through `docker exec`. It needs `socat`, `perl` or `nc` in the image, which the usual database images have. It installs and publishes nothing, listens on a port of this computer only, and ends with your session.

A VPN often blocks routes 2 and 3. The relay then takes over.

## When nothing works

```text
Couldn't reach 'shop-postgres-1'.
Port 5432 isn't published, and the container address didn't respond. A VPN may be blocking that route. This image has no supported forwarding helper (needs socat, perl or nc).
```

Publish the port, on this computer only, and create the container again:

```yaml
services:
  postgres:
    ports: ["127.0.0.1::5432"]   # a free port; DBCrust finds it
```

`Docker isn't reachable` means that Docker is not running, or that your user may not use its socket. `docker ps` must work first.
