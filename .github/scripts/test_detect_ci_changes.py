"""Offline tests for CI change detection (stdlib unittest)."""

from pathlib import Path
import subprocess
import tempfile
import unittest

import detect_ci_changes as detector


class ClassifyPathsTests(unittest.TestCase):
    def assertJobs(self, actual: dict[str, bool], expected_true: set[str]):
        expected = {job: (job in expected_true) for job in detector.ALL_JOBS}
        self.assertEqual(actual, expected)

    def test_docs_only_pr(self):
        self.assertJobs(
            detector.classify_paths(
                ["docs/src/content/docs/user-guide/postgresql.md"],
                features_table_changed=False,
            ),
            {"docs"},
        )

    def test_core_change_pr(self):
        self.assertJobs(
            detector.classify_paths(
                ["crates/core/src/format.rs"],
                features_table_changed=False,
            ),
            {"rust", "compat", "gui", "gui_windows", "aws"},
        )

    def test_cli_src_only_pr(self):
        self.assertJobs(
            detector.classify_paths(
                ["src/commands.rs"],
                features_table_changed=False,
            ),
            {"rust", "compat"},
        )

    def test_gui_only_pr(self):
        self.assertJobs(
            detector.classify_paths(
                ["gui/src/shell.rs"],
                features_table_changed=False,
            ),
            {"gui", "gui_windows"},
        )

    def test_gui_docs_only_skip_builds(self):
        self.assertJobs(
            detector.classify_paths(
                [
                    "gui/ARCHITECTURE.md",
                    "gui/bundle/linux/README.md",
                    "gui/bundle/macos/README.md",
                    "gui/bundle/windows/README.md",
                    ".github/workflows/desktop-app.yml",
                ],
                features_table_changed=False,
            ),
            set(),
        )

    def test_lockfile_pr(self):
        self.assertJobs(
            detector.classify_paths(
                ["Cargo.lock", "gui/Cargo.lock"],
                features_table_changed=False,
            ),
            {"rust", "compat", "gui", "gui_windows", "aws"},
        )

    def test_cargo_toml_features_table_triggers_features(self):
        self.assertJobs(
            detector.classify_paths(["Cargo.toml"], features_table_changed=False),
            {"rust", "compat", "gui", "gui_windows", "aws"},
        )
        self.assertJobs(
            detector.classify_paths(["Cargo.toml"], features_table_changed=True),
            {"rust", "compat", "gui", "gui_windows", "aws", "features"},
        )

    def test_drivers_and_feature_script_trigger_features(self):
        self.assertJobs(
            detector.classify_paths(["crates/drivers/src/lib.rs"], False),
            {"rust", "compat", "gui", "gui_windows", "features"},
        )
        self.assertJobs(
            detector.classify_paths([".github/scripts/check_features.sh"], False),
            {"features"},
        )

    def test_aws_crates_trigger_aws(self):
        for path in [
            "crates/aws/src/http.rs",
            "crates/driver-s3/src/lib.rs",
            "crates/driver-dynamodb/src/ops.rs",
            "crates/driver-cloudwatch/src/lib.rs",
            "crates/core/src/s3_command.rs",
            "crates/core/src/database.rs",
            "crates/core/Cargo.toml",
        ]:
            with self.subTest(path=path):
                self.assertJobs(
                    detector.classify_paths([path], False),
                    {"rust", "compat", "gui", "gui_windows", "aws"},
                )

    def test_platform_paths_trigger_macos(self):
        for path in [
            "crates/secrets/src/keychain.rs",
            "crates/broker/src/service.rs",
        ]:
            with self.subTest(path=path):
                self.assertJobs(
                    detector.classify_paths([path], False),
                    {"rust", "compat", "gui", "gui_windows", "macos"},
                )

        for path in [
            "gui/src/tray.rs",
            "gui/src/tray_extra.rs",
            "gui/src/tray/model.rs",
            "gui/src/menubar.rs",
            "gui/src/lifecycle.rs",
            "gui/src/main.rs",
            "gui/src/lib.rs",
            "gui/bundle/macos/bundle.sh",
            "gui/core/src/env.rs",
        ]:
            with self.subTest(path=path):
                self.assertJobs(
                    detector.classify_paths([path], False),
                    {"gui", "gui_windows", "macos"},
                )

    def test_skill_triggers_rust_tests(self):
        self.assertJobs(
            detector.classify_paths(["skills/dbcrust/SKILL.md"], False),
            {"rust"},
        )

    def test_python_and_root_docs_need_only_guard(self):
        self.assertJobs(
            detector.classify_paths(
                [
                    "python/dbcrust/django/analyzer.py",
                    "README.md",
                    "CLAUDE.md",
                    ".github/artifact-size-budgets.toml",
                    ".github/scripts/check_artifact_sizes.py",
                    ".github/scripts/test_check_artifact_sizes.py",
                ],
                False,
            ),
            set(),
        )

    def test_ci_yml_self_change_and_unknown_path_run_everything(self):
        for path in [
            ".github/workflows/ci.yml",
            ".github/scripts/detect_ci_changes.py",
            ".github/scripts/test_detect_ci_changes.py",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "brand_new_top_level_file.txt",
        ]:
            with self.subTest(path=path):
                self.assertEqual(
                    detector.classify_paths([path], False),
                    detector.all_true(),
                )


class GitIntegrationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "--quiet")

    def git(self, *args) -> str:
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
        unsigned = ["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]
        return subprocess.check_output(
            ["git", *identity, *unsigned, *args], cwd=self.root, text=True
        ).strip()

    def write_and_commit(self, files: dict[str, str], msg: str) -> str:
        for rel, content in files.items():
            path = self.root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        self.git("add", "--all")
        self.git("commit", "--quiet", "--message", msg)
        return self.git("rev-parse", "HEAD")

    def test_unreadable_or_zero_base_fails_closed(self):
        base = self.write_and_commit({"README.md": "hi\n"}, "init")
        self.assertEqual(
            detector.decide("pull_request", "0" * 40, full=False, root=self.root),
            detector.all_true(),
        )
        self.assertEqual(
            detector.decide("pull_request", "deadbeef", full=False, root=self.root),
            detector.all_true(),
        )
        self.assertEqual(
            detector.decide("pull_request", "", full=False, root=self.root),
            detector.all_true(),
        )
        # Sanity check with valid base and no diff
        self.assertEqual(
            detector.decide("pull_request", base, full=False, root=self.root),
            detector.all_false(),
        )

    def test_moving_a_file_out_of_a_crate_still_runs_the_rust_jobs(self):
        base = self.write_and_commit({"crates/core/src/a.rs": "// text\n" * 20}, "init")
        (self.root / "docs").mkdir()
        self.git("mv", "crates/core/src/a.rs", "docs/a.md")
        self.git("commit", "--quiet", "--message", "move")
        selected = detector.decide("pull_request", base, full=False, root=self.root)
        self.assertTrue(selected["rust"])
        self.assertTrue(selected["docs"])

    def test_full_flag_forces_all_jobs(self):
        base = self.write_and_commit({"README.md": "hi\n"}, "init")
        self.assertEqual(
            detector.decide("pull_request", base, full=True, root=self.root),
            detector.all_true(),
        )

    def test_push_to_main_runs_main_jobs_regardless(self):
        base = self.write_and_commit({"docs/index.md": "v1\n"}, "init")
        self.write_and_commit({"docs/index.md": "v2\n"}, "docs")
        actual = detector.decide("push", base, full=False, root=self.root)
        expected = {job: (job in detector.MAIN_ALWAYS_JOBS) for job in detector.ALL_JOBS}
        self.assertEqual(actual, expected)

    def test_cargo_toml_features_diff_detection(self):
        base = self.write_and_commit(
            {
                "Cargo.toml": '[package]\nname = "x"\n[features]\ndefault = ["a"]\na = []\n'
            },
            "init",
        )
        # Non-feature edit in Cargo.toml -> features stays False
        self.write_and_commit(
            {
                "Cargo.toml": '[package]\nname = "y"\n[features]\ndefault = ["a"]\na = []\n'
            },
            "pkg edit",
        )
        res = detector.decide("pull_request", base, full=False, root=self.root)
        self.assertFalse(res["features"])
        self.assertTrue(res["rust"])

        # Feature table edit -> features becomes True
        self.write_and_commit(
            {
                "Cargo.toml": '[package]\nname = "y"\n[features]\ndefault = ["a", "b"]\na = []\nb = []\n'
            },
            "features edit",
        )
        res = detector.decide("pull_request", base, full=False, root=self.root)
        self.assertTrue(res["features"])


if __name__ == "__main__":
    unittest.main()
