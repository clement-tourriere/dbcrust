---
title: "Django ORM Query Analyzer"
description: Find N+1 queries, missing select_related and other ORM problems, at runtime or in the source.
---

# Django ORM Query Analyzer

The analyzer captures the queries your Django code runs, spots ORM patterns that cost too many of them (N+1, a missing `select_related`, duplicates), and says how to fix each one, with the line when it can find it.

> **AI privacy note:** If you use the dashboard's **Investigate with AI** flow, DBCrust can include captured SQL, Django model/source context, query plans, and bounded result rows in the prompt sent to your configured provider. See the [AI privacy notes](/dbcrust/user-guide/ai-assistant/#privacy-notes) before using it on sensitive databases.

## Fastest start: the middleware

```python
# settings.py
INSTALLED_APPS = [
    # ...
    'dbcrust.django',
]

MIDDLEWARE = [
    # ... your existing middleware
    'dbcrust.django.PerformanceAnalysisMiddleware',
]
```

Every request is then analyzed. Issues are logged to the `dbcrust.performance` logger, and the `X-DBCrust-*` response headers show the query count and time. Add a handler for that logger to see the report in your console. Settings, logging, the dashboard and query budgets in tests are on the [Middleware](/dbcrust/django/middleware/) page.

## Analyze a block of code

```python
from dbcrust.django import analyzer

with analyzer.analyze() as analysis:
    for book in Book.objects.all():
        print(book.author.name)               # an N+1: one query per book

results = analysis.get_results()
print(results.summary)
```

`get_results()` returns an `AnalysisResult`:

| Attribute | What it is |
|---|---|
| `total_queries`, `total_duration` | Number of queries and their time in seconds |
| `queries_by_type` | Count per statement type (`SELECT`, `INSERT`, …) |
| `duplicate_queries` | Number of identical repeated queries |
| `detected_patterns` | The issues found (see below) |
| `recommendations` | Fixes, each with `title`, `description`, `code_before`, `code_after`, `difficulty` and `impact` |
| `dbcrust_analysis` | EXPLAIN results, when you gave a `dbcrust_url` |
| `summary` | A readable text summary |

Each item in `detected_patterns` has `pattern_type`, `severity` (`critical`, `high`, `medium`, `low`), `description`, `recommendation`, `affected_queries` and, when known, `code_suggestion`, `specific_fields`, `code_locations` and `estimated_impact`.

```python
for pattern in results.detected_patterns:
    print(pattern.severity, pattern.pattern_type, pattern.description)
    if pattern.code_suggestion:
        print("  fix:", pattern.code_suggestion)
```

## Use it in a test

```python
from django.test import TestCase
from dbcrust.django import analyzer


class BookListTests(TestCase):
    def test_no_n_plus_one(self):
        with analyzer.analyze() as analysis:
            response = self.client.get('/books/')
        self.assertEqual(response.status_code, 200)

        results = analysis.get_results()
        n_plus_one = [p for p in results.detected_patterns if p.pattern_type == 'n_plus_one']
        self.assertEqual(n_plus_one, [])
        self.assertLess(results.total_queries, 10)
```

For a plain query budget, `assert_max_queries()` and `assert_no_n_plus_one()` are shorter: see [Query budgets in tests and CI](/dbcrust/django/middleware/#-query-budgets-in-tests-and-ci).

## Options

```python
from dbcrust.django import DjangoAnalyzer

analyzer = DjangoAnalyzer(
    dbcrust_url="postgres://localhost/mydb",  # optional: lets it run EXPLAIN
    enable_explain=True,                      # default
    database_alias='default',                 # the Django database to analyze
    transaction_safe=False,                   # default; see below
    enable_code_analysis=False,               # default: also read the source
    project_root=None,                        # needed for code analysis
)

with analyzer.analyze() as analysis:
    MyModel.objects.all().count()
```

`transaction_safe=True` runs the block in a transaction that is **rolled back** at the end, so writes made inside it are lost. Use it only for throwaway experiments, never in middleware or in production code.

The module-level `analyzer.analyze(...)` accepts the same options.

## The source, and the whole project

`create_enhanced_analyzer` turns on everything, including a scan of your code and models:

```python
from dbcrust.django.analyzer import create_enhanced_analyzer

analyzer = create_enhanced_analyzer(
    dbcrust_url="postgres://localhost/mydb",
    project_root="/path/to/django/project",
)

with analyzer.analyze():
    list(Book.objects.select_related('author').filter(price__gt=100)[:10])

print(analyzer.generate_comprehensive_report())
```

`analyzer.get_comprehensive_analysis()` returns the same data as a dictionary, with the query analysis, the code issues, the model analysis and `combined_recommendations`.

To look at the source without running anything:

```python
from dbcrust.django.analyzer import analyze_django_project

results = analyze_django_project("/path/to/django/project")
print(results['optimization_score'], len(results['code_issues']), len(results['models']))
for recommendation in results['recommendations']:
    print("-", recommendation)
```

From the command line, `python manage.py dbcrust_analyze --code-file myapp/views.py` reads one file. See [Management commands](/dbcrust/django/management-commands/).

## What it detects

`pattern_type` is one of:

| Type | Typical cause |
|---|---|
| `n_plus_one` | A query per item of a loop |
| `missing_select_related` | A foreign key read in a loop |
| `missing_prefetch_related` | A reverse or many-to-many relation read in a loop |
| `subqueries_in_loops` | Subqueries probably run in a loop |
| `redundant_queries` | The same query run several times |
| `missing_only` | All fields fetched: consider `only()` |
| `missing_values_optimization` | Many fields fetched when a few may do (`values()`) |
| `inefficient_count` | All rows fetched when only a count is needed |
| `inefficient_exists_check` | `COUNT(*)` used to test for existence |
| `inefficient_aggregations` | Several aggregation queries that could be one |
| `inefficient_distinct` | `DISTINCT` on all columns |
| `unnecessary_ordering` | `ORDER BY` without a `LIMIT` |
| `large_result_set` | A query without a `LIMIT` that may return many rows |
| `missing_bulk_operations` | Many single writes that could be one bulk operation |
| `missing_database_index` | A filter that may need an index |
| `missing_query_caching` | An expensive query repeated |
| `missing_select_for_update` | A `SELECT` followed by an `UPDATE`: a possible race |
| `transaction_issues` | Several writes without an explicit transaction |
| `connection_pool_risk` | Many queries in quick succession |

The code analysis adds `query_in_loop`, `count_in_loop`, `n_plus_one_risk`, `n_plus_one_in_comprehension`, `template_n_plus_one`, `missing_model_indexes` and similar findings, each with a file and line.

Example. This loop makes one query per author:

```python
for author in Author.objects.all():
    print(author.books.count())
```

and the fix is:

```python
for author in Author.objects.prefetch_related('books'):
    print(len(author.books.all()))
```

## EXPLAIN

With a `dbcrust_url`, the slowest queries are run through EXPLAIN:

```python
from dbcrust.django import analyze

with analyze(dbcrust_url="postgres://localhost/mydb") as analysis:
    list(Book.objects.select_related('author').order_by('-published_date')[:50])

results = analysis.get_results()
if results.dbcrust_analysis:
    print(results.dbcrust_analysis['analyzed_queries'])
    print(results.dbcrust_analysis['performance_report'])
```

## See also

- [Middleware](/dbcrust/django/middleware/): per-request analysis, logging and query budgets
- [Dashboard](/dbcrust/django/dashboard/)
- [Management commands](/dbcrust/django/management-commands/)
- [Django integration for the Python API](/dbcrust/python-api/django-integration/)
