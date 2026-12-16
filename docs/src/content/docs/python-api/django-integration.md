---
title: Connect with your Django settings
description: Open a DBCrust connection from the DATABASES setting, ask the AI assistant about your models, and use it in tests.
---

`dbcrust.django.connect()` reads your `DATABASES` setting, so you do not write a URL.

```python
from dbcrust.django import connect

with connect() as connection:
    with connection.cursor() as cursor:
        cursor.execute("SELECT count(*) FROM auth_user WHERE is_active")
        print(cursor.fetchone()[0])
```

The connection and the cursor are those of the [Python API](/dbcrust/python-api/overview/). It is a new connection, beside Django's own: it does not see rows that a Django transaction has not committed yet.

It works with Django's PostgreSQL, MySQL and SQLite backends.

## Choose a database

```python
with connect("analytics", timeout=60) as connection:
    ...
```

| Argument | Meaning |
|---|---|
| `database` or `alias` | The name in `DATABASES`; `default` if you leave it out |
| `timeout` | Seconds before a statement is stopped |
| `cache_connections` | Without `with`, calls in one thread share a connection, which keeps its first `timeout` (default `True`). `with` closes the connection at the end of the block. |

| Function | What it gives |
|---|---|
| `connect_all_databases()` | A connection for each name in `DATABASES` it can reach. It logs a warning for the others, and raises an error if there is none. |
| `list_django_databases()` | Each name with its `engine_type` and whether it is `supported` |
| `get_database_info("default")` | `host`, `port`, `database_name`, `server_type`, `server_version` |
| `clear_connection_cache()` | Forgets the connections kept for this thread |

`connect()` raises `DjangoConnectionError` when it cannot connect. `UnsupportedDatabaseError` and `DatabaseConfigurationError`, in `dbcrust.django.utils`, are for an engine or a name in `DATABASES` it does not know, and for wrong settings.

## Use it in tests

`TestCase` keeps its data in a transaction that is never committed, so DBCrust does not see it. Use `TransactionTestCase`.

With SQLite, Django also keeps the test database in memory, where no other connection can see it. Put it in a file:

```python
# settings.py
DATABASES["default"]["TEST"] = {"NAME": BASE_DIR / "test.sqlite3"}
```

Then:

```python
from django.contrib.auth.models import User
from django.test import TransactionTestCase
from dbcrust.django import connect


class ActiveUsersTest(TransactionTestCase):
    def test_count(self):
        User.objects.create_user("alice")
        with connect() as connection:
            with connection.cursor() as cursor:
                cursor.execute("SELECT count(*) FROM auth_user")
                self.assertEqual(cursor.fetchone()[0], "1")   # values are strings
```

## Ask the AI assistant about your models

The [AI assistant](/dbcrust/user-guide/ai-assistant/) can answer with your models in view, and suggest Django fixes with the file and line.

:::caution
Both calls below let the model run read-only queries, so rows can leave your machine. Read [what is sent](/dbcrust/user-guide/ai-assistant/#privacy-notes) first.
:::

```python
from dbcrust.django import ask_ai, analyze

print(ask_ai("which foreign keys have no index?"))

with analyze() as analysis:
    list(Order.objects.all())
print(analysis.investigate_ai("why are there so many queries?"))
```

`ask_ai` sends the question and your models. `investigate_ai` also sends the queries captured in the block and the lines that made them.

| Argument | Default | Meaning |
|---|---|---|
| `database` (`ask_ai` only) | `"default"` | The name in `DATABASES` |
| `agentic` | `True` | `False` asks for one answer, without running queries |
| `max_iterations` | From the configuration | The highest number of steps |
| `stdout_progress` (`ask_ai` only) | `False` | Print the steps |

### When Django runs as another user or in a container

Set up the assistant once with `\ai setup`. If Django does not have the same home directory, set the `DBCRUST_CONFIG_DIR` environment variable, or the Django setting of the same name, to your `~/.config/dbcrust`. Passwords and keys in your system keychain are not in that directory: give the container the provider's key as an environment variable.

With a ChatGPT plan, run `codex login` on your computer and share that login with the container. Nothing else is needed:

```yaml
services:
  web:
    volumes:
      - ~/.codex:/home/app/.codex:ro   # the home directory of the container's user
```

Next: [find N+1 queries](/dbcrust/django-analyzer/) or [watch every request](/dbcrust/django/middleware/).
