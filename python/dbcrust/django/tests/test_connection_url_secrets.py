"""A connection URL's password and token never come back out of the Python API."""

import pytest

import dbcrust
from dbcrust import connector

SECRET = "s3cr3t-pw"
TOKEN = "tok-abc123"
URL = f"postgres://app:{SECRET}@db.example.com:5432/shop?sslmode=require&token={TOKEN}"


class _NativeConnection:
    """What the compiled connection offers: it holds the *redacted* URL."""

    def __init__(self, url):
        self.connection_url = dbcrust.redact_url(url)
        self.database_type = "postgresql"

    def cursor(self):
        return object()


@pytest.fixture
def connection(monkeypatch):
    monkeypatch.setattr(
        connector, "py_connect", lambda url, timeout, auto_commit: _NativeConnection(url)
    )
    return connector.connect(URL)


def _everything_printable(obj):
    """repr, str, every instance attribute and every public property."""
    parts = [repr(obj), str(obj)] + [repr(value) for value in vars(obj).values()]
    for name in dir(obj):
        if name.startswith("_"):
            continue
        try:
            value = getattr(obj, name)
        except Exception:  # a property the fake native object does not have
            continue
        if not callable(value):
            parts.append(repr(value))
    return " ".join(parts)


def test_connection_url_is_the_redacted_one(connection):
    shown = connection.connection_url
    assert SECRET not in shown and TOKEN not in shown
    assert "db.example.com" in shown and "app" in shown
    assert "[REDACTED]" in shown


def test_no_attribute_or_repr_of_a_connection_holds_the_secret(connection):
    text = _everything_printable(connection)
    assert SECRET not in text
    assert TOKEN not in text


def test_a_cursor_does_not_carry_the_url_either(connection):
    cursor = connector.Cursor(object(), connection)
    assert SECRET not in _everything_printable(cursor)


def test_host_keyword_arguments_do_not_keep_the_password(monkeypatch):
    seen = {}

    def py_connect(url, timeout, auto_commit):
        seen["url"] = url
        return _NativeConnection(url)

    monkeypatch.setattr(connector, "py_connect", py_connect)
    connection = connector.connect(host="db.example.com", user="app", password=SECRET, database="shop")
    assert SECRET in seen["url"], "the native side still receives the real URL"
    assert SECRET not in _everything_printable(connection)


def test_a_connection_failure_does_not_echo_the_password(monkeypatch):
    def py_connect(url, timeout, auto_commit):
        # the native side redacts what it raises
        raise dbcrust.DbcrustConnectionError(
            f"Failed to connect to database: {dbcrust.redact_url(url)}"
        )

    monkeypatch.setattr(connector, "py_connect", py_connect)
    with pytest.raises(dbcrust.DbcrustConnectionError) as raised:
        connector.connect(URL)
    assert SECRET not in str(raised.value) and TOKEN not in str(raised.value)


def test_the_django_analyzer_keeps_only_the_redacted_url():
    from dbcrust.django.analyzer import DjangoAnalyzer

    analyzer = DjangoAnalyzer(dbcrust_url=URL)
    assert SECRET not in repr(analyzer.dbcrust_url)
    assert TOKEN not in repr(analyzer.dbcrust_url)
    assert SECRET not in " ".join(repr(value) for value in vars(analyzer).values())
