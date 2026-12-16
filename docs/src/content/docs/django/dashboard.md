---
title: Browse requests in the dashboard
description: A local web page that lists the analyzed requests of your Django site, with their queries and problems.
---

The dashboard shows what [the middleware](/dbcrust/django/middleware/) found, request by request. It works only when `DEBUG` is on.

## Turn it on

[Install the middleware](/dbcrust/django/middleware/#turn-it-on) first. Then add the address:

```python
# urls.py
from django.conf import settings
from django.urls import include, path

if settings.DEBUG:
    urlpatterns += [path('__dbcrust__/', include('dbcrust.django.urls'))]
```

Open <http://localhost:8000/__dbcrust__/> and use your site in another tab. Requests appear within two seconds. You can choose another address.

## Read a request

The list shows a grade, the number of queries, the time and the problems of each request. Every analyzed request is there, healthy ones too. Select one to see its problems with the lines of code, and its slow queries with their plans.

## Investigate with AI

A request with a problem has a button that gives it to the [AI assistant](/dbcrust/user-guide/ai-assistant/). The assistant reads the live database and answers with a Django fix. Its progress is shown while it works.

:::caution
This sends the captured SQL, your models, the source lines, plans and up to 50 rows of each query to your AI provider. See [what is sent](/dbcrust/user-guide/ai-assistant/#privacy-notes).
:::

- It sends only queries that read. The check is on the text of the query, so use a read-only account for important data.
- [Set up the assistant](/dbcrust/user-guide/ai-assistant/#set-it-up) first. For a container, see [Django in a container](/dbcrust/python-api/django-integration/#when-django-runs-as-another-user-or-in-a-container).
- It uses the `default` database. Change it with the setting `DBCRUST_AI_DATABASE`.

## Where the history is kept

In a SQLite file of its own, `.dbcrust/dashboard.sqlite3` in your project. It has nothing to do with your database and needs no migration. Add `.dbcrust/` to `.gitignore`: the file contains your SQL.

It survives a restart, and several server processes share it. It keeps the last 100 requests. **Clear** empties it.

Change that in `DBCRUST_PERFORMANCE_ANALYSIS`:

| Key | Default | Meaning |
|---|---|---|
| `DASHBOARD_ENABLED` | `True` | Record requests |
| `DASHBOARD_MAX_REQUESTS` | `100` | How many to keep |
| `DASHBOARD_PERSIST` | `True` | `False` keeps them in memory, for each process |
| `DASHBOARD_DB_PATH` | `None` | Another file |

## When it does not work

| You see | Do this |
|---|---|
| `TemplateDoesNotExist: dbcrust/dashboard.html` | Add `dbcrust.django` to `INSTALLED_APPS` |
| Page not found | Set `DEBUG = True`, and check `urls.py` |
| No requests | Check that the middleware is in `MIDDLEWARE`. The profiling panel of Debug Toolbar [turns it off](/dbcrust/django/middleware/#settings). |
