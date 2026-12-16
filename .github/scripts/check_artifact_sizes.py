#!/usr/bin/env python3
"""Check release artifact sizes against a single budget file and write a summary.

Prints a Markdown table to stdout (and appends it to `$GITHUB_STEP_SUMMARY`
when set). Fails with exit code 1 if any artifact exceeds a non-zero budget,
except in a GitHub run that is not for a pull request: a release must not stop
half-way because a file grew, so there it is a warning. Emits a GitHub Actions warning with a suggested +10% budget for artifacts whose
budget is 0 or not yet configured.
"""

import argparse
import fnmatch
import math
import os
from pathlib import Path
import re
import sys
from typing import Dict, List, Optional, Tuple

try:
    import tomllib  # type: ignore[import-not-found]
except ModuleNotFoundError:  # Python < 3.11 (e.g. manylinux / system macOS python3)
    tomllib = None

DEFAULT_BUDGET_PATH = Path(__file__).resolve().parents[1] / "artifact-size-budgets.toml"

_ENTRY_RE = re.compile(r'^\s*"([^"]+)"\s*=\s*([0-9_]+)\s*$')


def _parse_simple_toml(text: str) -> Dict[str, int]:
    """Minimal parser for `[artifacts]` `"pattern" = integer` entries on Python <3.11."""
    budgets: Dict[str, int] = {}
    in_artifacts = False
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            in_artifacts = line[1:-1].strip() == "artifacts"
            continue
        if not in_artifacts:
            continue
        match = _ENTRY_RE.match(line)
        if not match:
            raise ValueError(f"unsupported TOML line {lineno}: {raw_line!r}")
        budgets[match.group(1)] = int(match.group(2).replace("_", ""))
    return budgets


def load_budgets(path: Path) -> Dict[str, int]:
    text = path.read_text(encoding="utf-8")
    if tomllib is not None:
        data = tomllib.loads(text)
        raw = data.get("artifacts", {})
        if not isinstance(raw, dict):
            raise ValueError("[artifacts] must be a table")
        budgets: Dict[str, int] = {}
        for key, value in raw.items():
            if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                raise ValueError(f"budget for {key!r} must be a non-negative integer")
            budgets[str(key)] = value
        return budgets
    return _parse_simple_toml(text)


def match_budget(filename: str, budgets: Dict[str, int]) -> Tuple[Optional[str], int]:
    """Return `(matched_pattern, budget_bytes)` for `filename` (exact match wins)."""
    if filename in budgets:
        return filename, budgets[filename]

    matches: List[Tuple[int, int, str, int]] = []
    for pattern, limit in budgets.items():
        if fnmatch.fnmatchcase(filename, pattern):
            # Prefer patterns with more literal (non-wildcard) characters, then longer patterns.
            literal_len = sum(1 for ch in pattern if ch not in "*?[]")
            matches.append((literal_len, len(pattern), pattern, limit))
    if not matches:
        return None, 0
    matches.sort(reverse=True)
    _, _, pattern, limit = matches[0]
    return pattern, limit


def format_mib(size_bytes: int) -> str:
    return f"{size_bytes / (1024 * 1024):.2f} MiB"


def suggested_budget(size_bytes: int) -> int:
    return math.ceil(size_bytes * 1.10)


def collect_files(inputs: List[str]) -> List[Path]:
    files: List[Path] = []
    for raw in inputs:
        path = Path(raw)
        if not path.exists():
            raise FileNotFoundError(f"artifact not found: {raw}")
        if path.is_dir():
            for child in sorted(path.iterdir()):
                if child.is_file() and not child.name.endswith(".sha256"):
                    files.append(child)
        else:
            files.append(path)
    return files


def check_artifacts(
    files: List[Path],
    budgets: Dict[str, int],
    *,
    title: str = "Artifact sizes",
) -> Tuple[int, str, List[str], List[str]]:
    """Evaluate `files` against `budgets`.

    Returns `(exit_code, markdown_summary, warnings, errors)`.
    """
    if not files:
        return 1, "", [], ["no artifact files provided"]

    rows: List[str] = [
        f"### {title}",
        "",
        "| Artifact | Size | Budget | Usage | Status |",
        "|---|---:|---:|---:|---|",
    ]
    warnings: List[str] = []
    errors: List[str] = []

    for path in files:
        size = path.stat().st_size
        _, limit = match_budget(path.name, budgets)
        size_cell = f"{format_mib(size)} ({size:,} B)"
        if limit <= 0:
            suggestion = suggested_budget(size)
            rows.append(f"| `{path.name}` | {size_cell} | — | — | WARN (no budget) |")
            warnings.append(
                f"No size budget set for {path.name} ({size} B / {format_mib(size)}); "
                f"suggested +10% budget: {suggestion}"
            )
        elif size > limit:
            pct = (size / limit) * 100.0
            over = size - limit
            budget_cell = f"{format_mib(limit)} ({limit:,} B)"
            rows.append(f"| `{path.name}` | {size_cell} | {budget_cell} | {pct:.1f}% | OVER BUDGET |")
            errors.append(
                f"{path.name} is {size} B ({format_mib(size)}), exceeding budget "
                f"{limit} B ({format_mib(limit)}) by {over} B"
            )
        else:
            pct = (size / limit) * 100.0
            budget_cell = f"{format_mib(limit)} ({limit:,} B)"
            rows.append(f"| `{path.name}` | {size_cell} | {budget_cell} | {pct:.1f}% | OK |")

    markdown = "\n".join(rows) + "\n"
    return (1 if errors else 0), markdown, warnings, errors


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--budget",
        type=Path,
        default=DEFAULT_BUDGET_PATH,
        help="Path to the TOML artifact size budget file",
    )
    parser.add_argument(
        "--summary",
        default=os.environ.get("GITHUB_STEP_SUMMARY", ""),
        help="Optional path to append the Markdown summary (default: $GITHUB_STEP_SUMMARY)",
    )
    parser.add_argument(
        "--title",
        default="Artifact sizes",
        help="Heading for the Markdown summary table",
    )
    parser.add_argument(
        "paths",
        nargs="+",
        help="Artifact files or directories to measure",
    )
    args = parser.parse_args(argv)

    try:
        budgets = load_budgets(args.budget)
        files = collect_files(args.paths)
    except (OSError, ValueError) as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1

    code, markdown, warnings, errors = check_artifacts(files, budgets, title=args.title)

    if markdown:
        print(markdown, end="")
        if args.summary:
            with open(args.summary, "a", encoding="utf-8") as handle:
                handle.write(markdown + "\n")

    # A tag or a push to main is too late to argue about size
    if errors and files and os.environ.get("GITHUB_EVENT_NAME", "pull_request") != "pull_request":
        warnings, errors, code = warnings + errors, [], 0

    for warning in warnings:
        print(f"::warning::{warning}", file=sys.stderr)
    for error in errors:
        print(f"::error::{error}", file=sys.stderr)

    return code


if __name__ == "__main__":
    sys.exit(main())
