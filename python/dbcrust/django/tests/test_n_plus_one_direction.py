"""The direction of an N+1 comes from the SQL real Django models produce."""

import sys
import unittest
from datetime import datetime

try:
    from django.apps import AppConfig
    from django.apps.registry import Apps
    from django.db import connection, models
    from django.test.utils import CaptureQueriesContext
except Exception:  # pragma: no cover - Django missing
    connection = None

from ..pattern_detector import PatternDetector
from ..query_collector import CapturedQuery

if connection is not None:
    # models live in a private registry: no INSTALLED_APPS entry needed
    test_apps = Apps(installed_apps=[AppConfig("nplus", sys.modules[__name__])])

    class Author(models.Model):
        name = models.CharField(max_length=20)

        class Meta:
            app_label = "nplus"
            apps = test_apps

    class Tag(models.Model):
        label = models.CharField(max_length=20)

        class Meta:
            app_label = "nplus"
            apps = test_apps

    class Book(models.Model):
        author = models.ForeignKey(Author, on_delete=models.CASCADE)
        tags = models.ManyToManyField(Tag)

        class Meta:
            app_label = "nplus"
            apps = test_apps


@unittest.skipIf(connection is None, "Django is not installed")
class TestNPlusOneDirection(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        test_apps.clear_cache()
        for model in (Author, Tag, Book):
            model._meta._expire_cache()
        with connection.schema_editor() as editor:
            for model in (Author, Tag, Book):
                editor.create_model(model)
        for i in range(5):
            author = Author.objects.create(name=f"a{i}")
            book = Book.objects.create(author=author)
            book.tags.add(Tag.objects.create(label=f"t{i}"))

    @classmethod
    def tearDownClass(cls):
        with connection.schema_editor() as editor:
            for model in (Book, Tag, Author):
                editor.delete_model(model)

    def detect(self, run):
        found = [p for p in self.report(run) if p.pattern_type == "n_plus_one"]
        self.assertEqual(len(found), 1)
        return found[0]

    def report(self, run):
        with CaptureQueriesContext(connection) as captured:
            run()
        queries = [
            CapturedQuery(
                sql=q["sql"], params=(), duration=0.001, timestamp=datetime.now(),
                stack_trace=["/app/shop/views.py:1 in view"], query_type="SELECT",
                table_names=[],
            )
            for q in captured.captured_queries
        ]
        return PatternDetector(queries).analyze()

    def test_forward_foreign_key_is_select_related_without_a_made_up_name(self):
        pattern = self.detect(lambda: [b.author.name for b in Book.objects.all()])
        text = " ".join([pattern.description, pattern.recommendation, pattern.code_suggestion])
        self.assertIn("select_related(<foreign key field>)", text)
        self.assertNotIn("prefetch_related", pattern.code_suggestion)
        self.assertEqual(pattern.specific_fields, [])
        self.assertNotIn("nplus_author", text.replace("table nplus_author", ""))

    def test_reverse_foreign_key_is_prefetch_related_never_select_related(self):
        pattern = self.detect(lambda: [list(a.book_set.all()) for a in Author.objects.all()])
        self.assertIn("prefetch_related", pattern.code_suggestion)
        self.assertNotIn("select_related", pattern.code_suggestion)
        self.assertNotIn("select_related", pattern.description)
        self.assertIn("nplus_book", pattern.description)
        self.assertEqual(pattern.specific_fields, [])

    def test_no_other_finding_contradicts_the_prefetch_related_advice(self):
        loops = {
            "reverse": lambda: [list(a.book_set.all()) for a in Author.objects.all()],
            "many to many": lambda: [list(b.tags.all()) for b in Book.objects.all()],
            "already prefetched": lambda: list(Author.objects.prefetch_related("book_set")),
        }
        for name, run in loops.items():
            with self.subTest(name):
                kinds = [p.pattern_type for p in self.report(run)]
                self.assertNotIn("missing_select_related", kinds)

    def test_many_to_many_is_prefetch_related(self):
        pattern = self.detect(lambda: [list(b.tags.all()) for b in Book.objects.all()])
        self.assertIn("prefetch_related", pattern.code_suggestion)
        self.assertNotIn("select_related", pattern.code_suggestion)
        self.assertIn("many-to-many", pattern.description)

    def test_when_the_sql_does_not_say_both_cases_are_described(self):
        queries = [
            CapturedQuery(
                sql=f"SELECT * FROM t WHERE flag = {i} OR other = 1", params=(), duration=0.001,
                timestamp=datetime.now(), stack_trace=["x.py:1 in f"], query_type="SELECT",
                table_names=["t"],
            )
            for i in range(4)
        ]
        detector = PatternDetector(queries)
        self.assertIsNone(detector._classify_relation(queries))
        text = detector._n_plus_one_fix_text(None)
        self.assertIn("select_related", text)
        self.assertIn("prefetch_related", text)
