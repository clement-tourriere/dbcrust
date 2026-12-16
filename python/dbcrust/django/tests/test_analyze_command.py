"""``manage.py dbcrust_analyze``: every flag it accepts does something."""

from io import StringIO

import pytest
from django.core.management import CommandError, call_command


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
    with pytest.raises(CommandError, match="NoSuchModel"):
        run("--model-query", "NoSuchModel.objects.all()")


def test_a_failing_raw_query_is_an_error_exit(tables):
    with pytest.raises(CommandError, match="Query execution failed"):
        run("--query", "SELECT * FROM no_such_table")


def test_a_missing_code_file_is_an_error_exit(tmp_path):
    with pytest.raises(CommandError, match="No such file"):
        run("--code-file", str(tmp_path / "missing.py"))


def test_a_code_file_that_does_not_parse_is_an_error_exit(tmp_path):
    path = tmp_path / "broken.py"
    path.write_text("def (:\n")
    with pytest.raises(CommandError, match="Cannot analyze"):
        run("--code-file", str(path))


def test_models_are_visible_inside_comprehensions(tables):
    # Locals are invisible to nested scopes: models must be globals
    out = run(
        "--model-query",
        "[User.objects.filter(pk=pk).exists() for pk in User.objects.values_list('pk', flat=True)]",
    )
    assert "Total Queries:" in out


def test_a_raw_queryset_is_evaluated(tables):
    out = run("--model-query", "User.objects.raw('SELECT * FROM auth_user')")
    assert "Total Queries: 1" in out


def test_a_class_name_two_apps_share_is_never_picked_silently():
    from django.apps import apps

    from dbcrust.django.management.commands.dbcrust_analyze import Command

    def twin(label):
        meta = type("_meta", (), {"label": label})
        return type("Twin", (), {"_meta": meta})

    first, second = twin("one.Twin"), twin("two.Twin")

    real = apps.get_models
    apps.get_models = lambda *a, **k: [first, second]
    try:
        namespace = Command._model_namespace()
    finally:
        apps.get_models = real
    with pytest.raises(CommandError, match="ambiguous.*one.Twin.*two.Twin"):
        namespace["Twin"].objects


def test_help_says_that_queries_are_executed():
    from dbcrust.django.management.commands.dbcrust_analyze import Command

    parser = Command().create_parser("manage.py", "dbcrust_analyze")
    assert "EXECUTE" in parser.format_help()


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
