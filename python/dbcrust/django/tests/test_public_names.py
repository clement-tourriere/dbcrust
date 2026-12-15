"""Names ``dbcrust.django`` exports must work: nothing is exported that only raises."""

import dbcrust.django as dbcrust_django


def test_every_exported_name_exists():
    for name in dbcrust_django.__all__:
        assert hasattr(dbcrust_django, name), name


def test_transaction_helper_is_gone():
    # It raised NotImplementedError on every call: DBCrust connections are autocommit-only
    assert "transaction" not in dbcrust_django.__all__
    assert not hasattr(dbcrust_django, "transaction")


def test_top_level_public_names():
    import dbcrust

    # Internal plumbing stays importable but is not advertised
    for name in ("run_cli_loop", "PyDatabase", "PyConfig"):
        assert name not in dbcrust.__all__, name
        assert hasattr(dbcrust, name), name
    for name in dbcrust.__all__:
        assert hasattr(dbcrust, name), name
