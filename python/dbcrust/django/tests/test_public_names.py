"""Names ``dbcrust.django`` exports must work: nothing is exported that only raises."""

import dbcrust.django as dbcrust_django


def test_every_exported_name_exists():
    for name in dbcrust_django.__all__:
        assert hasattr(dbcrust_django, name), name


def test_transaction_helper_is_gone():
    # It raised NotImplementedError on every call: DBCrust connections are autocommit-only
    assert "transaction" not in dbcrust_django.__all__
    assert not hasattr(dbcrust_django, "transaction")
