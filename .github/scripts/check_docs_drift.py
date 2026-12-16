#!/usr/bin/env python3
"""Fail when the docs name a backslash command, a dbcrust flag or a config key
that the code does not have. Reads the truth from the sources with regexes, so
it needs no build. Run from the repository root:

    python3 .github/scripts/check_docs_drift.py
"""
import glob
import re
import sys

DOCS = ["docs/src/content/docs/**/*.md", "docs/src/content/docs/**/*.mdx",
        "python/**/*.md", "skills/**/*.md", "README.md"]

# --- truth -----------------------------------------------------------------
commands_rs = open("src/commands.rs").read()
# `CommandShortcut::X => "\\x",` in fn command(), plus the parser-only arms.
COMMANDS = set(re.findall(r'CommandShortcut::\w+ => "\\\\(\w+)"', commands_rs))
COMMANDS |= set(re.findall(r'^ {12}"([a-z?]+)"(?: \| "[a-z?]+")* =>', commands_rs, re.M))
COMMANDS |= {"help", "?"}

FLAGS = set()
for path in ["src/cli.rs", *glob.glob("src/broker/*.rs"), *glob.glob("src/secrets_cli/*.rs"),
             *glob.glob("crates/agent/src/cli.rs")]:
    text = open(path).read()
    FLAGS |= set(re.findall(r'long = "([a-z-]+)"', text))
    # `#[usage(long…)] pub field_name: …` -> --field-name
    for m in re.finditer(r'#\[usage\([^\]]*\blong\b[^\]]*\)\]\s*(?:///.*\s*)*(?:pub )?(\w+)\s*:', text):
        FLAGS.add(m.group(1).replace("_", "-"))
FLAGS |= {"help", "version"}

KEYS = set(re.findall(r'^\s+path: "([^"]+)"', open("crates/app/src/config_editor.rs").read(), re.M))
# Tables that are free-form maps, or belong to another tool's config file.
FREE_TABLES = ("ssh_tunnel_patterns", "sessions", "connections", "mcp_servers", "client")

# Escape sequences and other tools' backslash words that appear in prose.
NOT_COMMANDS = {"n", "N", "t", "r", "b", "a", "xff", "xAA", "xHH", "xNN", "INSTANCE", "z", "du",
                "encryptpass"}  # removed in 1.0, named in the upgrade notes

# --- scan ------------------------------------------------------------------
errors = []
files = sorted({f for pattern in DOCS for f in glob.glob(pattern, recursive=True)})
for path in files:
    fence = None
    table = ""
    continued = False
    for number, line in enumerate(open(path), 1):
        stripped = line.strip()
        if stripped.startswith("```"):
            fence = None if fence is not None else stripped[3:].split()[0] if stripped[3:] else ""
            table = ""
            continue
        where = f"{path}:{number}"

        for m in re.finditer(r'(?<![\\\w:/.])\\([A-Za-z_?]+)', line):
            name = m.group(1)
            if name not in COMMANDS and name not in NOT_COMMANDS and not name.startswith("n"):
                errors.append(f"{where}: unknown backslash command \\{name}")

        starts = fence in ("bash", "sh", "shell", "console") and re.match(r'\s*(sudo )?(dbcrust|dbc|dbcrust-agent)\s', line)
        if starts or continued:
            command = line.split("#")[0].split("|")[0]
            command = re.sub(r"'[^']*'|\"[^\"]*\"", "''", command)  # drop quoted SQL
            for m in re.finditer(r'(?<![\w-])--([a-z][a-z0-9-]*)', command):
                if m.group(1) not in FLAGS:
                    errors.append(f"{where}: unknown flag --{m.group(1)}")
        continued = bool(starts or continued) and stripped.endswith("\\")

        if fence == "toml":
            m = re.match(r'\[+([\w.\-"]+)\]+', stripped)
            if m:
                table = m.group(1)
            m2 = re.match(r'#?\s*([a-z_][a-z0-9_]*)\s*=', stripped)
            if m or m2:
                key = table if (m and not m2) else (f"{table}." if table else "") + m2.group(1)
                known = key in KEYS or any(k.startswith(key + ".") for k in KEYS)
                if not known and not key.startswith(FREE_TABLES):
                    errors.append(f"{where}: unknown config key {key}")

for error in errors:
    print(error)
print(f"{len(errors)} problem(s) in {len(files)} files", file=sys.stderr)
sys.exit(1 if errors else 0)
