---
title: SQL Server and Azure SQL
description: Connect to SQL Server or Azure SQL with a SQL login, handle its certificate, and run T-SQL.
---

DBCrust connects to SQL Server and Azure SQL with a SQL login and runs T-SQL. It is tested against SQL Server 2022.

| | |
|---|---|
| URL | `mssql://` or `sqlserver://` |
| In the release binaries | Yes |
| Desktop app | Yes |
| Read-only | Checked by DBCrust |
| Broker for agents | No |

## Connect

In your shell:

```bash
dbc mssql://alice@sql.example.com/shop
dbc "mssql://sa@localhost/master?trustServerCertificate=true"
dbc mssql://alice@sql.example.com%5CREPORTING/shop      # a named instance
dbc "docker://my-mssql/master?trustServerCertificate=true"
```

- The port defaults to 1433. Without a database you get the default one of the login.
- Leave the password out of the URL: DBCrust asks for it and keeps it in its [secret store](/dbcrust/user-guide/secret-storage/).
- A named instance is written `host%5CINSTANCE`, or `?instance=INSTANCE`. Its port comes from SQL Server Browser (UDP 1434), so do not give a port as well.
- A container is recognized by its image. DBCrust signs in as `sa` with `MSSQL_SA_PASSWORD` or `SA_PASSWORD`.

### The certificate

DBCrust checks the server's certificate. A new SQL Server, including the Docker image, has a self-signed one, so the connection is refused and the message lists your choices:

- With your own certificate authority (CA): `?ca_cert=/path/to/ca.pem`.
- With the certificate that SQL Server generates for itself: only `?trustServerCertificate=true` works, because its old format is never accepted.

:::caution
`trustServerCertificate=true` accepts any certificate. Someone on the network path can then pretend to be your server. Use it only for a local server.
:::

| URL option | Default | Meaning |
|---|---|---|
| `encrypt` | `true` | `true`: TLS for the whole session. `strict`: TLS before anything else (SQL Server 2022 and Azure). `false`: only the sign-in is encrypted |
| `trustServerCertificate` | `false` | Accept any certificate |
| `ca_cert` | | PEM or DER file of a CA to trust as well. Not together with `trustServerCertificate` |
| `hostNameInCertificate` | | Name in the certificate, when it is not the host |
| `application_name` | `dbcrust` | Name shown in `sys.dm_exec_sessions` |
| `intent` | | `readonly` routes to a readable replica. It does not prevent writes |
| `connect_timeout` | 15 | Seconds to connect and sign in |
| `max_rows` | 100,000 | Rows read from one result; `0` for no limit |

`mssql+tls://` is the same as `encrypt=true`. A saved password belongs to this exact server, instance, database, user and certificate choice.

## Run queries

One connection serves the whole session, so `SET` options, temporary tables and transactions last.

```sql
CREATE TABLE #big (id int);
INSERT INTO #big VALUES (1), (2);
SELECT count(*) FROM #big;
```

- End statements with `;`. `GO` belongs to `sqlcmd` and is not understood.
- A plain `SELECT` gets `TOP (100)`. One with `TOP`, `OFFSET`, `UNION`, `INTO` or `count(` is sent as you wrote it. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- A batch shows its first result. The others are dropped with a warning, and their statements still run. But when the first result goes over `max_rows`, DBCrust cancels the batch: the statements after it may not run.
- A statement with no result prints one row: `Rows affected`, or `Status` with a message.
- `USE shop` works and changes the prompt. `\c shop` opens a new session on that database.
- `EXPLAIN SELECT …` and `\e` return the estimated plan as XML, which SSMS can open. The statement is not run.
- Ctrl-C and `--timeout` cancel the statement on the server and the session continues. If the server does not answer within 5 seconds, DBCrust drops the connection, and temporary tables and open transactions are [lost](#limits).

## Browse

| Command | Shows |
|---|---|
| `\l` | Databases, with state, collation and compatibility level |
| `\c shop` | Switches to another database |
| `\dt` | Tables and views; `schema.name` outside `dbo` |
| `\d sales.orders` | Columns, defaults, indexes, constraints and references. Write `\d [Order Items]` for a name with spaces |
| `\di` | Indexes of all user tables |
| `\du` | Logins of the server |

## Values

| Type | You get |
|---|---|
| `bit` | `1` or `0` |
| `decimal`, `numeric` | Every digit: `12.3450` |
| `money`, `smallmoney` | Four decimals: `12.5000` |
| `float`, `real` | The shortest exact form: `0.1` |
| `date`, `time(n)`, `datetime2(n)` | `2026-02-28`, `13:14:15.123`, `2026-02-28 13:14:15.1234567` |
| `datetime`, `smalldatetime` | `2026-02-28 13:14:15.003`, `2026-02-28 13:14:00` |
| `datetimeoffset(n)` | Local time and offset: `2026-02-28 13:14:15 +05:30` |
| `uniqueidentifier` | `6F9619FF-8B86-D011-B42D-00C04FC964FF` |
| `binary`, `varbinary`, `image` | `0x…`, cut at 1,024 bytes, also in JSON and CSV |
| Text types, `xml` | The text, cut at 1,000,000 characters, also in JSON and CSV |
| `NULL` | `null` in JSON, `NULL` in tables and CSV |

A cell that was cut ends with `… [truncated; 2048 bytes]`, the size of the whole value. `truncated` in JSON counts rows only. To read a long binary value, select it in parts with `SUBSTRING`.

`geography`, `geometry` and `hierarchyid` are not read. Use `.ToString()` or `.STAsText()` in the query.

## Read-only

```bash
dbc mssql://alice@sql.example.com/shop --read-only
```

DBCrust then accepts one `SELECT`, `WITH … SELECT` or the `EXPLAIN` of one at a time, and refuses the rest with exit code 4:

- writes, DDL, `SELECT … INTO`, grants, transactions, `SET`, `USE`, `DECLARE` and flow control;
- `EXEC` and every procedure named `sp_…` or `xp_…`, quoted or not;
- `OPENROWSET`, `OPENQUERY`, `OPENDATASOURCE`, `OPENXML`, `BULK`, linked servers and the functions that read server files;
- `DBCC`, `BACKUP`, `RESTORE`, `KILL`, `WAITFOR` and other administration;
- `NEXT VALUE FOR`, the lock hints `UPDLOCK`, `XLOCK` and `TABLOCKX`, and the hints `USE HINT` and `USE PLAN`.

Put brackets around a column named like one of these words: `[update]`.

SQL Server has no read-only session, so this check reads the text and nothing more. A `SELECT` can still call a CLR function with side effects. The hard limit is a login that cannot write:

```sql
CREATE LOGIN dbcrust_ro WITH PASSWORD = '…';
CREATE USER dbcrust_ro FOR LOGIN dbcrust_ro;
ALTER ROLE db_datareader ADD MEMBER dbcrust_ro;
DENY INSERT, UPDATE, DELETE, EXECUTE, ALTER ON SCHEMA::dbo TO dbcrust_ro;
```

## Agents

The broker does not accept SQL Server (`unsupported_engine`): it cannot prove that the login is unable to write. An agent can use a session with `--read-only` and the login above, but then it runs as you and can reach the password. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- **A lost transaction is not noticed.** If the connection drops while a transaction is open, the next statement runs on a new connection, outside any transaction. After a connection error, check what was committed before you write again.
- Only SQL logins. Windows, Kerberos and Microsoft Entra ID sign-in are not supported, nor are client certificates.
- A named instance does not work through an SSH tunnel. Use the TCP port of the instance instead.
- `MultiSubnetFailover`, table-valued parameters, bulk insert and `EXPLAIN ANALYZE` are not supported.
