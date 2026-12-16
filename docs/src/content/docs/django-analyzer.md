---
title: Find slow Django code
description: Capture the queries of a block of Django code and find N+1 queries, missing indexes and repeated work.
---

The analyzer records the queries your code makes, and points at those that cost too much. Install it with `uv add dbcrust` or `pip install dbcrust`.

```python
from dbcrust.django import analyzer

with analyzer.analyze() as analysis:
    for book in Book.objects.all():
        print(book.author.name)        # one more query for each book

results = analysis.get_results()
print(results.summary)
```

The summary looks like this, shortened here:

```text
Django Query Analysis Summary
============================
Total Queries: 13
Total Duration: 0.26ms

Query Types:
  - SELECT: 13

Performance Issues Detected:
  🔴 N Plus One: 1
```

For this loop the fix is `Book.objects.select_related('author')`: one query instead of thirteen.

To watch every request of your site, use [the middleware](/dbcrust/django/middleware/) instead. To check one file without running it, use [`dbcrust_analyze`](/dbcrust/django/management-commands/).

## Choose the fix yourself

The analyzer finds the repeated query reliably, and shows the line of your code that sent it. It is less sure of the remedy: it suggests `select_related` or `prefetch_related` from the SQL, describes both when it cannot tell, and leaves the name of the field to you. Check it against this table, above all for the other side of a foreign key, where the report can contain both.

| The loop reads | Use |
|---|---|
| A foreign key: `book.author` | `select_related('author')` |
| The other side, or many-to-many: `author.books.all()` | `prefetch_related('books')`, then `author.books.all()` |
| A count: `author.books.count()` | `annotate(n=Count('books'))` |

## Read the results

| `get_results()` | Content |
|---|---|
| `total_queries`, `total_duration` | The number of queries, and their time in seconds |
| `queries_by_type` | How many `SELECT`, `INSERT` and so on |
| `duplicate_queries` | How many queries were repeated |
| `detected_patterns` | The problems |
| `recommendations` | Advice, with `title`, `description`, `code_before`, `code_after`, `difficulty` and `impact` |
| `dbcrust_analysis` | Plans, if you gave a `dbcrust_url` |
| `summary` | All of it as text |

Each problem has a `pattern_type`, a `severity` (`critical`, `high`, `medium` or `low`), a `description` and a `recommendation`, and when known `affected_queries`, `code_suggestion`, `specific_fields`, `code_locations` and `estimated_impact`.

| `pattern_type` | Usual cause |
|---|---|
| `n_plus_one` | One query for each item of a loop |
| `missing_select_related` | A foreign key read in a loop |
| `missing_prefetch_related` | A reverse or many-to-many relation read in a loop |
| `subqueries_in_loops` | A subquery in a loop |
| `redundant_queries`, `missing_query_caching` | The same query several times |
| `missing_only`, `missing_values_optimization` | Every field read when a few would do |
| `inefficient_count`, `inefficient_exists_check` | Rows read to count them or to test that there are any |
| `inefficient_aggregations` | Several aggregates that could be one |
| `inefficient_distinct`, `unnecessary_ordering` | `DISTINCT` on everything, or a sort nobody needs |
| `large_result_set` | No `LIMIT` |
| `missing_bulk_operations` | Many single writes |
| `missing_database_index` | A filter without an index |
| `missing_select_for_update`, `transaction_issues` | A read then a write, or several writes, outside a transaction |
| `connection_pool_risk` | Many queries in a very short time |

These are hints from the text and the number of the queries. Check one before you change code for it.

## Options

```python
from dbcrust.django import analyzer

with analyzer.analyze(dbcrust_url="postgres://localhost/shop", database_alias="default") as analysis:
    list(Order.objects.all())
```

| Option | Default | What it does |
|---|---|---|
| `database_alias` | `'default'` | The name in `DATABASES` to watch |
| `dbcrust_url` | none | Lets DBCrust ask the database for the plan of the slow queries |
| `enable_explain` | `True` | Turns those plans off |
| `enable_code_analysis`, `project_root` | `False`, none | Also read your source code |
| `transaction_safe` | `False` | See below |

:::caution
`transaction_safe=True` rolls back everything the block wrote. Never use it in code that must keep its changes.
:::

When a plan shows a slow sort, the advice names the columns to index, or says that an expression is sorted and a plain index would not help. Columns are named as in the database: for `author_id`, use the field `author`.

## Analyze a whole project

This reads the source and runs nothing:

```python
from dbcrust.django.analyzer import analyze_django_project

results = analyze_django_project("/path/to/project")
for recommendation in results['recommendations']:
    print("-", recommendation)
```

`results` also has `code_issues`, `models` and `optimization_score`. To combine it with captured queries, use `create_enhanced_analyzer(dbcrust_url=…, project_root=…)` and its `generate_comprehensive_report()`.

In a test, [set a query budget](/dbcrust/django/middleware/#set-a-query-budget-in-tests).
