#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Validate Huddle firewall group files (`version: 1`, `kind: "huddle-firewall-group"`).

Checks harness baseline groups in `host/firewall-rules/*.json` (upstream `WJ44/harness`
only) and downstream project groups in `.huddle/firewall-rules/*.json`. Project group
names must be `Project: <owner>/<repo>: <purpose>`, with `<owner>/<repo>` derived from
the `origin` remote (or `--repo`), so groups from different repositories never collide
on one Huddle host (Huddle matches group names case-insensitively).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

HARNESS_GROUPS_DIR = "host/firewall-rules"
PROJECT_GROUPS_DIR = ".huddle/firewall-rules"
PROJECT_GROUP_NAME_PREFIX = "Project:"
PROJECT_GROUP_NAME_RE = re.compile(
    r"^Project: (?P<repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+): (?P<purpose>\S.*)$"
)
_REPO_SEGMENT_RE = re.compile(r"^[A-Za-z0-9_.-]+$")
_URL_SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*://[^/]*")
_SCP_LIKE_RE = re.compile(r"^(?:[^@/]+@)?[^/:]+:")

ENVELOPE_KEYS = {"version", "kind", "group", "rules"}
GROUP_KEYS = {"name", "description", "shared"}
RULE_KEYS = {
    "domain",
    "container_id",
    "status",
    "path_pattern",
    "path_mode",
    "expires_at",
}


def is_project_group(path: Path, root: Path) -> bool:
    """Return True if `path` lives directly in the downstream project groups directory."""
    return path.resolve().parent == (root / PROJECT_GROUPS_DIR).resolve()


def parse_repo_slug(url: str) -> str | None:
    """Return `<owner>/<repo>` from a remote URL, or None if it has no such path."""
    path = url.strip()
    if _URL_SCHEME_RE.match(path):
        path = _URL_SCHEME_RE.sub("", path, count=1)
    elif _SCP_LIKE_RE.match(path):
        path = _SCP_LIKE_RE.sub("", path, count=1)
    segments = [seg for seg in path.rstrip("/").removesuffix(".git").split("/") if seg]
    if len(segments) < 2:
        return None
    owner, repo = segments[-2], segments[-1]
    if not (_REPO_SEGMENT_RE.match(owner) and _REPO_SEGMENT_RE.match(repo)):
        return None
    return f"{owner}/{repo}"


def _redact_url(url: str) -> str:
    """Drop any `user[:password]@` userinfo so credentials never reach output."""
    return re.sub(r"^([A-Za-z][A-Za-z0-9+.-]*://)[^/]*@", r"\1", url)


def resolve_repo_slug(root: Path) -> tuple[str | None, str | None]:
    """Return (`<owner>/<repo>`, None) from the `origin` remote, or (None, reason)."""
    try:
        proc = subprocess.run(
            ["git", "-C", str(root), "remote", "get-url", "origin"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as exc:
        return None, f"cannot run git: {exc}"
    if proc.returncode != 0:
        return None, "no 'origin' remote found"
    url = proc.stdout.strip()
    slug = parse_repo_slug(url)
    if slug is None:
        return (
            None,
            f"cannot derive <owner>/<repo> from origin URL {_redact_url(url)!r}",
        )
    return slug, None


def discover_group_files(root: Path) -> list[Path]:
    """Return all harness and project group files under `root`."""
    files: list[Path] = []
    for rel_dir in (HARNESS_GROUPS_DIR, PROJECT_GROUPS_DIR):
        files.extend(sorted((root / rel_dir).glob("*.json")))
    return files


def load_group(path: Path) -> tuple[object, list[str]]:
    """Parse a group file, returning (data, errors)."""
    try:
        return json.loads(path.read_text(encoding="utf-8")), []
    except (OSError, UnicodeDecodeError) as exc:
        return None, [f"{path}: cannot read file: {exc}"]
    except json.JSONDecodeError as exc:
        return None, [f"{path}: invalid JSON: {exc}"]


def _validate_rule(rule: object, label: str) -> list[str]:
    if not isinstance(rule, dict):
        return [f"{label}: rule must be an object"]
    if set(rule) != RULE_KEYS:
        return [f"{label}: rule keys must be exactly {sorted(RULE_KEYS)}"]

    errors: list[str] = []
    domain = rule["domain"]
    if not isinstance(domain, str) or not domain:
        errors.append(f"{label}: 'domain' must be a non-empty string")
    elif (
        domain != domain.strip().lower()
        or any(ch.isspace() for ch in domain)
        or "://" in domain
        or "/" in domain
    ):
        errors.append(
            f"{label}: 'domain' {domain!r} must be a bare lowercase hostname "
            "(no scheme, path, or whitespace)"
        )
    if rule["container_id"] is not None:
        errors.append(f"{label}: 'container_id' must be null in shared group files")
    if rule["expires_at"] is not None:
        errors.append(f"{label}: 'expires_at' must be null in shared group files")
    if rule["status"] not in {"allow", "deny"}:
        errors.append(f"{label}: 'status' must be 'allow' or 'deny'")
    if type(rule["path_mode"]) is not int or rule["path_mode"] not in {0, 1}:
        errors.append(f"{label}: 'path_mode' must be 0 or 1")
    path_pattern = rule["path_pattern"]
    if path_pattern is not None and (
        not isinstance(path_pattern, str) or not path_pattern.startswith("/")
    ):
        errors.append(f"{label}: 'path_pattern' must be null or start with '/'")
    return errors


def _validate_domain_shapes(path: Path, rules: list[dict]) -> list[str]:
    """Check that each domain uses a clean whole-host or path-mode rule shape."""
    errors: list[str] = []
    by_domain: dict[str, list[dict]] = {}
    seen_domain_paths: set[tuple[str, str | None]] = set()
    for rule in rules:
        key = (rule["domain"], rule["path_pattern"])
        if key in seen_domain_paths:
            errors.append(
                f"{path}: duplicate rule for domain {key[0]!r} "
                f"and path_pattern {key[1]!r}"
            )
        seen_domain_paths.add(key)
        by_domain.setdefault(rule["domain"], []).append(rule)

    for domain, domain_rules in by_domain.items():
        root_denies = whole_host_allows = path_allows = 0
        for r in domain_rules:
            shape = (r["status"], r["path_mode"], r["path_pattern"] is None)
            if shape == ("deny", 1, True):
                root_denies += 1
            elif shape == ("allow", 0, True):
                whole_host_allows += 1
            elif shape == ("allow", 0, False):
                path_allows += 1
            else:
                errors.append(
                    f"{path}: {domain!r} has an unsupported rule shape "
                    "(use a whole-host allow, or a path_mode 1 root deny "
                    "plus path_mode 0 allow path_pattern rules)"
                )
        if root_denies and not path_allows:
            errors.append(
                f"{path}: {domain!r} has a path_mode 1 root deny without "
                "allow path_pattern rules"
            )
        if path_allows and not root_denies:
            errors.append(
                f"{path}: {domain!r} has allow path_pattern rules without a "
                "path_mode 1 root deny"
            )
        if root_denies and whole_host_allows:
            errors.append(
                f"{path}: {domain!r} mixes a path_mode 1 root deny with a "
                "whole-host allow"
            )
    return errors


def _validate_group_name(
    path: Path, name: str, *, project: bool, repo: str | None
) -> list[str]:
    if not project:
        if name.lower().startswith(PROJECT_GROUP_NAME_PREFIX.lower()):
            reason = (
                f"{path}: harness group name {name!r} must not use the reserved "
                f"{PROJECT_GROUP_NAME_PREFIX!r} prefix (reserved for project groups "
                f"in {PROJECT_GROUPS_DIR}/)"
            )
            return [reason]
        return []
    expected = f"Project: {repo or '<owner>/<repo>'}: <purpose>"
    match = PROJECT_GROUP_NAME_RE.match(name)
    if match is None:
        return [f"{path}: project group name {name!r} must match {expected!r}"]
    if repo is not None and match.group("repo").lower() != repo.lower():
        reason = (
            f"{path}: project group name {name!r} must use this repository's "
            f"origin {repo!r} (expected {expected!r})"
        )
        return [reason]
    return []


def validate_group(
    path: Path, data: object, *, project: bool, repo: str | None = None
) -> list[str]:
    """Validate one parsed group file.

    For project groups, `repo` is the expected `<owner>/<repo>`; when None only the
    name format is checked (the caller reports why the repository is unknown).
    """
    if not isinstance(data, dict) or set(data) != ENVELOPE_KEYS:
        return [f"{path}: top-level keys must be exactly {sorted(ENVELOPE_KEYS)}"]

    errors: list[str] = []
    if data["version"] != 1 or type(data["version"]) is not int:
        errors.append(f"{path}: 'version' must be 1")
    if data["kind"] != "huddle-firewall-group":
        errors.append(f"{path}: 'kind' must be 'huddle-firewall-group'")

    group = data["group"]
    if not isinstance(group, dict) or set(group) != GROUP_KEYS:
        errors.append(f"{path}: 'group' keys must be exactly {sorted(GROUP_KEYS)}")
    else:
        name = group["name"]
        if not isinstance(name, str) or not name.strip():
            errors.append(f"{path}: 'group.name' must be a non-empty string")
        else:
            errors.extend(_validate_group_name(path, name, project=project, repo=repo))
        if (
            not isinstance(group["description"], str)
            or not group["description"].strip()
        ):
            errors.append(f"{path}: 'group.description' must be a non-empty string")
        if group["shared"] is not True:
            errors.append(f"{path}: 'group.shared' must be true")

    rules = data["rules"]
    if not isinstance(rules, list) or not rules:
        errors.append(f"{path}: 'rules' must be a non-empty list")
        return errors

    rule_errors: list[str] = []
    for index, rule in enumerate(rules):
        rule_errors.extend(_validate_rule(rule, f"{path}: rules[{index}]"))
    if rule_errors:
        return errors + rule_errors
    return errors + _validate_domain_shapes(path, rules)


def _group_name(data: object) -> str | None:
    if isinstance(data, dict) and isinstance(data.get("group"), dict):
        name = data["group"].get("name")
        if isinstance(name, str):
            return name
    return None


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "files",
        nargs="*",
        type=Path,
        help=(
            f"Group files to validate (default: {HARNESS_GROUPS_DIR}/*.json and "
            f"{PROJECT_GROUPS_DIR}/*.json under --root)"
        ),
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path.cwd(),
        help="Repository root used to discover group files (default: current directory)",
    )
    parser.add_argument(
        "--repo",
        metavar="OWNER/REPO",
        help=(
            "Repository expected in project group names (default: derived from the "
            "'origin' remote of --root)"
        ),
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root: Path = args.root
    discovered = discover_group_files(root)
    targets: list[Path] = list(args.files) or discovered

    errors: list[str] = []
    loaded: dict[Path, object] = {}
    target_keys = {p.resolve() for p in targets}

    repo: str | None = args.repo
    if repo is not None and parse_repo_slug(repo) != repo:
        errors.append(f"--repo {repo!r} must be OWNER/REPO")
        repo = None
    elif repo is None and any(is_project_group(p, root) for p in targets):
        repo, reason = resolve_repo_slug(root)
        if repo is None:
            errors.append(
                f"{root}: cannot derive <owner>/<repo> for project group names "
                f"({reason}); add an origin remote or pass --repo OWNER/REPO"
            )

    for path in [*targets, *(p for p in discovered if p.resolve() not in target_keys)]:
        key = path.resolve()
        if key in loaded:
            continue
        data, load_errors = load_group(path)
        loaded[key] = data
        if key in target_keys:
            errors.extend(load_errors)
            if not load_errors:
                errors.extend(
                    validate_group(
                        path, data, project=is_project_group(path, root), repo=repo
                    )
                )

    # Group names must be unique across all harness and project groups, since
    # Huddle identifies groups by name (case-insensitively) on import and apply.
    owners: dict[str, list[Path]] = {}
    for key, data in loaded.items():
        name = _group_name(data)
        if name is not None:
            owners.setdefault(name.strip().lower(), []).append(key)
    for name, paths in sorted(owners.items()):
        if len(paths) > 1 and any(p in target_keys for p in paths):
            joined = ", ".join(str(p) for p in sorted(paths))
            errors.append(f"duplicate group name {name!r} in: {joined}")

    for err in errors:
        print(err, file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
