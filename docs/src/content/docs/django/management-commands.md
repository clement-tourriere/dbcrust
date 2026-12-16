---
title: "Django Management Commands"
description: The three manage.py commands DBCrust adds to a Django project.
---

# Django Management Commands

DBCrust provides seamless integration with Django's management command system, allowing you to access your Django databases using DBCrust's advanced features directly through familiar Django workflows. This guide covers all Django-specific commands and integration patterns.

## 🚀 Quick Start

### Basic Django Integration

Connect to your Django databases using the same settings Django uses:

```bash
# Connect to default database
cd your_django_project/
python manage.py dbcrust

# Connect to specific database from DATABASES setting
python manage.py dbcrust --database analytics
python manage.py dbcrust --database users
python manage.py dbcrust --database cache
```

**That's it!** DBCrust automatically reads your Django database configuration and connects with the same credentials Django uses.

## Available commands

DBCrust adds three commands. Add `dbcrust.django` to `INSTALLED_APPS` to get them.

### `dbcrust`

Opens the DBCrust prompt on a database from your Django `DATABASES` setting, like `dbshell`.

```bash
python manage.py dbcrust                       # the default database
python manage.py dbcrust --database analytics  # another alias
python manage.py dbcrust --list-databases      # show the aliases DBCrust can use
python manage.py dbcrust --show-url            # show the connection URL, password hidden
python manage.py dbcrust --dry-run             # show the command, do not run it
python manage.py dbcrust --debug               # print the connection info before connecting
python manage.py dbcrust --dbcrust-version
```

Arguments after `--` go to `dbcrust`, so they must be real `dbcrust` flags:

```bash
python manage.py dbcrust -- --read-only
python manage.py dbcrust -- -c "\\dt"
```

### `dbcrust_ai`

Asks the [built-in AI assistant](/dbcrust/user-guide/ai-assistant/) a question about the database. It is given your Django models, so it can answer with ORM fixes such as `select_related` or `db_index`.

```bash
python manage.py dbcrust_ai "why is the order list view slow?"
python manage.py dbcrust_ai "which foreign keys have no index?" --database analytics
```

`--no-agentic` asks for one answer instead of an investigation loop, and `--max-iterations N` caps the investigation. The AI assistant has to be [set up](/dbcrust/user-guide/ai-assistant/) first.

### `dbcrust_analyze`

Analyzes Django ORM patterns that cost queries, such as a related object read inside a loop. Pick one source:

```bash
python manage.py dbcrust_analyze --code-file myapp/views.py     # read a Python file; it is not run
python manage.py dbcrust_analyze --model-query "Book.objects.select_related('author')"
python manage.py dbcrust_analyze --query "SELECT count(*) FROM shop_book"
```

- `--code-file` reads a file and lists the patterns it finds. `--verbose` adds a recommendation to each issue, and `--all-issues` lifts the cap of 10 issues.
- `--model-query` **evaluates** the expression as Python with your models in scope (by class name; when two apps define the same name, use `get_model("app.Name")`) and runs the queries it makes. `--query` **runs** the SQL through Django's connection, writes included. Use neither on data you cannot lose.

The command exits non-zero when the query fails, the file does not exist or cannot be parsed, or the model name is unknown or ambiguous.

To see the queries a piece of code really makes, use the [ORM analyzer](/dbcrust/django-analyzer/) or the [middleware](/dbcrust/django/middleware/).

## See also

- [ORM analyzer](/dbcrust/django-analyzer/)
- [Middleware](/dbcrust/django/middleware/), including query budgets in tests and CI
- [Dashboard](/dbcrust/django/dashboard/)
