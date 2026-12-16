#!/usr/bin/env python3
"""Fail when the docs and the code disagree. Checked:

- every backslash command, flag and config key the docs name exists in the code;
- the reference pages leave out no command, flag, config key or URL scheme, and
  list none that the code does not have;
- every engine has a row in engines.md and a page with the shared headings;
- every internal link, fragment and redirect leads somewhere, and every page is
  in the sidebar.

The truth is read from the sources with regexes, so no build is needed. Run from
the repository root:

    python3 .github/scripts/check_docs_drift.py

Tests: python3 .github/scripts/test_check_docs_drift.py
"""
import glob
import re
import sys

DOCS = ["docs/src/content/docs/**/*.md", "docs/src/content/docs/**/*.mdx",
        "python/**/*.md", "skills/**/*.md", "README.md", "SECURITY.md",
        "CONTRIBUTING.md", "src/agent_guide.md", "docs/public/llms.txt"]
PAGES = "docs/src/content/docs"
COMMAND_PAGE = f"{PAGES}/reference/backslash-commands.md"
CONFIG_PAGE = f"{PAGES}/reference/configuration-reference.md"
CLI_PAGE = f"{PAGES}/reference/cli.md"
URL_PAGE = f"{PAGES}/reference/url-schemes.md"
ENGINES_PAGE = f"{PAGES}/engines.md"
ASTRO_CONFIG = "docs/astro.config.mjs"

BASE = "/dbcrust"
SITE = "https://clement-tourriere.github.io"
# The headings every engine page has, in this order (others may sit between them)
ENGINE_HEADINGS = ["Connect", "Run queries", "Browse", "Values", "Read-only", "Agents", "Limits"]

# One allow-list per file, for a name that may appear there although the code
# does not have it. Everything else is checked everywhere.
ALLOWED_COMMANDS = {
    # removed in 1.0, named in the upgrade notes; `\N` is ClickHouse's NULL marker
    "docs/src/content/docs/reference/upgrading-to-1-0.md": {"encryptpass", "N"},
    "docs/src/content/docs/reference/stability.md": {"N"},
    "docs/src/content/docs/user-guide/clickhouse.md": {"N"},
    "src/agent_guide.md": {"N"},
    # commands of psql and mysql that DBCrust does not have
    "docs/src/content/docs/user-guide/coming-from-psql.md": {
        "copy", "timing", "watch", "set", "gset", "df", "dn", "dv", "G"},
    "docs/src/content/docs/user-guide/mysql.md": {"G"},
    # `\t` as a delimiter, `\b` in a quoting rule
    "docs/src/content/docs/user-guide/file-formats.md": {"t"},
    "docs/src/content/docs/user-guide/redis.md": {"t", "b"},
    # a Windows path
    "docs/src/content/docs/installation.mdx": {"Programs"},
}
# `\u2028`, `\x1b`, `\xff00`: escape sequences and binary values, in every file.
ESCAPE = re.compile(r"^(u[0-9a-fA-F]{4}|x[0-9a-fA-F]+|xHH|xNN)$")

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

    def schemes_of():
        """Scheme -> itself for all that a URL can start with, and the schemes of each engine."""
        database_rs = read(f"{root}/crates/core/src/database.rs")
        consts = {name: re.findall(r'"([^"]+)"', body) for name, body in
                  re.findall(r"const (\w+_SCHEMES): \[&str; \d+\] = \[(.*?)\];", database_rs, re.S)}
        table = re.search(r"fn url_schemes\(&self\)[^;{]*\{.*?\n    \}\n", database_rs, re.S).group(0)
        engines = {}
        for engine, body in re.findall(r"DatabaseType::(\w+) => &(\[[^\]]*\]|\w+)", table):
            engines[engine] = set(consts.get(body) or re.findall(r'"([^"]+)"', body))
        url_rs = read(f"{root}/src/url_scheme.rs")
        body = re.search(r"fn from_scheme_string\(.*?\n    \}\n", url_rs, re.S).group(0)
        arms = re.findall(r'^\s+((?:"[^"]+"(?: \| )?)+) => Ok', body, re.M)
        schemes = {name for arm in arms for name in re.findall(r'"([^"]+)"', arm)}
        for const in re.findall(r"(\w+_SCHEMES)\.contains", body):
            schemes |= set(consts[const])
        return schemes, engines

    schemes, engines = schemes_of()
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
        # flags that `--help` does not show: they may be named, but need no docs
        "hidden_flags": {name.replace("_", "-") for path in (f"{root}/src/cli.rs", f"{root}/crates/agent/src/cli.rs")
                         for name in re.findall(r"#\[usage\([^\]]*\bhide\b[^\]]*\)\]\s*(?:pub )?(\w+)\s*:", read(path))},
        "keys": keys,
        "schemes": schemes,
        "engines": engines,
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


def compare(page, what, documented, real):
    """Names that only one side has."""
    return ([f"{page}: {what} {name} is in the code but not documented" for name in sorted(real - documented)]
            + [f"{page}: {what} {name} is documented but not in the code" for name in sorted(documented - real)])


def check_config_page(page_text, truth):
    """The first column of every `| Key |` table is exactly the config schema."""
    documented = set()
    in_table = False
    for line in page_text.splitlines():
        if re.match(r"\|\s*Key\s*\|", line):
            in_table = True
        elif not line.startswith("|"):
            in_table = False
        elif in_table:
            documented |= set(re.findall(r"`([^`]+)`", line.split("|")[1]))
    return compare(CONFIG_PAGE, "config key", documented, truth["keys"])


def check_cli_page(page_text, truth):
    """Every flag of the three programs is on the page, and no other."""
    documented = set(re.findall(r"(?<![\w-])--([a-z][a-z0-9-]*)", page_text))
    real = set().union(*truth["flags"].values()) - truth["hidden_flags"]
    return compare(CLI_PAGE, "flag", {f"--{n}" for n in documented}, {f"--{n}" for n in real})


def check_url_page(page_text, truth):
    documented = set(re.findall(r"(?<![\w+-])([a-z][a-z0-9+-]*)://", page_text))
    return compare(URL_PAGE, "URL scheme", {f"{n}://" for n in documented}, {f"{n}://" for n in truth["schemes"]})


def engine_problems(engines_text, pages, truth):
    """`pages` maps an engine page's slug (`user-guide/redis`) to its text."""
    problems = []
    rows = [row for line in engines_text.splitlines()
            for row in re.findall(r"^\| \[[^\]]+\]\(%s/([^)#]+?)/\)" % BASE, line)]
    for slug in rows:
        headings = [h for h in re.findall(r"^## (.+?)\s*$", without_fences(pages.get(slug, "")), re.M)
                    if h in ENGINE_HEADINGS]
        if headings != ENGINE_HEADINGS:
            problems.append(f"{PAGES}/{slug}.md: an engine page needs these headings, in this order: "
                            f"{', '.join(ENGINE_HEADINGS)} (found: {', '.join(headings) or 'none'})")
    for engine, schemes in sorted(truth["engines"].items()):
        if not any(f"{scheme}://" in pages.get(slug, "") for slug in rows for scheme in schemes):
            problems.append(f"{ENGINES_PAGE}: no row leads to a page about {engine} ({', '.join(sorted(schemes))})")
    return problems


def without_fences(text):
    """The text with the lines of code blocks emptied, so line numbers stay."""
    out, fence = [], False
    for line in text.splitlines():
        if line.strip().startswith("```"):
            fence = not fence
            out.append("")
        else:
            out.append("" if fence else line)
    return "\n".join(out)


def anchors(text):
    """The fragments of a page: what github-slugger makes of its headings."""
    found, seen = {"_top"}, {}
    for heading in re.findall(r"^#{1,6}\s+(.+?)\s*#*$", without_fences(text), re.M):
        heading = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading)
        heading = re.sub(r"[`*]", "", heading)
        slug = re.sub(r"[^\w\- ]", "", heading.lower()).replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        found.add(f"{slug}-{count}" if count else slug)
    return found | set(re.findall(r'\bid="([^"]+)"', text))


def load_site(root="."):
    """Pages (path -> fragments), redirects, public files and the sidebar."""
    pages = {}
    base = f"{root}/{PAGES}/"
    for path in glob.glob(f"{base}**/*.md*", recursive=True):
        slug = re.sub(r"(^|/)index$", "", re.sub(r"\.mdx?$", "", path[len(base):]))
        pages[slug] = anchors(read(path))
    config = read(f"{root}/{ASTRO_CONFIG}")
    block = re.search(r"redirects: \{(.*?)\n  \}", config, re.S)
    redirects = dict(re.findall(r"'([^']+)':\s*'([^']+)'", block.group(1))) if block else {}
    public = {path[len(f"{root}/docs/public/"):] for path in glob.glob(f"{root}/docs/public/**/*", recursive=True)}
    return {"pages": pages, "public": public, "sidebar": set(re.findall(r"slug: '([^']+)'", config)),
            "redirects": {old.strip("/"): target for old, target in redirects.items()}}


def link_problem(target, site, via_redirect=False):
    """Why `target` (`/dbcrust/a/b/#c`) leads nowhere, or None."""
    path, _, fragment = target.partition("#")
    if path != BASE and not path.startswith(f"{BASE}/"):
        return f"the link {target} does not start with {BASE}/"
    slug = path[len(BASE):].strip("/")
    if slug in site["public"] and not path.endswith("/"):
        return None
    if slug in site["pages"]:
        if fragment and fragment not in site["pages"][slug]:
            return f"the link {target} names a heading that does not exist"
        return None
    if slug in site["redirects"] and not via_redirect:
        return f"the link {target} goes to a page that moved to {site['redirects'][slug]}"
    return f"the link {target} leads nowhere"


def check_links(path, text, site):
    """Internal links of one file: `/dbcrust/…` and the published address; `#…` in a docs page."""
    problems = []
    own = None
    if path.startswith(PAGES + "/"):
        own = re.sub(r"(^|/)index$", "", re.sub(r"\.mdx?$", "", path[len(PAGES) + 1:]))
    # fences are kept out of relative links only: an address in an example must work too
    for number, (line, prose) in enumerate(zip(text.splitlines(), without_fences(text).splitlines()), 1):
        targets = [m.rstrip(".,;:") for m in
                   re.findall(re.escape(SITE) + r"(%s(?:/[^\s)\]>\"'`|]*)?)" % BASE, line)]
        targets += re.findall(r"""(?:\]\(|href=["']|src=["']|link: )(/[^\s)"']*)""", prose)
        for target in targets:
            problem = link_problem(target, site)
            if problem:
                problems.append(f"{path}:{number}: {problem}")
        if own is not None:
            for fragment in re.findall(r"\]\(#([^)\s]+)\)", prose):
                if fragment not in site["pages"].get(own, set()):
                    problems.append(f"{path}:{number}: the link #{fragment} names a heading that does not exist")
    return problems


def check_site(site):
    """Redirects lead to a page and hide none; every page is in the sidebar, and no other."""
    problems = []
    for old, target in sorted(site["redirects"].items()):
        if old in site["pages"]:
            problems.append(f"{ASTRO_CONFIG}: the redirect from /{old} hides a page that exists")
        problem = link_problem(target, site, via_redirect=True)
        if problem:
            problems.append(f"{ASTRO_CONFIG}: redirect /{old}: {problem}")
    listed = site["sidebar"] | {""}  # the home page is a `link`
    problems += [f"{ASTRO_CONFIG}: the page {slug} is not in the sidebar" for slug in sorted(set(site["pages"]) - listed)]
    problems += [f"{ASTRO_CONFIG}: the sidebar names {slug}, which does not exist" for slug in sorted(listed - set(site["pages"]))]
    return problems


def main():
    truth = load_truth()
    site = load_site()
    files = sorted({f for pattern in DOCS for f in glob.glob(pattern, recursive=True)})
    problems = []
    for path in files:
        text = read(path)
        problems += check_text(path, text, truth)
        problems += check_links(path, text, site)
    problems += missing_commands(read(COMMAND_PAGE), truth)
    problems += check_config_page(read(CONFIG_PAGE), truth)
    problems += check_cli_page(read(CLI_PAGE), truth)
    problems += check_url_page(read(URL_PAGE), truth)
    pages = {slug: read(f"{PAGES}/{slug}.md") for slug in site["pages"] if slug.startswith("user-guide/")}
    problems += engine_problems(read(ENGINES_PAGE), pages, truth)
    problems += check_site(site)
    for problem in problems:
        print(problem)
    print(f"{len(problems)} problem(s) in {len(files)} files", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
