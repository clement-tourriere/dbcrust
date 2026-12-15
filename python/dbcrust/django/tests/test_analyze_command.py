"""``manage.py dbcrust_analyze``: every flag it accepts does something."""

from io import StringIO

import pytest
from django.core.management import call_command


@pytest.fixture(scope="module")
def tables():
    """The auth tables, created once in the in-memory test database."""
    call_command("migrate", run_syncdb=True, verbosity=0)


def run(*args):
    out = StringIO()
    call_command("dbcrust_analyze", *args, stdout=out)
    return out.getvalue()


def test_model_query_sees_the_installed_models(tables):
    out = run("--model-query", "User.objects.all()")

    assert "Analysis failed" not in out
    assert "Query execution failed" not in out
    assert "NameError" not in out
    assert "Total Queries: 1" in out


def test_model_query_runs_a_lazy_queryset(tables):
    out = run("--model-query", "User.objects.filter(is_active=True)")

    assert "Total Queries: 1" in out


def test_model_query_reports_an_unknown_name(tables):
    out = run("--model-query", "NoSuchModel.objects.all()")

    assert "Query execution failed" in out
    assert "NoSuchModel" in out


def test_raw_query_is_analyzed(tables):
    out = run("--query", "SELECT 1")

    assert "Analysis failed" not in out
    assert "Total Queries: 1" in out


def test_all_issues_lifts_the_cap_on_a_code_file(tmp_path):
    # Twelve views that each query inside a loop
    source = "\n".join(
        f"def view_{i}(request):\n"
        f"    for book in Book.objects.all():\n"
        f"        print(book.author.name)\n"
        for i in range(12)
    )
    path = tmp_path / "views.py"
    path.write_text(source)

    capped = run("--code-file", str(path))
    full = run("--code-file", str(path), "--all-issues")

    assert capped.count("   Line ") <= 10
    assert full.count("   Line ") >= capped.count("   Line ")
    if "more issues" in capped:
        assert "more issues" not in full
