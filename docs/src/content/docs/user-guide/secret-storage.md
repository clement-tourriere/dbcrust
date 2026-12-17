---
title: Passwords and secret storage
description: How DBCrust finds and keeps passwords, how to unlock and check the store, and how to move old passwords into it.
---

DBCrust saves passwords, AI keys and tokens in one secret store: the keychain of your system, or an encrypted file that you open with a passphrase.

## How a password is found

Leave the password out of the URL. DBCrust first connects without one. If the server refuses, it looks in this order:

1. the secret store;
2. the old `~/.dbcrust` file, if you still have one;
3. `~/.pgpass` for PostgreSQL, or your MySQL option file;
4. you, if it runs in a terminal.

```text
🔐 Password:
✅ Password saved to the secure store
```

A password you type is saved once it works, without another question. Remove it with `\deletepass`.

A saved password belongs to one target: engine, host, port, database and user, and the TLS mode when both the saved entry and the connection name one. If you point a session at another server, DBCrust refuses to send the password there and asks you again.

| Command in the prompt | Effect |
|---|---|
| `\savepass` | Saves a password. It asks for each part of the target |
| `\listpass` | Lists the saved targets, never the passwords |
| `\deletepass` | Chooses a saved password and deletes it |
| `\pgpass`, `\myconf` | Shows which PostgreSQL or MySQL password file is used |

A password typed in a URL stays in your shell history. To get one from a password manager instead, see [Get the password from a command](/dbcrust/guides/sessions/#get-the-password-from-a-command). For credentials that expire, see [Vault](/dbcrust/advanced/vault-integration/).

## Where secrets are kept

| System | Place | Who can read it |
|---|---|---|
| macOS | Keychain, service `dbcrust.store` | DBCrust. macOS asks you before it lets another program read an item |
| Windows | Credential Manager, service `dbcrust.store` | Any program that runs as you |
| Linux and others | `~/.config/dbcrust/secrets.enc` | Whoever knows your passphrase |

`dbcrust config set secrets.backend file` uses the encrypted file on any system; `keychain` and `auto` are the other values. DBCrust never falls back to something weaker: if the store cannot be opened, it says so.

In the file, every secret is encrypted with AES-256-GCM. The key comes from your passphrase through Argon2id (64 MiB, 3 passes). The file can be read by you only.

## Unlock the store on Linux

DBCrust asks for the passphrase the first time it saves a secret. Afterwards it asks once for each login session, and keeps the key in the kernel's session keyring until you log out.

Some containers and services have no kernel keyring. Nothing can be remembered there: `dbcrust secrets unlock` says that nothing could be cached (exit code 2), and DBCrust asks each time. For a script, use `.pgpass`, `.my.cnf` or [a password command](/dbcrust/guides/sessions/#get-the-password-from-a-command). It is the same if you choose the encrypted file on macOS or Windows.

Scripts and `--no-input` never ask. They fail with `secret storage is locked`. Run this in a terminal first:

```bash
dbcrust secrets unlock
```

In the desktop app, attempting to save a password or connect to an entry that needs the locked store opens an in-app passphrase dialog (you can also unlock, create a passphrase, or lock the store in **Settings → Connections**). Canceling the dialog continues without saved passwords. The passphrase itself is not kept: DBCrust keeps the key derived from it in memory, and on Linux in the kernel session keyring, until you log out or lock the store.

`dbcrust secrets lock` forgets the key. To be asked each time, set `secrets.file_unlock_cache` to `false`.

:::caution
The passphrase cannot be recovered. If you forget it, delete `secrets.enc` and `secrets_index.toml` in `~/.config/dbcrust/` and type your passwords again.
:::

## Inspect or delete secrets

```bash
dbcrust secrets status          # the place, its state and the number of secrets
dbcrust secrets audit           # passwords left in files, without showing them
```

`audit` reads these places and changes nothing:

| Place | What it reports |
|---|---|
| `~/.dbcrust`, `ai_keys.enc`, old keychain entries | Secrets saved by DBCrust 0.x |
| `sessions.toml`, `recent.toml`, `config.toml` | Passwords in URLs, options and SSH patterns |
| Prompt history and saved queries | URLs with a password, and `PASSWORD '…'` |
| `.pgpass`, `.my.cnf`, `~/.vault-token` | That they exist, and who can read them |

It exits with 1 if a finding is of high severity, so you can use it in a check. `-o json` prints the same report for a program.

To delete one secret, take its ID from `status`. It asks first:

```bash
dbcrust secrets delete ai:openai
```

## Move old passwords into the store

DBCrust 0.x kept passwords in `~/.dbcrust`. It still reads that file, and reminds you in one line when it uses it, but never writes to it. Values that start with `enc:` are not safe there: any program that runs as you can decode them.

```bash
dbcrust secrets migrate --dry-run    # show the plan
dbcrust secrets migrate              # choose, confirm, move
```

- It moves the passwords of `~/.dbcrust`, the AI keys of 0.x, and secrets left in `sessions.toml`.
- Each secret is saved, read back and compared before the old copy is removed. Lines it did not move stay.
- An entry with a `*` would give one password to many servers. You choose the target for it or skip it. `--yes` skips these entries.
- `.pgpass` and `.my.cnf` are never changed.
- You can stop and run it again.

### The old file

Each line of `~/.dbcrust` is `type:host:port:database:user:password`. `*` matches anything; write `\:` and `\\` for a colon and a backslash in a value.

```text
postgresql:localhost:5432:shop:alice:secret
```

Set `DBCRUST_PASSFILE` to read another file. A file that other users can read is refused: run `chmod 600 ~/.dbcrust`. An `enc:` value made on another computer cannot be decoded. Type that password again.

## What this protects you from

- **Copied files:** someone who gets a backup or your dotfiles cannot read your passwords.
- **A wrong server:** a saved password is never sent to another target.

It does not protect you from a program that runs as you while the store is open. On any system, such a program can simply run `dbcrust`. This includes an AI agent. To let an agent query a database without access to the password, use the [broker](/dbcrust/user-guide/agent-connections/).

The cached Vault credentials in `vault_credentials.enc` are separate. Their key comes from your Vault token, so whoever can read the token can read them.
