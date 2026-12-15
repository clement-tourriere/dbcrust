"""Sort nodes: what the plan analyzer says about a slow ORDER BY."""

import pytest

from dbcrust.django.query_plan_analyzer import PostgreSQLPlanAnalyzer


def sort_plan(sort_key=None, time=120.0):
    node = {
        "Node Type": "Sort",
        "Actual Total Time": time,
        "Actual Rows": 5000,
        "Plans": [{"Node Type": "Seq Scan", "Relation Name": "shop_order"}],
    }
    if sort_key is not None:
        node["Sort Key"] = sort_key
    return [{"Plan": node, "Execution Time": time, "Planning Time": 0.1}]


def sort_suggestion(plan):
    analyzer = PostgreSQLPlanAnalyzer()
    suggestions = analyzer.analyze_plan(plan)
    (suggestion,) = [s for s in suggestions if s.title == "Expensive Sort Operation"]
    return suggestion


def test_sort_keys_are_parsed_from_the_plan():
    analyzer = PostgreSQLPlanAnalyzer()
    node = analyzer._parse_plan_node(sort_plan(["created_at DESC", "id"])[0]["Plan"])
    assert node.sort_keys == ["created_at DESC", "id"]
    assert analyzer._parse_plan_node({"Node Type": "Seq Scan"}).sort_keys == []


@pytest.mark.parametrize(
    "keys, columns",
    [
        (["created_at"], ["created_at"]),
        (["created_at DESC", "id"], ["created_at", "id"]),
        (["o.created_at DESC NULLS LAST"], ["created_at"]),
        (['"CreatedAt" ASC'], ["CreatedAt"]),
        (['shop_order."weird ""col"""'], ['weird "col"']),
        (["a", "a DESC"], ["a"]),
    ],
)
def test_plain_columns_get_column_advice(keys, columns):
    suggestion = sort_suggestion(sort_plan(keys))
    assert suggestion.affected_columns == columns
    assert "sort columns: " + ", ".join(columns) in suggestion.sql_suggestion
    for column in columns:
        assert f"'{column}'" in suggestion.django_suggestion


@pytest.mark.parametrize(
    "keys",
    [
        ["(lower(name))"],
        ["((a + b))"],
        ["(created_at)::date"],
        ["created_at", "(lower(name))"],  # a mixed sort: a partial index would not help
        ["name USING <"],
    ],
)
def test_expression_keys_get_no_column_advice(keys):
    suggestion = sort_suggestion(sort_plan(keys))
    assert suggestion.affected_columns == []
    assert "sort columns" not in suggestion.sql_suggestion
    assert "expression" in suggestion.sql_suggestion
    assert "models.Index(fields=" not in suggestion.django_suggestion


@pytest.mark.parametrize("missing", [None, []])
def test_a_plan_without_sort_keys_does_not_invent_columns(missing):
    suggestion = sort_suggestion(sort_plan(missing))
    assert suggestion.affected_columns == []
    # no dangling "...sort columns: " with nothing after it
    assert not suggestion.sql_suggestion.rstrip().endswith(":")
    assert "does not list the sort key" in suggestion.sql_suggestion
    assert "models.Index(fields=" not in suggestion.django_suggestion


def test_a_fast_sort_gets_no_suggestion():
    analyzer = PostgreSQLPlanAnalyzer()
    suggestions = analyzer.analyze_plan(sort_plan(["id"], time=3.0))
    assert not [s for s in suggestions if s.title == "Expensive Sort Operation"]
