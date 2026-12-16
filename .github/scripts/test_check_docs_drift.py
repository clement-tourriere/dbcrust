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
        for path in ("src/agent_guide.md", "SECURITY.md", "CONTRIBUTING.md", "docs/public/llms.txt"):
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


class ReferencePages(unittest.TestCase):
    """Each reference page has what the code has, and nothing else."""

    def test_config_keys_both_ways(self):
        keys = sorted(TRUTH["keys"])
        page = "\n".join(["| Key | Default |", "|---|---|", *(f"| `{key}` | `1` |" for key in keys)])
        self.assertEqual(drift.check_config_page(page, TRUTH), [])
        missing = drift.check_config_page(page.replace("| `default_limit` | `1` |\n", ""), TRUTH)
        self.assertEqual(len(missing), 1)
        self.assertIn("default_limit is in the code but not documented", missing[0])
        extra = drift.check_config_page(page + "\n| `gone` | `1` |", TRUTH)
        self.assertEqual(len(extra), 1)
        self.assertIn("gone is documented but not in the code", extra[0])

    def test_other_tables_of_the_config_page_are_not_keys(self):
        page = "| File | Content |\n|---|---|\n| `sessions.toml` | Sessions |"
        self.assertFalse(any("sessions.toml" in p for p in drift.check_config_page(page, TRUTH)))

    def test_flags_both_ways(self):
        flags = set().union(*TRUTH["flags"].values()) - TRUTH["hidden_flags"]
        page = " ".join(f"`--{flag}`" for flag in sorted(flags))
        self.assertEqual(drift.check_cli_page(page, TRUTH), [])
        self.assertEqual(len(drift.check_cli_page(page.replace("`--read-only`", ""), TRUTH)), 1)
        self.assertEqual(len(drift.check_cli_page(page + " `--nope`", TRUTH)), 1)

    def test_a_hidden_flag_needs_no_documentation(self):
        self.assertIn("target-os", TRUTH["hidden_flags"])
        self.assertNotIn("read-only", TRUTH["hidden_flags"])

    def test_schemes_both_ways(self):
        page = " ".join(f"`{scheme}://`" for scheme in sorted(TRUTH["schemes"]))
        self.assertEqual(drift.check_url_page(page, TRUTH), [])
        self.assertEqual(len(drift.check_url_page(page.replace("`rediss://`", ""), TRUTH)), 1)
        self.assertEqual(len(drift.check_url_page(page + " `oracle://`", TRUTH)), 1)

    def test_schemes_come_from_the_match_and_from_the_constants(self):
        for scheme in ("postgres", "redis+unix", "influxdb3+https", "ddb", "session", "vault"):
            self.assertIn(scheme, TRUTH["schemes"])


class EnginePages(unittest.TestCase):
    PAGE = "\n".join(["`redis://` `valkey://`", *(f"## {h}" for h in drift.ENGINE_HEADINGS)])
    TABLE = "| [Redis](/dbcrust/user-guide/redis/) | Yes |"
    ONE = {"engines": {"Redis": {"redis", "rediss"}}}

    def run_with(self, page, table=TABLE, truth=ONE):
        return drift.engine_problems(table, {"user-guide/redis": page}, truth)

    def test_a_complete_page_passes(self):
        self.assertEqual(self.run_with(self.PAGE), [])

    def test_an_extra_heading_is_allowed(self):
        self.assertEqual(self.run_with(self.PAGE.replace("## Browse", "## Streams\n## Browse")), [])

    def test_a_missing_heading_fails(self):
        self.assertEqual(len(self.run_with(self.PAGE.replace("## Limits", ""))), 1)

    def test_a_wrong_order_fails(self):
        swapped = self.PAGE.replace("## Browse", "## X").replace("## Values", "## Browse").replace("## X", "## Values")
        self.assertEqual(len(self.run_with(swapped)), 1)

    def test_a_heading_in_a_code_block_does_not_count(self):
        fenced_heading = self.PAGE.replace("## Limits", "```text\n## Limits\n```")
        self.assertEqual(len(self.run_with(fenced_heading)), 1)

    def test_an_engine_without_a_row_fails(self):
        truth = {"engines": {**self.ONE["engines"], "Oracle": {"oracle"}}}
        found = self.run_with(self.PAGE, truth=truth)
        self.assertEqual(len(found), 1)
        self.assertIn("Oracle", found[0])

    def test_the_engines_come_from_the_code(self):
        self.assertIn("influxdb2s", TRUTH["engines"]["InfluxDB"])
        self.assertEqual(TRUTH["engines"]["MySQL"], {"mysql"})
        self.assertGreaterEqual(len(TRUTH["engines"]), 19)


class Links(unittest.TestCase):
    SITE = {
        "pages": {"": {"_top"}, "quick-start": {"_top", "next"}, "user-guide/example": {"_top", "here"}},
        "redirects": {"old": "/dbcrust/quick-start/#next"},
        "public": {"install.sh", "demo/cli.gif"},
        "sidebar": {"quick-start", "user-guide/example"},
    }

    def links(self, text, path=PAGE):
        return drift.check_links(path, text, self.SITE)

    def test_good_links_pass(self):
        self.assertEqual(self.links("[a](/dbcrust/quick-start/#next) [b](/dbcrust/) [c](#here) "
                                    "![d](/dbcrust/demo/cli.gif) <img src=\"/dbcrust/demo/cli.gif\">"), [])

    def test_bad_links_fail(self):
        for text in ("[a](/dbcrust/nope/)", "[a](/dbcrust/quick-start/#nope)", "[a](#nope)", "[a](/quick-start/)",
                     "![a](/dbcrust/demo/nope.gif)", '<a href="/dbcrust/nope/">x</a>', "      link: /dbcrust/nope/"):
            self.assertEqual(len(self.links(text)), 1, text)

    def test_a_link_to_a_moved_page_fails(self):
        self.assertIn("moved", self.links("[a](/dbcrust/old/)")[0])

    def test_the_published_address_is_checked_everywhere(self):
        good = "See https://clement-tourriere.github.io/dbcrust/quick-start/."
        self.assertEqual(self.links(good, "README.md"), [])
        self.assertEqual(self.links(fenced("curl -fsSL https://clement-tourriere.github.io/dbcrust/install.sh | sh")), [])
        self.assertEqual(len(self.links(good.replace("quick-start", "nope"), "README.md")), 1)

    def test_a_path_in_a_code_block_is_not_a_link(self):
        self.assertEqual(self.links(fenced("[a](/etc/passwd)")), [])

    def test_fragments_follow_the_heading_rules(self):
        text = "## Use `\\x` and [this](/a/)\n## A, b & c\n## Same\n## Same\n```sh\n# no\n```\n"
        self.assertEqual(drift.anchors(text), {"_top", "use-x-and-this", "a-b--c", "same", "same-1"})

    def test_redirects(self):
        self.assertEqual(drift.check_site(self.SITE), [])
        for change in ({"redirects": {"old": "/dbcrust/nope/"}}, {"redirects": {"quick-start": "/dbcrust/"}},
                       {"redirects": {"old": "/dbcrust/older/", "older": "/dbcrust/"}}):
            self.assertEqual(len(drift.check_site({**self.SITE, **change})), 1, change)

    def test_a_page_and_the_sidebar_must_agree(self):
        self.assertEqual(len(drift.check_site({**self.SITE, "sidebar": {"quick-start"}})), 1)
        self.assertEqual(len(drift.check_site({**self.SITE, "sidebar": self.SITE["sidebar"] | {"nope"}})), 1)

    def test_the_real_redirects_are_read(self):
        redirects = drift.load_site()["redirects"]
        self.assertEqual(redirects["configuration"], "/dbcrust/reference/configuration-reference/")
        self.assertEqual(redirects["ai-agents/safety"], "/dbcrust/ai-agents/quickstart/#read-only-limits")


class Repository(unittest.TestCase):
    def test_every_exception_is_still_needed(self):
        for path, names in drift.ALLOWED_COMMANDS.items():
            text = drift.read(path)
            for name in names:
                self.assertRegex(text, r"\\" + name + r"(?![A-Za-z0-9_?])", path)

    def test_the_repository_has_no_drift(self):
        self.assertEqual(drift.main(), 0)


if __name__ == "__main__":
    unittest.main()
