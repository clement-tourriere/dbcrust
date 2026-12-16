---
title: Connect through SSH
description: Reach a database behind another machine, once or for every host that matches a pattern.
---

When only one machine can reach your database, often called a bastion or jump host, DBCrust can go through it. It opens an SSH tunnel before it connects, and closes it when you leave. It runs your own `ssh` command, so your keys, agent and `~/.ssh/config` apply.

## Use a tunnel once

In your shell:

```bash
dbc postgres://alice@db.internal/shop --ssh-tunnel alice@bastion.example.com
```

The value is `[user@]host[:port]`, or a name from your `~/.ssh/config`. The database address is the one the bastion sees.

`\ss shop` then saves the tunnel with the [session](/dbcrust/guides/sessions/).

## Check that SSH works

DBCrust never asks for anything on behalf of SSH. This must work without a question:

```bash
ssh -o BatchMode=yes alice@bastion.example.com true
```

- Only keys are accepted. Load yours in `ssh-agent`, or name it with `IdentityFile` in `~/.ssh/config`. A password written in a tunnel is not used, and DBCrust warns you about it.
- The connection to the bastion must succeed within 3 seconds.
- The key of a new host is accepted and remembered. A changed key is refused.

## Use a tunnel for every matching host

Add patterns to `~/.config/dbcrust/config.toml`. The left side is a regular expression for the database host, the right side is the tunnel:

```toml
[ssh_tunnel_patterns]
'^db\.internal$' = "alice@bastion.example.com:2222"
'^prod-.*\.rds\.amazonaws\.com$' = "prod-bastion"
```

Every connection to a matching host now uses the tunnel, in the command line, the desktop app and Python. Single quotes keep TOML from reading the backslashes.

When several patterns match a host, the longest one is used. Between two of the same length, the first in alphabetical order.

`--ssh-tunnel` wins over a tunnel saved in a session, and both win over a pattern.

### Compute the target

Text between backticks runs in your shell, and its output takes its place:

```toml
[ssh_tunnel_patterns]
'^db\.internal$' = "`~/bin/current-bastion`"
```

## Several jumps

Describe them in `~/.ssh/config` and use the name of the last one:

```text
Host jump
    HostName jump.example.com
    User alice

Host prod-bastion
    HostName bastion.internal
    User alice
    IdentityFile ~/.ssh/prod
    ProxyJump jump
```

A port you write in the tunnel, as in `prod-bastion:2222`, wins over the `Port` of `~/.ssh/config`.

## When it fails

Run `ssh -v` to the same bastion first. To see which pattern and target DBCrust chose, turn on its log:

```bash
dbcrust config set logging.level debug
dbcrust config set logging.file_output true
dbcrust config get logging.file_path
```

Set the level back to `info` when you are done.

A SQL Server named instance cannot be resolved through a tunnel: use the port of the instance. Files and SQLite have no host, so tunnels do not apply to them.
