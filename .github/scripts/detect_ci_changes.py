#!/usr/bin/env python3
"""Determine which CI jobs must run for a commit or pull request.

Uses `git diff --name-only` against `--base` with no third-party actions.
Fails closed: an unknown path, an unreadable base, or a change to `ci.yml` or
this script runs every job.
"""

import argparse
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]

ALL_JOBS = (
    "rust",
    "compat",
    "gui",
    "gui_windows",
    "macos",
    "aws",
    "features",
    "docs",
)

MAIN_ALWAYS_JOBS = (
    "rust",
    "compat",
    "gui",
    "gui_windows",
    "macos",
    "aws",
    "docs",
)

# Changes to these files can change how CI runs or decides what to run.
RUN_ALL_PATHS = frozenset(
    {
        ".github/workflows/ci.yml",
        ".github/scripts/detect_ci_changes.py",
        ".github/scripts/test_detect_ci_changes.py",
    }
)

AWS_CRATE_PREFIXES = (
    "crates/aws/",
    "crates/driver-s3/",
    "crates/driver-dynamodb/",
    "crates/driver-cloudwatch/",
)

# What the AWS drivers use of the core crate: they are not default members, so
# no other job would notice a break.
AWS_CORE_PATHS = frozenset(
    {
        "crates/core/src/cloudwatch_command.rs",
        "crates/core/src/database.rs",
        "crates/core/src/dynamodb_command.rs",
        "crates/core/src/s3_command.rs",
    }
)

MACOS_CRATE_PREFIXES = (
    "crates/secrets/",
    "crates/broker/",
)

MACOS_GUI_EXACT = frozenset(
    {
        "gui/src/menubar.rs",
        "gui/src/lifecycle.rs",
        "gui/src/main.rs",
        "gui/src/lib.rs",
        "gui/core/src/env.rs",
    }
)

# Markdown documentation inside gui/ that is not embedded in any crate.
GUI_DOC_PATHS = frozenset(
    {
        "gui/ARCHITECTURE.md",
        "gui/bundle/linux/README.md",
        "gui/bundle/macos/README.md",
        "gui/bundle/windows/README.md",
    }
)

FEATURE_SCRIPT_PATHS = frozenset(
    {
        ".github/scripts/check_features.sh",
        ".github/scripts/test_check_features.py",
    }
)

# Known files whose checks live in `guard` or in their own standalone workflows.
GUARD_ONLY_EXACT = frozenset(
    {
        "README.md",
        "CLAUDE.md",
        "AGENTS.md",
        "CONTRIBUTING.md",
        "CHANGELOG.md",
        "SECURITY.md",
        "LICENSE",
        "conftest.py",
        "pyproject.toml",
        "uv.lock",
        "mise.toml",
        "hk.pkl",
        ".cz.toml",
        ".gitignore",
        ".gitattributes",
        ".cargo/audit.toml",
        ".github/artifact-size-budgets.toml",
        ".github/dependabot.yml",
        ".github/scripts/check_artifact_sizes.py",
        ".github/scripts/test_check_artifact_sizes.py",
        ".github/scripts/check_cargo_cooldown.py",
        ".github/scripts/test_check_cargo_cooldown.py",
        ".github/scripts/check_docs_drift.py",
        ".github/scripts/test_check_docs_drift.py",
        ".github/workflows/build-binaries.yml",
        ".github/workflows/desktop-app.yml",
        ".github/workflows/docs.yml",
        ".github/workflows/duckdb.yml",
        ".github/workflows/macos-app.yml",
        ".github/workflows/nightly.yml",
        ".github/workflows/release.yml",
    }
)

GUARD_ONLY_PREFIXES = (
    "python/",
    "assets/",
    "plans/",
    "bin/",
    ".claude/",
    ".pi/",
    ".github/ISSUE_TEMPLATE/",
)


def all_true() -> dict[str, bool]:
    return {job: True for job in ALL_JOBS}


def all_false() -> dict[str, bool]:
    return {job: False for job in ALL_JOBS}


def is_macos_gui_path(path: str) -> bool:
    if path in MACOS_GUI_EXACT:
        return True
    if path.startswith("gui/bundle/macos/"):
        return True
    if path.startswith("gui/src/tray/") or path.startswith("gui/src/tray"):
        # Covers gui/src/tray.rs, gui/src/tray*.rs, and gui/src/tray/**.
        rest = path[len("gui/src/") :]
        return rest.startswith("tray/") or (
            rest.startswith("tray") and "/" not in rest and rest.endswith(".rs")
        )
    return False


def git_bytes(*args: str, root: Path = ROOT) -> bytes:
    return subprocess.check_output(["git", *args], cwd=root)


def changed_files(base: str, root: Path = ROOT) -> list[str]:
    if not base or base == "0" * 40:
        raise ValueError("missing or zero git base SHA")
    raw = git_bytes(
        "-c",
        "core.quotepath=false",
        "diff",
        "--name-only",
        # A rename names both paths, so moving a file out of a crate counts
        "--no-renames",
        "-z",
        "--end-of-options",
        base,
        "HEAD",
        root=root,
    )
    if not raw:
        return []
    return [entry.decode("utf-8", errors="surrogateescape") for entry in raw.split(b"\0") if entry]


def root_features_table_changed(base: str, root: Path = ROOT) -> bool:
    """Return True if `[features]` in root Cargo.toml changed (fail closed)."""
    try:
        before_raw = git_bytes("show", "--end-of-options", f"{base}:Cargo.toml", root=root)
        before = tomllib.loads(before_raw.decode("utf-8")).get("features")
        after = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8")).get("features")
        return before != after
    except (OSError, subprocess.CalledProcessError, UnicodeDecodeError, tomllib.TOMLDecodeError):
        return True


def classify_paths(paths: list[str], features_table_changed: bool) -> dict[str, bool]:
    result = all_false()

    for path in paths:
        if path in RUN_ALL_PATHS:
            return all_true()

        if path == "Cargo.toml":
            for job in ("rust", "compat", "gui", "gui_windows", "aws"):
                result[job] = True
            if features_table_changed:
                result["features"] = True
            continue

        if path == "Cargo.lock":
            for job in ("rust", "compat", "gui", "gui_windows", "aws"):
                result[job] = True
            continue

        if path in ("gui/Cargo.toml", "gui/Cargo.lock"):
            result["gui"] = True
            result["gui_windows"] = True
            continue

        if path.startswith("src/"):
            result["rust"] = True
            result["compat"] = True
            continue

        if path.startswith("skills/"):
            # `src/cli.rs` embeds skills/dbcrust/SKILL.md in a unit test.
            result["rust"] = True
            continue

        if path.startswith("third_party/"):
            for job in ("rust", "compat", "gui", "gui_windows"):
                result[job] = True
            continue

        if path.startswith("crates/"):
            for job in ("rust", "compat", "gui", "gui_windows"):
                result[job] = True
            if path.startswith(MACOS_CRATE_PREFIXES):
                result["macos"] = True
            if (
                path.startswith(AWS_CRATE_PREFIXES)
                or path in AWS_CORE_PATHS
                or path.endswith("/Cargo.toml")
            ):
                result["aws"] = True
            if path.startswith("crates/drivers/"):
                result["features"] = True
            continue

        if path.startswith("gui/"):
            if path in GUI_DOC_PATHS:
                continue
            result["gui"] = True
            result["gui_windows"] = True
            if is_macos_gui_path(path):
                result["macos"] = True
            continue

        if path.startswith("docs/"):
            result["docs"] = True
            continue

        if path in FEATURE_SCRIPT_PATHS:
            result["features"] = True
            continue

        if path in GUARD_ONLY_EXACT or path.startswith(GUARD_ONLY_PREFIXES):
            continue

        # Unknown path: fail closed and run everything.
        return all_true()

    return result


def decide(event: str, base: str, full: bool, root: Path = ROOT) -> dict[str, bool]:
    if full:
        return all_true()

    if event not in ("pull_request", "push"):
        return all_true()

    try:
        paths = changed_files(base, root=root)
        features_changed = (
            root_features_table_changed(base, root=root) if "Cargo.toml" in paths else False
        )
        selected = classify_paths(paths, features_table_changed=features_changed)
    except (OSError, subprocess.CalledProcessError, ValueError):
        return all_true()

    if event == "push":
        for job in MAIN_ALWAYS_JOBS:
            selected[job] = True

    return selected


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event", required=True, help="GitHub Actions event name")
    parser.add_argument("--base", default="", help="Git base ref or SHA")
    parser.add_argument(
        "--full",
        action="store_true",
        help="Force all jobs to run (e.g. nightly or full-ci label)",
    )
    parser.add_argument(
        "--github-output",
        default="",
        help="Optional path to GITHUB_OUTPUT file",
    )
    args = parser.parse_args()

    selected = decide(event=args.event, base=args.base, full=args.full)
    lines = [f"{job}={'true' if selected[job] else 'false'}" for job in ALL_JOBS]

    for line in lines:
        print(line)

    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as handle:
            for line in lines:
                handle.write(f"{line}\n")

    return 0


if __name__ == "__main__":
    sys.exit(main())
