---
title: Use manage.py commands
description: Open the DBCrust prompt on a Django database, ask the AI assistant, and check a file or a query.
---

Add `dbcrust.django` to `INSTALLED_APPS` to get three commands.

## Open the prompt

```sh
python manage.py dbcrust
python manage.py dbcrust --database analytics
```

This connects to a database of your `DATABASES` setting, like `dbshell`.

| Flag | What it does |
|---|---|
| `--database NAME` | Another name in `DATABASES` |
| `--list-databases` | Shows the names DBCrust can use |
| `--show-url` | Shows the URL, without the password |
| `--dry-run` | Shows the command without running it |
| `--debug` | Prints the connection details first |
| `--dbcrust-version` | Shows the version |

Put [`dbcrust` flags](/dbcrust/reference/cli/) after `--`:

```sh
python manage.py dbcrust -- --read-only
python manage.py dbcrust -- -c '\dt'
```

## Ask the AI assistant

```sh
python manage.py dbcrust_ai "why is the order list slow?"
```

The assistant sees your models, reads the database and suggests Django fixes. [Set it up](/dbcrust/user-guide/ai-assistant/#set-it-up) first, and read [what is sent](/dbcrust/user-guide/ai-assistant/#privacy-notes).

`--database NAME` chooses the database. `--max-iterations N` limits the number of steps. `--no-agentic` asks for one answer, without queries.

## Check a file or a query

:::caution
`--model-query` runs the text as Python, and `--query` runs the SQL on your database, writes included. Do not use them on data you cannot lose, or with text you did not write. Only `--code-file` runs nothing.
:::

```sh
python manage.py dbcrust_analyze --code-file shop/views.py
python manage.py dbcrust_analyze --model-query "Book.objects.select_related('author')"
python manage.py dbcrust_analyze --query "SELECT count(*) FROM shop_book"
```

| Flag | What happens |
|---|---|
| `--code-file` | Reads a Python file and lists the problems. The file is not run. |
| `--model-query` | **Runs** the text as Python, with your models available by name, then its queries. If two apps have the same model name, write `get_model("shop.Book")`. |
| `--query` | **Runs** the SQL on Django's connection, writes included |
| `--verbose` | Adds advice to each problem |
| `--all-issues` | Shows all the problems, not only the first 10 |

The exit code is not zero when the query fails, the file is missing or is not valid Python, or the model name is unknown or used twice.

For the queries that a view really makes, use [the analyzer](/dbcrust/django-analyzer/) or [the middleware](/dbcrust/django/middleware/).
