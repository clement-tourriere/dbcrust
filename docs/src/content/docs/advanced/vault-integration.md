---
title: Use Vault credentials
description: Connect with short-lived database credentials from HashiCorp Vault.
---

DBCrust can ask the [database secrets engine](https://developer.hashicorp.com/vault/docs/secrets/databases) of HashiCorp Vault for a user and a password each time you connect.

## Connect

In your shell, with a Vault token you already have:

```bash
export VAULT_ADDR=https://vault.example.com
vault login                              # writes ~/.vault-token
dbc vault://shop-ro@database/shop
```

The URL is `vault://ROLE@MOUNT/DATABASE`:

| Part | Meaning | If you leave it out |
|---|---|---|
| `ROLE` | A Vault role | You choose from a list |
| `MOUNT` | Where the secrets engine is mounted | `database` |
| `DATABASE` | The name of the connection in Vault | You choose from a list |

`vault://` asks for everything. To leave out only the mount, keep the `@`: `vault://shop-ro@/shop`. Without the `@`, the first name is the mount.

DBCrust reads the server from `VAULT_ADDR` and the token from `VAULT_TOKEN`, then `~/.vault-token`. It reads no other Vault variable.

## Get the token from a command

If you do not want a token in your environment or in a file, name a command in `~/.config/dbcrust/config.toml`:

```toml
vault_credential_process = "~/.local/bin/vault-credentials"
```

It runs when you open a `vault://` connection or a session that leads to one, and when you type `\vcr ROLE`. It does not run when `VAULT_TOKEN` is set. It must print one of these, and nothing else. Messages for you go to standard error.

```text
hvs.example
```

```json
{"token": "hvs.example", "vault_addr": "https://vault.example.com"}
```

```text
VAULT_TOKEN=hvs.example
VAULT_ADDR=https://vault.example.com
```

## Cached credentials

DBCrust keeps the credentials and uses them again while their lease is valid. This way it does not create a new database user for every connection.

| Setting | Default | Meaning |
|---|---|---|
| `vault_credential_cache_enabled` | `true` | Keep credentials between runs |
| `vault_cache_min_ttl_seconds` | `300` | Do not keep or reuse credentials with less time left |
| `vault_cache_renewal_threshold` | `0.25` | Ask for new ones when less than this part of a renewable lease is left |

They are replaced when you connect, never in the background, and a lease is never extended. If Vault does not answer, connecting fails.

The cache is `~/.config/dbcrust/vault_credentials.enc`. Its key comes from your Vault token, so whoever can read the token can read the cache. After a new `vault login` the old entries cannot be read, and the next connection starts a new cache.

| Command in the prompt | Effect |
|---|---|
| `\vc` | Lists cached credentials: `VALID`, `EXPIRING SOON` (replaced at the next connection) or `EXPIRED` |
| `\vcr shop-ro` | Asks for new credentials for a role. `mount/database/role` also works |
| `\vcr` | Reads the cache file again |
| `\vce` | Lists expired credentials |
| `\vcc` | Deletes all cached credentials |

## Set up Vault

This is the least an administrator needs for PostgreSQL. The role can only read:

```bash
vault secrets enable database

vault write database/config/shop \
  plugin_name=postgresql-database-plugin \
  connection_url="postgresql://{{username}}:{{password}}@db.example.com:5432/shop?sslmode=require" \
  username=vault password=… \
  allowed_roles=shop-ro

vault write database/roles/shop-ro \
  db_name=shop default_ttl=1h max_ttl=24h \
  creation_statements="CREATE ROLE \"{{name}}\" LOGIN PASSWORD '{{password}}' VALID UNTIL '{{expiration}}' IN ROLE readonly;"

vault policy write shop-ro - <<'POLICY'
path "database/creds/shop-ro" { capabilities = ["read"] }
path "database/config/shop"   { capabilities = ["read"] }
POLICY
```

DBCrust reads `database/config/shop` to learn the address of the server. To choose the role and the database from a list, the policy also needs `list` on `database/config` and `read` on `database/config/*`.

## When it fails

| Message | What to do |
|---|---|
| `The VAULT_ADDR environment variable is not set` | Set it, or print it from your credential command |
| `Vault token not found` | Run `vault login` or set `VAULT_TOKEN` |
| Permission denied | `vault read database/creds/shop-ro` and `vault read database/config/shop` must work with the same token |
