"""Tests for the docs drift check (stdlib unittest).

Run from anywhere: the truth is read from the real sources of this repository,
and every case feeds the checker a small invented page.
"""

import os
from pathlib import Path
import unittest

import check_docs_drift as drift

ROOT = Path(__file__).resolve().parents[2]
os.chdir(ROOT)
TRUTH = drift.load_truth()
PAGE = "docs/src/content/docs/user-guide/example.md"


def problems(text, path=PAGE):
    return drift.check_text(path, text, TRUTH)


def fenced(*lines, label="bash"):
    return "\n".join([f"```{label}", *lines, "```"])


class Commands(unittest.TestCase):
    def test_a_real_command_passes(self):
        self.assertEqual(problems("Run `\\dt` or `\\du` or `\\n`."), [])

    def test_an_unknown_command_fails(self):
        self.assertEqual(len(problems("Run `\\nosuch`.")), 1)

    def test_a_name_starting_with_n_is_not_exempt(self):
        self.assertEqual(len(problems("Run `\\named`.")), 1)

    def test_a_command_that_exists_only_in_the_docs_fails(self):
        self.assertEqual(len(problems("Run `\\timing`.")), 1)

    def test_a_removed_command_fails_everywhere_but_the_upgrade_page(self):
        self.assertEqual(len(problems("Run `\\encryptpass`.")), 1)
        upgrade = "docs/src/content/docs/reference/upgrading-to-1-0.md"
        self.assertEqual(problems("`\\encryptpass` is gone.", upgrade), [])

    def test_a_renamed_command_is_caught(self):
        truth = dict(TRUTH, commands=TRUTH["commands"] - {"du"})
        self.assertEqual(len(drift.check_text(PAGE, "Run `\\du`.", truth)), 1)

    def test_escape_sequences_are_not_commands(self):
        self.assertEqual(problems("JSON writes \\u2028 and \\x1b and \\xFF."), [])

    def test_python_source_names_a_command_with_two_backslashes(self):
        good = fenced('dbcrust.run_command(["dbcrust", url, "-c", "\\\\dt"])', label="python")
        bad = fenced('dbcrust.run_command(["dbcrust", url, "-c", "\\\\nosuch"])', label="python")
        self.assertEqual(problems(good), [])
        self.assertEqual(len(problems(bad)), 1)

    def test_a_single_backslash_in_python_is_an_escape(self):
        self.assertEqual(problems(fenced('print("a\\nAvailable")', label="python")), [])

    def test_every_command_of_help_must_be_on_the_command_page(self):
        names = sorted(TRUTH["shortcuts"])
        page = " ".join(f"`\\{name}`" for name in names)
        self.assertEqual(drift.missing_commands(page, TRUTH), [])
        without = page.replace("`\\vcr`", "")
        missing = drift.missing_commands(without, TRUTH)
        self.assertEqual(len(missing), 1)
        self.assertIn("\\vcr", missing[0])

    def test_a_longer_name_does_not_document_a_shorter_one(self):
        missing = drift.missing_commands("`\\dtx`", TRUTH)
        self.assertTrue(any("\\dt " in m for m in missing))


class Flags(unittest.TestCase):
    def test_a_real_flag_passes(self):
        self.assertEqual(problems(fenced("dbcrust x --read-only --timeout 5 -o json")), [])

    def test_an_unknown_flag_fails(self):
        self.assertEqual(len(problems(fenced("dbcrust x --nope"))), 1)

    def test_an_environment_prefix_does_not_hide_a_flag(self):
        self.assertEqual(len(problems(fenced("DBCRUST_FORMAT=json dbcrust x --nope"))), 1)

    def test_a_prompt_sign_does_not_hide_a_flag(self):
        self.assertEqual(len(problems(fenced("$ dbcrust x --nope"))), 1)

    def test_a_command_after_a_pipe_is_checked(self):
        self.assertEqual(len(problems(fenced("echo hi | dbcrust x --nope"))), 1)

    def test_an_unlabelled_fence_is_checked(self):
        self.assertEqual(len(problems(fenced("dbcrust x --nope", label=""))), 1)

    def test_inline_code_is_checked(self):
        self.assertEqual(len(problems("Use `dbcrust x --nope` here.")), 1)
        self.assertEqual(problems("Use `dbcrust x --read-only` here."), [])

    def test_a_continued_line_is_checked(self):
        self.assertEqual(len(problems(fenced("dbcrust x \\", "  --nope"))), 1)

    def test_another_tools_flags_after_and_are_not_checked(self):
        self.assertEqual(problems(fenced("dbcrust x -c 'select 1' && other-tool --flag")), [])
        self.assertEqual(problems(fenced("dbcrust x | jq --raw-output .")), [])

    def test_a_flag_inside_quoted_sql_is_not_checked(self):
        self.assertEqual(problems(fenced("dbcrust x -c \"select 1 --comment\"")), [])

    def test_each_binary_has_its_own_flags(self):
        self.assertEqual(len(problems(fenced("dbcrust x --socket /tmp/s"))), 1)
        self.assertEqual(problems(fenced("dbcrust-agent list --socket /tmp/s")), [])
        self.assertEqual(len(problems(fenced("dbcrust-agent list --read-only"))), 1)

    def test_a_flag_of_manage_py_is_not_a_dbcrust_flag(self):
        self.assertEqual(problems(fenced("python manage.py dbcrust --database analytics")), [])

    def test_the_agent_guide_and_the_policies_are_scanned(self):
        for path in ("src/agent_guide.md", "SECURITY.md", "CONTRIBUTING.md"):
            self.assertTrue(any(path in pattern or Path(path).match(pattern) for pattern in drift.DOCS), path)


class Config(unittest.TestCase):
    def test_a_real_key_passes(self):
        self.assertEqual(problems(fenced("default_limit = 100", label="toml")), [])

    def test_an_unknown_key_fails(self):
        self.assertEqual(len(problems(fenced("no_such_key = 1", label="toml"))), 1)

    def test_another_tools_toml_is_ignored(self):
        text = fenced("[tool.pytest.ini_options]", "addopts = \"-q\"", label="toml")
        self.assertEqual(problems(text), [])

    def test_config_set_checks_the_key(self):
        self.assertEqual(problems(fenced("dbcrust config set default_limit 5")), [])
        self.assertEqual(len(problems(fenced("dbcrust config set no_such_key 5"))), 1)

    def test_a_placeholder_is_not_a_key(self):
        self.assertEqual(problems(fenced("dbcrust config get [KEY]")), [])


class Repository(unittest.TestCase):
    def test_the_repository_has_no_drift(self):
        self.assertEqual(drift.main(), 0)


if __name__ == "__main__":
    unittest.main()
