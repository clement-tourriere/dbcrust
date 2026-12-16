---
title: Save and reopen connections
description: Give a connection a name, switch between connections without leaving the prompt, and reopen recent ones.
---

A session is a name for a connection: its address, user, database, options and SSH tunnel. The password is never part of it. Passwords are kept in the [secret store](/dbcrust/user-guide/secret-storage/).

The command line and the desktop app share the same sessions.

## Save a session

Connect, then type in the prompt:

```text
\ss shop
```

```text
Session 'shop' saved successfully.
```

Saving again under the same name replaces the session.

## Open it

In your shell:

```bash
dbc session://shop
dbc session://shop -c "SELECT count(*) FROM orders"
dbc session://                 # choose from a list
```

In the prompt, `\s` lists your sessions and `\s shop` switches to one:

```text
Saved sessions:
  shop - alice@db.example.com:5432/shop (PostgreSQL)
```

- If the new connection fails, you stay on the old one.
- If you started with `--read-only`, the new connection is read-only too.
- A tunnel saved with a session is used for that session only.

`\sd shop` deletes a session. The stored password stays; remove it with `\deletepass`.

## Reopen a recent connection

DBCrust remembers your last 10 connections, without their passwords.

```bash
dbc recent://                  # choose from a list
```

`\r` lists them in the prompt and `\rc` clears the list. Change how many are kept with [`max_recent_connections`](/dbcrust/reference/configuration-reference/).

## Get the password from a command

A session can run a command to get its password, for example from a password manager:

```text
\ss shop --password-command op read op://work/shop/password
```

DBCrust runs the command in your shell each time it opens the session, and uses what it prints as the password. It does not store the result. Anyone who can edit your session file can therefore run commands as you, so treat it like a script.

## Where sessions live

Sessions are in `~/.config/dbcrust/sessions.toml` and recent connections in `recent.toml` next to it. You can edit the first one:

```toml
[sessions.shop]
host = "db.example.com"
port = 5432
user = "alice"
dbname = "shop"
database_type = "PostgreSQL"

[sessions.shop.options]
sslmode = "verify-full"
password_command = "op read op://work/shop/password"
```
