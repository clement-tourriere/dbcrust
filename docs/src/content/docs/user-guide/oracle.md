---
title: Oracle Database
description: Connect to Oracle Database 19c or later without Oracle Instant Client, run SQL and PL/SQL, and browse schemas.
---

DBCrust connects to Oracle Database with a database user and password. It speaks Oracle's network protocol itself, so there is no Instant Client to install.

| | |
|---|---|
| URL | `oracle://`, `oracle+tcps://` |
| In the release binaries | No: build with the `oracle` feature |
| Desktop app | Only if you build it with the `oracle` feature |
| Read-only | Checked by DBCrust, inside a read-only transaction |
| Broker for agents | No |

Build it from source, on a 64-bit machine:

```bash
cargo install --path . --locked --features oracle
```

## Connect

In your shell:

```bash
dbc oracle://scott@db.example.com/ORCLPDB1
dbc "oracle://scott@db.example.com:1521/?sid=ORCL"
dbc oracle+tcps://scott@db.example.com/ORCLPDB1
```

- The path is the **service name**. For a server you reach by SID, leave the path empty and write `?sid=ORCL`.
- The port defaults to 1521, and to 2484 with `oracle+tcps://`.
- Leave the password out of the URL to use a saved one: DBCrust keeps it in its [secret store](/dbcrust/user-guide/secret-storage/). A connection needs a user name and a password.
- Write `%40` for `@`, `%23` for `#` and `%2F` for `/` in a user name or password.
- The server must be Oracle Database 12.1 or later; DBCrust supports 19c and later.

| URL option | Default | Meaning |
|---|---|---|
| `sid` | | System identifier, in place of the service name |
| `connect_timeout` | `30` | Seconds for the whole connection attempt, 1 to 600 |
| `max_rows` | `100000` | Most rows kept from one result; `0` removes the limit |
| `autocommit` | `true` | `false` leaves `COMMIT` and `ROLLBACK` to you |
| `wallet` | | Folder that holds an `ewallet.pem`, for `oracle+tcps://` |
| `wallet_password` | | Password of an encrypted wallet key, for `oracle+tcps://` |

Any other option is an error.

`oracle+tcps://` checks the server certificate against the built-in certificate authorities, or against the wallet. Only PEM wallets (`ewallet.pem`) are read, not `cwallet.sso` or `ewallet.p12`. A wallet password saved with a named session is used whenever you name that wallet for the same target without it.

A listener can redirect a connection. With `oracle+tcps://`, a redirect to an address without TLS is refused. An SSH tunnel does not work with `oracle+tcps://`, because the certificate would be checked against `127.0.0.1`.

A saved password belongs to one host, port, user, name, transport and kind of name: the password of a service is not sent to a SID of the same name, or over another transport.

These do not work: names from `tnsnames.ora`, a `(DESCRIPTION=…)` text, the `user/password@host` and `host:port:SID` forms, `SYS` or `SYSDBA` sign-in, and Oracle's native network encryption. If the server requires native network encryption, connect with `oracle+tcps://`.

## Run queries

All statements of one session share one connection. DBCrust sends each statement as you typed it, one at a time.

- A `;` or a line that holds only `/` ends a SQL statement.
- PL/SQL (`BEGIN`, `DECLARE`, `CREATE … PROCEDURE`, `FUNCTION`, `PACKAGE`, `TRIGGER` or `TYPE`) holds `;` of its own. In the interactive prompt, end it with a line that holds only `/`. The same goes for `CREATE JAVA SOURCE` and `CREATE MLE MODULE`, whose body is read as text up to that line.

```sql
CREATE OR REPLACE PROCEDURE raise_salary(who NUMBER) AS
BEGIN
  UPDATE emp SET sal = sal * 1.1 WHERE empno = who;
END;
/
```

- A unit that does not compile is created all the same: DBCrust then shows its errors, with line and column.
- SQL*Plus commands (`EXEC`, `DESCRIBE`, `SHOW`, `SET SERVEROUTPUT`) are not SQL. Use `BEGIN … END;` and `\d`.
- `DBMS_OUTPUT` is not shown, and bind variables are not supported.

**Commits.** Each statement is committed when it succeeds, as with DBCrust's other engines. `SET TRANSACTION …` or `SAVEPOINT` keeps the transaction open until `COMMIT`, `ROLLBACK` or a statement that changes a table's definition, which Oracle commits by itself. With `autocommit=false` nothing is committed until you say so, and DBCrust rolls back what is left when the session ends.

- If a statement that changes a definition fails, DBCrust keeps the transaction open. If Oracle got as far as running it, the earlier changes are already committed.
- If the connection is lost with a transaction open, its changes are rolled back. The next statement is not run: DBCrust says so once, and then you can run it again.
- If the connection is lost, or you stop the statement, while Oracle is committing, DBCrust cannot know whether the change was kept. It says so, and never that it was rolled back: check before you run it again. This also covers a change of definition run over uncommitted changes.
- A cancel can arrive after the statement has run, for example with **Stop** in the desktop app. DBCrust then says so with your next statement, which it does not run.

**Limits.** DBCrust never adds a limit to your SQL; it stops reading rows instead.

- A `SELECT` without `FETCH FIRST` or `ROWNUM` shows at most 100 rows at the prompt. [How the limit works](/dbcrust/guides/scripts/#get-all-the-rows).
- One result holds at most `max_rows` rows. DBCrust says when it cuts a result. A row count you ask for with `--max-rows` takes its place.
- A long `CLOB` or `BLOB` is shown in part: 64 KiB on screen, 16 MiB in JSON and CSV. The value ends with a note that gives its full length.

**Stopping.** Ctrl-C and `--timeout` interrupt the statement, and the session continues. If the server does not answer within a few seconds, DBCrust drops the connection, with its open transaction.

There is no plan viewer: `EXPLAIN` and `\e` are not supported. `EXPLAIN PLAN FOR …` runs like any statement, and you can then read the plan with `SELECT * FROM TABLE(DBMS_XPLAN.DISPLAY)`.

## Browse

| Command | Shows |
|---|---|
| `\l` | Schemas; `*` marks the current one |
| `\c ORCLPDB2` | Opens a new connection to another service on the same listener |
| `\dt` | Tables and views; `SCHEMA.NAME` outside the current schema |
| `\d emp`, `\d hr.employees` | Columns, indexes, keys, check constraints and the tables that refer to it |
| `\du` | Users |
| `\di` | Indexes of the current schema |

- Oracle stores unquoted names in upper case. `\d emp` finds `EMP`.
- Schemas that Oracle maintains are hidden, except the current one.
- Lists come from the `ALL_*` views, so they show what your user may see.
- `\d` follows a synonym, but not one that points at a database link.
- Change the current schema with `ALTER SESSION SET CURRENT_SCHEMA = hr`.

## Values

| Type | Shown as |
|---|---|
| `NUMBER` | Every digit, as stored |
| `DATE` | Date and time: `2026-12-27 00:00:00` |
| `TIMESTAMP` | As many decimal places as the column keeps |
| `TIMESTAMP WITH TIME ZONE` | The instant in UTC, ending in `+00:00` |
| `INTERVAL` | `+00 01:30:00.000000000` |
| `RAW`, `BLOB` | Hexadecimal |
| `CLOB`, `NCLOB` | Text |
| `JSON` | JSON text |

`NULL` is `null` in JSON and an empty cell in tables and CSV. Oracle stores an empty string as `NULL`.

A column of a type DBCrust cannot read is an error that names it. `XMLTYPE` can be read with `XMLSERIALIZE(DOCUMENT col AS CLOB)`.

## Read-only

```bash
dbc oracle://reporting@db.example.com/ORCLPDB1 --read-only
```

1. DBCrust accepts one `SELECT` or `WITH … SELECT` at a time. It refuses the rest with exit code 4, including PL/SQL, `SELECT … FOR UPDATE`, `sequence.NEXTVAL`, database links and built-in packages that reach files, the network or the job queue (`DBMS_…`, `UTL_…`).
2. Each statement runs inside `SET TRANSACTION READ ONLY` … `ROLLBACK`. DBCrust also asks the server for a read-only session, which only newer releases have.
   A table created or altered a few seconds earlier can answer `ORA-01466` in a read-only transaction: run the query again a moment later.

DBCrust also refuses text it cannot be sure to read as Oracle does: a string or comment that is not closed, a NUL character, a carriage return without a line feed outside a string, and spacing other than spaces, tabs and line breaks.

A function you own still looks like a column, and one that runs in its own transaction can write. The hard limit is a user that can only read:

```sql
CREATE USER reporting IDENTIFIED BY "…";
GRANT CREATE SESSION TO reporting;
GRANT READ ON hr.employees TO reporting;
```

## Agents

The broker does not accept Oracle (`unsupported_engine`), because Oracle has no read-only session that DBCrust can enforce on every supported release. An agent can use a session with `--read-only` and the user above, but then it runs as you and can reach the password. See [Query from an AI agent](/dbcrust/ai-agents/quickstart/).

## Limits

- Not supported: Oracle 11g and earlier, `SYSDBA`, wallets other than PEM, native network encryption, Kerberos and other external sign-in, bind variables, `DBMS_OUTPUT` and the plan viewer.
- The connector needs a 64-bit build.
- The client library is a pre-release, which DBCrust ships with a small patch.
- This connector is tested against simulated servers, not yet against a live Oracle database.
