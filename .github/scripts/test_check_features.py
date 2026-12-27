"""Offline tests for the shared feature-matrix script (stdlib unittest)."""

import os
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parent / "check_features.sh"

EXPECTED_25 = [
    "",
    "standard",
    "standard,python",
    "postgres",
    "mysql",
    "sqlite",
    "mongodb",
    "clickhouse",
    "elasticsearch",
    "white-dragon",
    "redis",
    "mssql",
    "oracle",
    "redshift",
    "libsql",
    "influxdb",
    "s3",
    "dynamodb",
    "cloudwatch",
    "aws",
    "files",
    "docker",
    "ai",
    "explain-tui",
    "clipboard",
]


class FeatureScriptTests(unittest.TestCase):
    def list_sets(self, *extra_args: str) -> list[str]:
        out = subprocess.check_output(
            ["bash", str(SCRIPT), "--list", *extra_args], text=True
        )
        return out.splitlines()

    def test_all_25_sets_present_and_partitioned_across_three_shards(self):
        all_sets = self.list_sets()
        self.assertEqual(len(all_sets), 25)
        self.assertEqual(set(all_sets), set(EXPECTED_25))

        shards = [self.list_sets("--shard", str(i)) for i in (1, 2, 3)]
        combined = [item for shard in shards for item in shard]
        self.assertEqual(combined, all_sets)
        self.assertEqual([len(s) for s in shards], [9, 8, 8])

    def test_shard_collects_failures_and_runs_remaining_sets(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "calls.log"
            fake_cargo = Path(tmp) / "fake-cargo"
            fake_cargo.write_text(
                "#!/usr/bin/env bash\n"
                'features=""\n'
                'while [ $# -gt 0 ]; do\n'
                '  if [ "$1" = "--features" ]; then features="$2"; shift 2; else shift; fi\n'
                'done\n'
                f'printf "%s\\n" "$features" >> "{log}"\n'
                'if [ "$features" = "mysql" ] || [ "$features" = "redshift" ]; then exit 1; fi\n'
                'exit 0\n',
                encoding="utf-8",
            )
            fake_cargo.chmod(fake_cargo.stat().st_mode | stat.S_IXUSR)

            env = {**os.environ, "CARGO": str(fake_cargo)}
            proc = subprocess.run(
                ["bash", str(SCRIPT), "--shard", "1"],
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(proc.returncode, 1)
            self.assertEqual(log.read_text().splitlines(), self.list_sets("--shard", "1"))
            self.assertIn("mysql", proc.stderr)
            self.assertIn("redshift", proc.stderr)


if __name__ == "__main__":
    unittest.main()
