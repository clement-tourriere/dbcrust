---
title: Watch every request
description: Log slow requests and N+1 queries during development, and fail a test that makes too many queries.
---

The middleware analyzes the queries of each request and logs a report when something is wrong. It is for development: do not run it in production, because it records a stack trace for every query.

## Turn it on

```python
# settings.py
INSTALLED_APPS = [
    # …
    'dbcrust.django',
]

if DEBUG:
    MIDDLEWARE = ['dbcrust.django.PerformanceAnalysisMiddleware'] + MIDDLEWARE

LOGGING = {
    'version': 1,
    'disable_existing_loggers': False,
    'handlers': {'console': {'class': 'logging.StreamHandler'}},
    'loggers': {'dbcrust.performance': {'handlers': ['console'], 'level': 'INFO'}},
}
```

If you already have a `LOGGING` setting, add only the `dbcrust.performance` logger.

Open a page of your site. A request with a problem prints a report like this one, shortened here:

```text
━━━ DBCrust 🟢 Grade B ━━━ GET /books/ ━━━
    View: book-list

📊 Queries: 13 │ DB: 0ms │ Total: 11ms │ 13R

🚨 CRITICAL (1)
  ❌ N+1 Query: 12x N+1 query pattern: 12 queries on books_author
     SQL: SELECT "books_author"."id", "books_author"."name" FROM "books...
```

[Choose the fix yourself](/dbcrust/django-analyzer/#choose-the-fix-yourself): the code the report suggests is a starting point.

The response also has headers, for example `X-DBCrust-Query-Count: 13`, `X-DBCrust-Query-Time` and `X-DBCrust-Issues-Total`. To see every request in a browser, add [the dashboard](/dbcrust/django/dashboard/).

## Set a query budget in tests

```python
from dbcrust.django.testing import assert_max_queries, assert_no_n_plus_one


def test_book_list(client):
    with assert_max_queries(10):
        client.get("/books/")


def test_authors():
    with assert_no_n_plus_one():
        for book in Book.objects.select_related("author"):
            book.author.name
```

Both fail with the list of the queries. With pytest, the `dbcrust` fixture has the same checks, and there is nothing to install:

```python
def test_book_list(client, dbcrust):
    with dbcrust.max_queries(10):
        client.get("/books/")
```

## Settings

Everything is in one setting. These are the defaults:

```python
DBCRUST_PERFORMANCE_ANALYSIS = {
    'ENABLED': None,                   # None: only when DEBUG is on
    'QUERY_THRESHOLD': 10,             # report a request with more queries
    'TIME_THRESHOLD': 100,             # or with more database time, in ms
    'LOG_ALL_REQUESTS': False,         # report healthy requests too
    'INCLUDE_HEADERS': True,           # X-DBCrust-* response headers

    'EXPLAIN_ENABLED': True,           # ask for the plan of slow SELECTs
    'EXPLAIN_SLOW_THRESHOLD_MS': 100,  # what slow means
    'EXPLAIN_MAX_QUERIES': 5,          # per request
    'EXPLAIN_ANALYZE': False,          # True runs those SELECTs again to time them

    'DASHBOARD_ENABLED': True,
    'DASHBOARD_MAX_REQUESTS': 100,
    'DASHBOARD_PERSIST': True,
    'DASHBOARD_DB_PATH': None,         # None: BASE_DIR/.dbcrust/dashboard.sqlite3

    'TRANSACTION_SAFE': False,
    'DEBUG_TOOLBAR_COMPATIBILITY': True,
}
```

A key it does not know logs a warning once.

:::caution
`TRANSACTION_SAFE: True` rolls back everything each request wrote.
:::

**Plans.** On PostgreSQL, MySQL and SQLite, the plan is asked on Django's own connection, with the original parameters. The query itself is not run again unless `EXPLAIN_ANALYZE` is on. On another database, the advice comes from the text of the query only.

**Debug Toolbar.** When its profiling panel is on, the middleware turns itself off. Set `ENABLED` to `True`, or `DEBUG_TOOLBAR_COMPATIBILITY` to `False`, to keep it.
