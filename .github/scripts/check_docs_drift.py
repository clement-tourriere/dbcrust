#!/usr/bin/env python3
"""Fail when the docs name a backslash command, a flag or a config key that the
code does not have, or leave out a command that `\\h` lists. The truth is read
from the sources with regexes, so no build is needed. Run from the repository
root:

    python3 .github/scripts/check_docs_drift.py

Tests: python3 .github/scripts/test_check_docs_drift.py
"""
import glob
import re
import sys

DOCS = ["docs/src/content/docs/**/*.md", "docs/src/content/docs/**/*.mdx",
        "python/**/*.md", "skills/**/*.md", "README.md", "SECURITY.md",
        "CONTRIBUTING.md", "src/agent_guide.md"]
COMMAND_PAGE = "docs/src/content/docs/reference/backslash-commands.md"

# One allow-list per file, for a name that may appear there although the code
# does not have it. Everything else is checked everywhere.
ALLOWED_COMMANDS = {
    # removed in 1.0, named in the upgrade notes; `\N` is ClickHouse's NULL marker
    "docs/src/content/docs/reference/upgrading-to-1-0.md": {"encryptpass", "N"},
    "docs/src/content/docs/reference/stability.md": {"N"},
    "docs/src/content/docs/user-guide/basic-usage.md": {"N", "t"},
    "src/agent_guide.md": {"N"},
    # `\t` as a delimiter or a Go template escape, `\b` in a quoting rule
    "docs/src/content/docs/advanced/docker-integration.md": {"t"},
    "docs/src/content/docs/reference/url-schemes.md": {"t"},
    "docs/src/content/docs/user-guide/file-formats.md": {"t"},
    "docs/src/content/docs/user-guide/redis.md": {"t", "b"},
    # `host\INSTANCE`, a SQL Server named instance
    "docs/src/content/docs/user-guide/sqlserver.md": {"INSTANCE"},
}
# `\u2028`, `\x1b`, `\xFF`: escape sequences, in every file.
ESCAPE = re.compile(r"^(u[0-9a-fA-F]{4}|x[0-9a-fA-F]{1,2}|xHH|xNN)$")

# Tables that are free-form maps (`FREE_TABLES`), and tables that belong to
# another tool's TOML file (`OTHER_TOOLS`).
FREE_TABLES = ("ssh_tunnel_patterns", "sessions", "connections", "mcp_servers", "client")
OTHER_TOOLS = ("tool", "project", "build-system", "package", "dependencies", "workspace",
               "profile", "features", "lib", "bin", "target", "mcp_servers", "servers")

PYTHON = ("python", "py")
SUBCOMMANDS = {"broker", "secrets", "config", "agents"}
BINARIES = {"dbcrust": "dbcrust", "dbc": "dbcrust", "dbcrust-agent": "agent"}
COMMAND_WORD = re.compile(r"^(?:\S*/)?(dbcrust-agent|dbcrust|dbc)(?=\s|$)")
PREFIX = re.compile(r"^(?:\$\s+|sudo\s+|time\s+|exec\s+|env\s+|nohup\s+|[A-Za-z_][A-Za-z0-9_]*=\S*\s+)+")


def read(path):
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def load_truth(root="."):
    """Commands, flags (per binary) and config keys, from the code."""
    commands_rs = read(f"{root}/src/commands.rs")
    shortcuts = set(re.findall(r'CommandShortcut::\w+ => "\\\\(\w+)"', commands_rs))
    commands = set(shortcuts)
    # the parser-only arms, at 12-space indent
    commands |= set(re.findall(r'^ {12}"([a-z?]+)"(?: \| "[a-z?]+")* =>', commands_rs, re.M))
    commands |= {"help", "?"}

    def flags_of(paths, only_struct=None):
        found = {"help", "version"}
        for path in paths:
            text = read(path)
            if only_struct:
                text = re.search(r"pub struct %s \{.*?\n\}" % only_struct, text, re.S).group(0)
            found |= set(re.findall(r'long = "([a-z-]+)"', text))
            # `#[usage(long…)] pub field_name: …` -> --field-name
            for m in re.finditer(r'#\[usage\([^\]]*\blong\b[^\]]*\)\]\s*(?:///.*\s*)*(?:pub )?(\w+)\s*:', text):
                found.add(m.group(1).replace("_", "-"))
        return found

    keys = set(re.findall(r'^\s+path: "([^"]+)"', read(f"{root}/crates/app/src/config_editor.rs"), re.M))
    return {
        "commands": commands,
        "shortcuts": shortcuts,
        # flags per binary: `dbcrust` itself takes the ones of `struct Args`; its
        # subcommands (`broker`, `secrets`, `config`, `agents`) add their own
        "flags": {
            "dbcrust": flags_of([f"{root}/src/cli.rs"], only_struct="Args"),
            "subcommands": flags_of([f"{root}/src/cli.rs", *glob.glob(f"{root}/src/broker/*.rs"),
                                     *glob.glob(f"{root}/src/secrets_cli/*.rs")]),
            "agent": flags_of([f"{root}/crates/agent/src/cli.rs"]),
        },
        "keys": keys,
    }


def blank_quotes(text):
    """Replace quoted strings by '' so SQL, paths and operators inside them do not count."""
    return re.sub(r"'[^']*'|\"[^\"]*\"", "''", text)


def command_lines(line, inline):
    """The simple commands on a line that start with dbcrust, dbc or dbcrust-agent."""
    pieces = re.findall(r"`([^`]+)`", line) if inline else [line]
    found = []
    for piece in pieces:
        piece = blank_quotes(piece)
        piece = re.sub(r"\s#.*$", "", piece)
        for segment in re.split(r"\|\||&&|;|\||\$\(|`", piece):
            segment = PREFIX.sub("", segment.strip())
            m = COMMAND_WORD.match(segment)
            if m:
                found.append((BINARIES[m.group(1)], segment[m.end():]))
    return found


def check_text(path, text, truth):
    """The problems of one file, as `path:line: message` strings."""
    problems = []
    allowed = ALLOWED_COMMANDS.get(path, set())
    fence = None
    table = ""
    binary = None  # of a command line that ends in a backslash
    for number, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        where = f"{path}:{number}"
        if stripped.startswith("```"):
            fence = None if fence is not None else (stripped[3:].split() or [""])[0]
            table = ""
            binary = None
            continue

        # in Python source a command is written `"\\\\dt"`, and a single backslash is an escape
        pattern = r"(?<![\w:/.])\\\\([A-Za-z_?][A-Za-z0-9_?]*)" if fence in PYTHON else r"(?<![\\\w:/.])\\([A-Za-z_?][A-Za-z0-9_?]*)"
        for m in re.finditer(pattern, line):
            name = m.group(1)
            if name in truth["commands"] or name in allowed or ESCAPE.match(name):
                continue
            problems.append(f"{where}: unknown backslash command \\{name}")

        # flags: commands in any fence, or in inline code outside fences
        commands = command_lines(line, inline=fence is None)
        if binary and fence is not None:
            commands.append((binary, blank_quotes(line)))
        binary = None
        for kind, rest in commands:
            rest = re.split(r"\|\||&&|;|\|", rest)[0]
            words = rest.split()
            valid = truth["flags"][kind]
            if kind == "dbcrust" and SUBCOMMANDS & set(words):
                valid = valid | truth["flags"]["subcommands"]
            for m in re.finditer(r"(?<![\w-])--([a-z][a-z0-9-]*)", rest):
                if m.group(1) not in valid:
                    problems.append(f"{where}: unknown flag --{m.group(1)} for {kind}")
            if kind == "dbcrust" and len(words) >= 3 and words[0] == "config" and words[1] in ("get", "set"):
                key = words[2]
                known = key in truth["keys"] or any(k.startswith(key + ".") for k in truth["keys"])
                if re.fullmatch(r"[a-z_][a-z0-9_.]*", key) and not known and not key.startswith(FREE_TABLES):
                    problems.append(f"{where}: unknown config key {key}")
            if stripped.endswith("\\"):
                binary = kind

        if fence == "toml":
            m = re.match(r"\[+([\w.\-\"]+)\]+", stripped)
            if m:
                table = m.group(1)
            if table.split(".")[0] in OTHER_TOOLS:
                continue
            m2 = re.match(r"#?\s*([a-z_][a-z0-9_]*)\s*=", stripped)
            if m or m2:
                key = table if (m and not m2) else (f"{table}." if table else "") + m2.group(1)
                known = key in truth["keys"] or any(k.startswith(key + ".") for k in truth["keys"])
                if not known and not key.startswith(FREE_TABLES):
                    problems.append(f"{where}: unknown config key {key}")
    return problems


def missing_commands(page_text, truth):
    """Commands that `\\h` lists and the command page does not name."""
    return sorted(
        f"{COMMAND_PAGE}: command \\{name} is listed by \\h but not documented"
        for name in truth["shortcuts"]
        if not re.search(r"\\" + re.escape(name) + r"(?![A-Za-z_?])", page_text)
    )


def main():
    truth = load_truth()
    files = sorted({f for pattern in DOCS for f in glob.glob(pattern, recursive=True)})
    problems = []
    for path in files:
        problems += check_text(path, read(path), truth)
    problems += missing_commands(read(COMMAND_PAGE), truth)
    for problem in problems:
        print(problem)
    print(f"{len(problems)} problem(s) in {len(files)} files", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
