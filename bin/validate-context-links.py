#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "markdown-it-py==4.3.0",
#     "mdit-py-plugins==0.7.0",
# ]
# ///
"""Validate the rumdl Markdown gaps: AGENTS.md budget, *.project.md links, cross-file anchors, and downstream link boundaries."""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path, PurePosixPath

from markdown_it import MarkdownIt
from mdit_py_plugins.footnote import footnote_plugin
from mdit_py_plugins.front_matter import front_matter_plugin

MAX_AGENTS_LINES = 199
MAX_AGENTS_BYTES = 24_000

RELEASE_GITIGNORE_START = "# --- harness:release:start ---"
RELEASE_GITIGNORE_END = "# --- harness:release:end ---"

# Keep aligned with RELEASE_EXCLUDED_PATHS in bin/harness.py (shared scripts
# remain standalone in unhydrated release-mode checkouts without bin/harness.py).
RELEASE_EXCLUDED_PATHS = (
    "AGENTS.md",
    "AGENTS.template.md",
    "CLAUDE.md",
    "README.template.md",
    "templates/",
    "agent-context/harness/",
    "decisions/harness/",
    "docs/harness/",
    ".agents/",
    ".claude/",
    ".mcp.json",
    ".vibe/",
    "hooks/",
    ".github/ISSUE_TEMPLATE/agent_proposal.md",
    ".github/PULL_REQUEST_TEMPLATE/agent.md",
    ".github/labels.json",
    "bin/harness.py",
    "bin/prune-worktrees.py",
    "bin/sync-labels",
    "bin/validate-firewall-groups.py",
    "bin/wait-pr-checks",
    ".harness.json",
)

# Keep aligned with HARNESS_OWNED_DIRS, HARNESS_OWNED_FILES, and PROJECT_SEED_FILES
# in bin/harness.py for standalone release-mode validation.
HARNESS_OWNED_DIRS = (
    "decisions/harness",
    "agent-context/harness",
    "docs/harness",
    "hooks",
    "bin",
    "templates",
    ".config/mise",
)

HARNESS_OWNED_FILES = (
    "AGENTS.template.md",
    "README.template.md",
    "CLAUDE.md",
    ".agents/hooks.json",
    ".agents/plugins/context7/mcp_config.json",
    ".agents/plugins/context7/plugin.json",
    ".claude/settings.json",
    ".vibe/config.toml",
    ".vibe/hooks.toml",
    ".vibe/agents/fast.toml",
    ".vibe/agents/mid.toml",
    ".vibe/agents/flagship.toml",
    ".commitlintrc.json",
    ".editorconfig",
    ".gitattributes",
    ".github/ISSUE_TEMPLATE/agent_proposal.md",
    ".github/ISSUE_TEMPLATE/bug_report.md",
    ".github/ISSUE_TEMPLATE/config.yml",
    ".github/ISSUE_TEMPLATE/decision.md",
    ".github/ISSUE_TEMPLATE/feature_request.md",
    ".github/PULL_REQUEST_TEMPLATE/agent.md",
    ".github/PULL_REQUEST_TEMPLATE/pull_request_template.md",
    ".github/labels.json",
    ".github/workflows/ci.yml",
    ".github/workflows/release-please.yml",
    ".gitignore",
    ".lefthookrc",
    ".mcp.json",
    ".prettierignore",
    ".prettierrc.json",
    ".rumdl.toml",
    "lefthook.yml",
    "renovate.json",
    "trivy.yaml",
)

PROJECT_SEED_FILES = (".trivyignore.yaml",)

# Project-owned files scaffolded or rendered during `bin/harness.py init`
# (see RENDER_TARGETS, HARNESS_META_FILE, and prepare_downstream_project_files).
DOWNSTREAM_SCAFFOLD_FILES = (
    ".harness.json",
    ".release-please-manifest.json",
    "AGENTS.md",
    "README.md",
    "agent-context/AGENTS.project.md",
    "agent-context/README.project.md",
    "agent-context/memory/MEMORY.md",
    "decisions/README.md",
    "release-please-config.json",
)

_HARNESS_OWNED_DIR_SET = frozenset(d.rstrip("/") for d in HARNESS_OWNED_DIRS)
_HARNESS_OWNED_DIR_PREFIXES = tuple(f"{d.rstrip('/')}/" for d in HARNESS_OWNED_DIRS)
_HARNESS_OWNED_FILE_SET = frozenset(HARNESS_OWNED_FILES)

_DOWNSTREAM_EXACT_FILES = frozenset(
    (*HARNESS_OWNED_FILES, *PROJECT_SEED_FILES, *DOWNSTREAM_SCAFFOLD_FILES)
)
_DOWNSTREAM_ANCESTOR_DIRS = frozenset(
    parent.as_posix()
    for p in (
        *HARNESS_OWNED_DIRS,
        *HARNESS_OWNED_FILES,
        *PROJECT_SEED_FILES,
        *DOWNSTREAM_SCAFFOLD_FILES,
    )
    for parent in PurePosixPath(p.rstrip("/")).parents
)

SKIPPED_ROOT_DIRS = frozenset({"templates"})
SKIPPED_FILES = frozenset({"CHANGELOG.md"})
MARKDOWN_SUFFIXES = frozenset({".md", ".markdown"})

SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
LINE_FRAGMENT_RE = re.compile(r"^L\d+(?:-L\d+)?$")

_MD_PARSER = (
    MarkdownIt("commonmark", {"inline_definitions": True})
    .enable(["table", "strikethrough"])
    .use(front_matter_plugin)
    .use(footnote_plugin)
)


def display_path(path: Path, base: Path) -> str:
    """Return a clean relative POSIX path when inside `base`, else the raw path."""
    try:
        return path.resolve().relative_to(base.resolve()).as_posix()
    except ValueError:
        return path.as_posix()


def gfm_slug(heading_text: str) -> str:
    """Convert plain heading text into a GitHub-Flavored Markdown anchor slug."""
    chars: list[str] = []
    for ch in heading_text.lower():
        if ch == " ":
            chars.append("-")
        elif ch in ("-", "_") or ch.isalnum():
            chars.append(ch)
    return "".join(chars)


def extract_heading_slugs(text: str) -> set[str]:
    """Extract deduplicated GFM anchor slugs from headings outside fences/comments."""
    tokens = _MD_PARSER.parse(text)
    counts: dict[str, int] = {}
    slugs: set[str] = set()

    for idx, tok in enumerate(tokens):
        if tok.type != "heading_open":
            continue
        inline = tokens[idx + 1]
        parts: list[str] = []
        for child in inline.children or ():
            if child.type in ("text", "code_inline", "image"):
                parts.append(child.content)
            elif child.type in ("softbreak", "hardbreak"):
                parts.append(" ")
        heading_body = "".join(parts)
        if not heading_body.strip():
            continue

        base = gfm_slug(heading_body)
        if not base:
            continue
        seen_count = counts.get(base, 0)
        slug = base if seen_count == 0 else f"{base}-{seen_count}"
        counts[base] = seen_count + 1
        slugs.add(slug)

    return slugs


def extract_markdown_links(text: str) -> list[tuple[int, str]]:
    """Return `(lineno, destination)` pairs outside code fences, code spans, and comments."""
    tokens = _MD_PARSER.parse(text)
    found: list[tuple[int, str]] = []

    for tok in tokens:
        if tok.type == "definition":
            lineno = (tok.map[0] + 1) if tok.map else 1
            found.append((lineno, str(tok.meta["url"])))
        elif tok.type == "inline" and tok.children:
            lineno = (tok.map[0] + 1) if tok.map else 1
            for child in tok.children:
                if child.type == "link_open":
                    found.append((lineno, str(child.attrs.get("href", ""))))
                elif child.type == "image":
                    found.append((lineno, str(child.attrs.get("src", ""))))
                elif child.type in ("softbreak", "hardbreak"):
                    lineno += 1
                elif child.type in ("text", "code_inline", "html_inline"):
                    lineno += child.content.count("\n")

    return found


def has_release_gitignore_block(repo_root: Path) -> bool:
    """Return True if `.gitignore` under `repo_root` marks release mode."""
    gitignore_path = repo_root / ".gitignore"
    if not gitignore_path.is_file():
        return False
    try:
        text = gitignore_path.read_text(encoding="utf-8")
    except OSError:
        return False
    return RELEASE_GITIGNORE_START in text and RELEASE_GITIGNORE_END in text


def matching_release_exclusion(rel_path: str) -> str | None:
    """Return the matching `RELEASE_EXCLUDED_PATHS` entry for `rel_path`, if any."""
    normalized = rel_path.lstrip("/")
    for excluded in RELEASE_EXCLUDED_PATHS:
        if excluded.endswith("/"):
            if normalized == excluded.rstrip("/") or normalized.startswith(excluded):
                return excluded
        elif normalized == excluded:
            return excluded
    return None


def is_unhydrated_release_target(
    repo_root: Path, rel_path: str, release_mode: bool
) -> bool:
    """Return True when `rel_path` belongs to an unhydrated release-mode exclusion."""
    if not release_mode:
        return False
    excluded = matching_release_exclusion(rel_path)
    if excluded is None:
        return False
    return not (repo_root / excluded.rstrip("/")).exists()


def is_skipped_source(rel_path: str) -> bool:
    """Return True for template/generated Markdown files exempt from link checks."""
    parts = Path(rel_path).parts
    if ".git" in parts or (parts and parts[0] in SKIPPED_ROOT_DIRS):
        return True
    return rel_path in SKIPPED_FILES


def is_harness_owned_path(rel_path: str) -> bool:
    """Return True when `rel_path` is synced downstream by `bin/harness.py`."""
    if rel_path.startswith("/"):
        return False
    normalized = rel_path.rstrip("/")
    return (
        normalized in _HARNESS_OWNED_FILE_SET
        or normalized in _HARNESS_OWNED_DIR_SET
        or normalized.startswith(_HARNESS_OWNED_DIR_PREFIXES)
    )


def is_downstream_target(rel_path: str) -> bool:
    """Return True when `rel_path` is synced or scaffolded in downstream repos."""
    if rel_path.startswith("/"):
        return False
    normalized = rel_path.rstrip("/") or "."
    return (
        normalized in _DOWNSTREAM_EXACT_FILES
        or normalized in _HARNESS_OWNED_DIR_SET
        or normalized.startswith(_HARNESS_OWNED_DIR_PREFIXES)
        or normalized in _DOWNSTREAM_ANCESTOR_DIRS
    )


def _is_ignored_destination(dest: str) -> bool:
    """Return True for external URLs, empty targets, or template placeholders."""
    stripped = dest.strip()
    unquoted = urllib.parse.unquote(stripped)
    if not stripped or "{{" in unquoted or "}}" in unquoted:
        return True
    if stripped.startswith("//"):
        return True
    return bool(SCHEME_RE.match(stripped))


def _is_project_fragment(rel_source: str, source_file: Path) -> bool:
    """Return True for `agent-context/*.project.md` fragments authored root-relative."""
    return Path(rel_source).parts == ("agent-context", source_file.name) and (
        source_file.name.endswith(".project.md")
    )


def _resolve_target_path(
    source_file: Path, rel_source: str, raw_path: str, repo_root: Path
) -> Path | None:
    """Resolve `raw_path` relative to `source_file` (or `repo_root` for `*.project.md`)."""
    decoded = urllib.parse.unquote(raw_path)
    resolved_root = repo_root.resolve()
    if decoded.startswith("/") or _is_project_fragment(rel_source, source_file):
        candidate = resolved_root / decoded.lstrip("/")
    else:
        candidate = source_file.resolve().parent / decoded

    norm_repo = os.path.normpath(str(resolved_root))
    norm_target = os.path.normpath(os.path.abspath(str(candidate)))
    try:
        common = os.path.commonpath([norm_repo, norm_target])
    except ValueError:
        return None
    if common != norm_repo:
        return None
    return Path(norm_target)


def validate_file_links(
    source_file: Path,
    repo_root: Path,
    release_mode: bool,
    heading_cache: dict[Path, set[str]],
    errors: list[str],
) -> None:
    """Validate `*.project.md` root-relative links and cross-file `#heading` anchors."""
    rel_source = display_path(source_file, repo_root)
    if is_skipped_source(rel_source):
        return

    try:
        text = source_file.read_text(encoding="utf-8")
    except UnicodeDecodeError as exc:
        errors.append(f"{rel_source}: file is not valid UTF-8 ({exc})")
        return

    project_fragment = _is_project_fragment(rel_source, source_file)
    harness_owned = is_harness_owned_path(rel_source)

    for lineno, raw_dest in extract_markdown_links(text):
        dest = raw_dest.strip()
        if _is_ignored_destination(dest):
            continue

        path_and_query, _, fragment = dest.partition("#")
        path_part, _, _ = path_and_query.partition("?")

        # Same-file `#heading` anchors are validated by `rumdl` (MD051) everywhere,
        # and fragmentless relative links in non-harness files are validated by `rumdl` (MD057).
        if not path_part:
            continue
        if not project_fragment and not harness_owned and not fragment:
            continue

        target_path = _resolve_target_path(
            source_file, rel_source, path_part, repo_root
        )
        if target_path is None:
            errors.append(
                f"{rel_source}:{lineno}: relative link '{dest}' escapes repository root; "
                "use a repository-relative path or full https:// URL"
            )
            continue

        rel_target = display_path(target_path, repo_root)
        if harness_owned and not is_downstream_target(rel_target):
            errors.append(
                f"{rel_source}:{lineno}: harness-owned file links to upstream-only path "
                f"'{rel_target}' (not synced to downstream repos; use backticks or link "
                "to a harness-owned target)"
            )
            continue

        if not project_fragment and not fragment:
            continue

        if not target_path.exists():
            if not project_fragment:
                # `rumdl` (MD057) owns missing-file reporting on non-fragment files.
                continue
            if is_unhydrated_release_target(repo_root, rel_target, release_mode):
                continue
            errors.append(
                f"{rel_source}:{lineno}: broken relative link '{dest}' "
                f"(target '{rel_target}' does not exist)"
            )
            continue

        if not fragment:
            continue

        if target_path.is_dir():
            errors.append(
                f"{rel_source}:{lineno}: broken anchor '#{fragment}' on directory link '{dest}' "
                "(link directly to a Markdown file when specifying a heading anchor)"
            )
            continue

        if target_path.suffix.lower() not in MARKDOWN_SUFFIXES:
            continue

        if LINE_FRAGMENT_RE.match(fragment):
            continue

        slugs = heading_cache.get(target_path)
        if slugs is None:
            try:
                target_text = target_path.read_text(encoding="utf-8")
            except UnicodeDecodeError as exc:
                errors.append(
                    f"{display_path(target_path, repo_root)}: file is not valid UTF-8 ({exc})"
                )
                continue
            slugs = extract_heading_slugs(target_text)
            heading_cache[target_path] = slugs

        if fragment.lower() not in slugs:
            target_rel = display_path(target_path, repo_root)
            errors.append(
                f"{rel_source}:{lineno}: broken heading anchor '#{fragment}' in '{target_rel}' "
                "(no matching heading found)"
            )


def validate_agents_budget(repo_root: Path, errors: list[str]) -> None:
    """Validate `AGENTS.md` (when present) stays within line and byte startup caps."""
    agents_path = repo_root / "AGENTS.md"
    if not agents_path.is_file():
        return

    raw = agents_path.read_bytes()
    byte_count = len(raw)
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        errors.append(f"AGENTS.md: file is not valid UTF-8 ({exc})")
        return

    line_count = len(text.splitlines())
    if line_count > MAX_AGENTS_LINES:
        errors.append(
            f"AGENTS.md: {line_count} lines exceeds the < 200-line always-on startup budget; "
            "move detailed rules to agent-context/ and re-render via mise run render"
        )
    if byte_count > MAX_AGENTS_BYTES:
        errors.append(
            f"AGENTS.md: {byte_count} bytes exceeds the {MAX_AGENTS_BYTES:,}-byte always-on startup budget; "
            "move detailed rules to agent-context/ and re-render via mise run render"
        )


def discover_markdown_files(repo_root: Path) -> list[Path]:
    """Return tracked and untracked non-ignored Markdown files under `repo_root`."""
    res = subprocess.run(
        [
            "git",
            "-C",
            str(repo_root),
            "-c",
            "core.quotepath=false",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        capture_output=True,
        check=False,
    )
    if res.returncode == 0:
        files: list[Path] = []
        for raw_rel in res.stdout.split(b"\x00"):
            if not raw_rel:
                continue
            rel = raw_rel.decode("utf-8")
            candidate = repo_root / rel
            if candidate.suffix.lower() in MARKDOWN_SUFFIXES and candidate.is_file():
                files.append(candidate.resolve())
        return sorted(set(files))

    return sorted(
        p.resolve()
        for p in repo_root.rglob("*")
        if p.is_file()
        and p.suffix.lower() in MARKDOWN_SUFFIXES
        and ".git" not in p.parts
    )


def resolve_target_files(
    raw_paths: list[str], repo_root: Path, *, explicit_root: bool = False
) -> tuple[list[Path], bool, list[str]]:
    """Resolve CLI paths into `(markdown_files, check_agents_budget, errors)`."""
    if not raw_paths:
        return discover_markdown_files(repo_root), True, []

    errors: list[str] = []
    files: list[Path] = []
    seen: set[Path] = set()
    agents_path = (repo_root / "AGENTS.md").resolve()
    check_budget = False

    def record_md(md_path: Path) -> None:
        nonlocal check_budget
        resolved = md_path.resolve()
        if resolved not in seen:
            seen.add(resolved)
            files.append(resolved)
        if resolved == agents_path:
            check_budget = True

    for raw in raw_paths:
        candidate = Path(raw)
        if not candidate.is_absolute():
            if explicit_root:
                candidate = repo_root / candidate
            else:
                cwd_candidate = Path.cwd() / candidate
                candidate = (
                    cwd_candidate if cwd_candidate.exists() else repo_root / candidate
                )
        if not candidate.exists():
            errors.append(f"{raw}: path does not exist")
            continue
        if candidate.is_dir():
            for md in sorted(candidate.rglob("*")):
                if (
                    md.is_file()
                    and md.suffix.lower() in MARKDOWN_SUFFIXES
                    and ".git" not in md.parts
                ):
                    record_md(md)
        elif candidate.is_file() and candidate.suffix.lower() in MARKDOWN_SUFFIXES:
            record_md(candidate)

    return files, check_budget, errors


def validate_paths(
    raw_paths: list[str], repo_root: Path, *, explicit_root: bool = False
) -> list[str]:
    """Run link/anchor and AGENTS.md budget validation under `repo_root`."""
    files, check_budget, errors = resolve_target_files(
        raw_paths, repo_root, explicit_root=explicit_root
    )
    release_mode = has_release_gitignore_block(repo_root)
    heading_cache: dict[Path, set[str]] = {}

    for path in files:
        validate_file_links(path, repo_root, release_mode, heading_cache, errors)

    if check_budget:
        validate_agents_budget(repo_root, errors)

    return errors


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Validate the rumdl Markdown gaps offline: AGENTS.md always-on startup "
            "budget, agent-context/*.project.md root-relative links, cross-file "
            "#heading anchors, and harness-owned -> upstream-only links."
        )
    )
    parser.add_argument(
        "paths",
        nargs="*",
        help=(
            "Optional Markdown files or directories to validate (defaults to all "
            "non-ignored Markdown files in the repository)."
        ),
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=None,
        help="Repository root directory (defaults to parent of bin/).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    explicit_root = args.root is not None
    repo_root = (
        args.root.resolve()
        if args.root is not None
        else Path(__file__).resolve().parent.parent
    )

    errors = validate_paths(args.paths, repo_root, explicit_root=explicit_root)
    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
