#!/usr/bin/env python3
"""Offline unit tests for check_artifact_sizes.py."""

from __future__ import annotations

import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import check_artifact_sizes as mod


class CheckArtifactSizesTests(unittest.TestCase):
    def test_load_budgets_and_fallback_parser_agree(self) -> None:
        sample = """
        # Comment
        [artifacts]
        "dbcrust-x86_64-unknown-linux-gnu.tar.gz" = 18_500_000 # trailing comment
        "dbcrust-*-manylinux_*_x86_64.whl" = 0
        "DBCrust-macos-arm64.dmg" = 25000000
        """
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "budgets.toml"
            path.write_text(sample, encoding="utf-8")
            parsed_std = mod.load_budgets(path)
            parsed_fallback = mod._parse_simple_toml(sample)
        expected = {
            "dbcrust-x86_64-unknown-linux-gnu.tar.gz": 18_500_000,
            "dbcrust-*-manylinux_*_x86_64.whl": 0,
            "DBCrust-macos-arm64.dmg": 25_000_000,
        }
        self.assertEqual(parsed_std, expected)
        self.assertEqual(parsed_fallback, expected)

    def test_exact_match_beats_glob_and_more_specific_glob_wins(self) -> None:
        budgets = {
            "dbcrust-*.tar.gz": 1_000,
            "dbcrust-x86_64-unknown-linux-gnu.tar.gz": 2_000,
            "dbcrust-*-manylinux_*_x86_64.whl": 3_000,
            "dbcrust-*.whl": 4_000,
        }
        self.assertEqual(
            mod.match_budget("dbcrust-x86_64-unknown-linux-gnu.tar.gz", budgets),
            ("dbcrust-x86_64-unknown-linux-gnu.tar.gz", 2_000),
        )
        self.assertEqual(
            mod.match_budget("dbcrust-1.0.0.tar.gz", budgets),
            ("dbcrust-*.tar.gz", 1_000),
        )
        self.assertEqual(
            mod.match_budget("dbcrust-1.0.0-cp310-abi3-manylinux_2_17_x86_64.whl", budgets),
            ("dbcrust-*-manylinux_*_x86_64.whl", 3_000),
        )

    def test_within_budget_passes_and_writes_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget = root / "budgets.toml"
            budget.write_text('[artifacts]\n"sample.tar.gz" = 1000\n', encoding="utf-8")
            artifact = root / "sample.tar.gz"
            artifact.write_bytes(b"x" * 500)
            summary = root / "summary.md"

            code = mod.main(["--budget", str(budget), "--summary", str(summary), str(artifact)])
            self.assertEqual(code, 0)
            text = summary.read_text(encoding="utf-8")
            self.assertIn("`sample.tar.gz`", text)
            self.assertIn("| OK |", text)

    def test_over_budget_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact = root / "sample.tar.gz"
            artifact.write_bytes(b"x" * 1001)
            code, markdown, warnings, errors = mod.check_artifacts(
                [artifact], {"sample.tar.gz": 1000}
            )
            self.assertEqual(code, 1)
            self.assertEqual(warnings, [])
            self.assertEqual(len(errors), 1)
            self.assertIn("OVER BUDGET", markdown)

    def test_over_budget_only_fails_a_pull_request(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget = root / "budgets.toml"
            budget.write_text('[artifacts]\n"sample.tar.gz" = 1000\n', encoding="utf-8")
            artifact = root / "sample.tar.gz"
            artifact.write_bytes(b"x" * 1001)
            args = ["--budget", str(budget), "--summary", "", str(artifact)]
            for event, expected in [("pull_request", 1), ("push", 0), ("workflow_dispatch", 0)]:
                with self.subTest(event=event), mock.patch.dict(
                    os.environ, {"GITHUB_EVENT_NAME": event}
                ):
                    self.assertEqual(mod.main(args), expected)

    def test_zero_or_missing_budget_warns_without_failing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a = root / "unmeasured.dmg"
            b = root / "unknown.zip"
            a.write_bytes(b"x" * 1000)
            b.write_bytes(b"y" * 2000)
            code, markdown, warnings, errors = mod.check_artifacts(
                [a, b], {"unmeasured.dmg": 0}
            )
            self.assertEqual(code, 0)
            self.assertEqual(errors, [])
            self.assertEqual(len(warnings), 2)
            self.assertIn("suggested +10% budget: 1100", warnings[0])
            self.assertIn("WARN (no budget)", markdown)

    def test_directory_skips_sha256_sidecars(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "dbcrust.tar.gz").write_bytes(b"abc")
            (root / "dbcrust.tar.gz.sha256").write_text("deadbeef  dbcrust.tar.gz\n", encoding="utf-8")
            found = mod.collect_files([str(root)])
            self.assertEqual([p.name for p in found], ["dbcrust.tar.gz"])

    def test_missing_file_returns_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            budget = Path(tmp) / "budgets.toml"
            budget.write_text("[artifacts]\n", encoding="utf-8")
            code = mod.main(["--budget", str(budget), os.path.join(tmp, "nope.tar.gz")])
            self.assertEqual(code, 1)

    def test_repo_budget_file_parses_with_both_parsers(self) -> None:
        text = mod.DEFAULT_BUDGET_PATH.read_text(encoding="utf-8")
        std = mod.load_budgets(mod.DEFAULT_BUDGET_PATH)
        fallback = mod._parse_simple_toml(text)
        self.assertEqual(std, fallback)
        self.assertGreater(std["dbcrust-x86_64-unknown-linux-gnu.tar.gz"], 0)


if __name__ == "__main__":
    unittest.main()
