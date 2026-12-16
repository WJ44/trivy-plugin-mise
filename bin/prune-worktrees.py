#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Safely prune orphaned subagent worktrees and ephemeral subagent branches."""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import shutil
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from pathlib import Path

CANDIDATE_PREFIXES = ("subagent-", "worktree-agent-")
IN_PROGRESS_STATE_FILES = (
    "MERGE_HEAD",
    "REBASE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
)


@dataclass(frozen=True)
class WorktreeInfo:
    """Parsed entry from `git worktree list --porcelain -z`."""

    path: Path
    head: str | None
    branch: str | None
    detached: bool
    locked: bool
    prunable: bool


@dataclass
class PruneReport:
    """Summary of worktree and branch pruning actions."""

    dry_run: bool
    removed_worktrees: list[str]
    pruned_missing_worktrees: list[str]
    deleted_branches: list[str]
    skipped_worktrees: list[dict[str, str]]
    skipped_branches: list[dict[str, str]]
    warnings: list[str]


def _run_git(
    cwd: Path,
    *args: str,
    input_text: str | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(cwd), *args],
        input=input_text,
        capture_output=True,
        text=True,
        check=False,
    )


def is_candidate_worktree(path: Path) -> bool:
    """Return True if `path` matches an ephemeral subagent/agent worktree pattern."""
    name = path.name
    if name.startswith(CANDIDATE_PREFIXES):
        return True
    return (
        name.startswith("agent-")
        and path.parent.name == "worktrees"
        and path.parent.parent.name == ".claude"
    )


def is_candidate_branch(branch: str) -> bool:
    """Return True if `branch` matches an ephemeral subagent/agent branch prefix."""
    return branch.startswith(CANDIDATE_PREFIXES)


def matches_exclude(
    excludes: Sequence[str],
    *,
    path: Path | None = None,
    branch: str | None = None,
) -> bool:
    """Return True if `path` or `branch` matches any `--exclude` pattern."""
    for raw in excludes:
        pattern = raw.strip()
        if not pattern:
            continue
        if path is not None:
            if pattern == str(path):
                return True
            if (
                "/" in pattern or os.sep in pattern or pattern.startswith(".")
            ) and Path(pattern).resolve(strict=False) == path:
                return True
            if pattern == path.name or pattern in path.parts:
                return True
            if fnmatch.fnmatchcase(path.name, pattern):
                return True
        if branch is not None and (
            pattern == branch or fnmatch.fnmatchcase(branch, pattern)
        ):
            return True
    return False


def parse_worktrees(repo_root: Path) -> list[WorktreeInfo]:
    """Parse `git worktree list --porcelain -z` records."""
    res = _run_git(repo_root, "worktree", "list", "--porcelain", "-z")
    if res.returncode != 0:
        detail = res.stderr.strip() or res.stdout.strip() or "git worktree list failed"
        raise RuntimeError(detail)

    tokens = res.stdout.split("\0")
    records: list[list[str]] = []
    current: list[str] = []
    for token in tokens:
        if token == "":
            if current:
                records.append(current)
                current = []
        else:
            current.append(token)
    if current:
        records.append(current)

    worktrees: list[WorktreeInfo] = []
    for rec in records:
        wt_path: Path | None = None
        head: str | None = None
        branch: str | None = None
        detached = False
        locked = False
        prunable = False
        for line in rec:
            if line.startswith("worktree "):
                wt_path = Path(line.removeprefix("worktree ")).resolve(strict=False)
            elif line.startswith("HEAD "):
                val = line.removeprefix("HEAD ").strip()
                if val and val != "0" * 40 and not val.startswith("("):
                    head = val
            elif line.startswith("branch "):
                ref = line.removeprefix("branch ").strip()
                branch = ref.removeprefix("refs/heads/")
            elif line == "detached":
                detached = True
            elif line == "locked" or line.startswith("locked "):
                locked = True
            elif line == "prunable" or line.startswith("prunable "):
                prunable = True
        if wt_path is not None:
            worktrees.append(
                WorktreeInfo(
                    path=wt_path,
                    head=head,
                    branch=branch,
                    detached=detached,
                    locked=locked,
                    prunable=prunable,
                )
            )
    return worktrees


def get_current_toplevel(target_dir: Path) -> Path | None:
    """Return the resolved worktree top-level directory containing `target_dir`."""
    res = _run_git(target_dir, "rev-parse", "--show-toplevel")
    if res.returncode != 0 or not res.stdout.strip():
        return None
    return Path(res.stdout.strip()).resolve(strict=False)


def is_worktree_clean(wt_path: Path) -> tuple[bool, str | None]:
    """Verify `wt_path` has no uncommitted/untracked files or in-progress git ops."""
    status = _run_git(wt_path, "status", "--porcelain=v1", "--untracked-files=all")
    if status.returncode != 0:
        return False, "git status failed"
    if status.stdout.strip():
        return False, "uncommitted changes"

    git_dir_res = _run_git(wt_path, "rev-parse", "--git-dir")
    if git_dir_res.returncode != 0 or not git_dir_res.stdout.strip():
        return False, "unable to inspect gitdir"
    git_dir_raw = Path(git_dir_res.stdout.strip())
    git_dir = (
        git_dir_raw if git_dir_raw.is_absolute() else (wt_path / git_dir_raw)
    ).resolve(strict=False)
    for state_name in IN_PROGRESS_STATE_FILES:
        if (git_dir / state_name).exists():
            return False, f"git operation in progress ({state_name})"
    return True, None


def _filter_existing_commits(repo_root: Path, oids: Sequence[str]) -> set[str]:
    """Return the subset of `oids` that exist as commit objects in `repo_root`."""
    unique = sorted({oid for oid in oids if oid})
    if not unique:
        return set()
    res = _run_git(
        repo_root,
        "cat-file",
        "--batch-check=%(objectname) %(objecttype)",
        input_text="\n".join(unique) + "\n",
    )
    if res.returncode != 0:
        return set()
    valid: set[str] = set()
    for line in res.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1] == "commit":
            valid.add(parts[0])
    return valid


def _query_gh_pr_oids(
    repo_root: Path,
    args: Sequence[str],
) -> tuple[list[str], str | None]:
    """Run `gh pr list` and extract non-empty `headRefOid` values."""
    res = subprocess.run(
        ["gh", "pr", "list", *args, "--json", "headRefOid"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        detail = res.stderr.strip() or res.stdout.strip() or f"exit {res.returncode}"
        return [], f"gh pr list {' '.join(args)} failed: {detail}"
    try:
        payload = json.loads(res.stdout or "[]")
    except json.JSONDecodeError as exc:
        return [], f"gh pr list {' '.join(args)} returned invalid JSON: {exc}"
    if not isinstance(payload, list):
        return [], f"gh pr list {' '.join(args)} returned unexpected JSON payload"
    oids = [
        str(item["headRefOid"])
        for item in payload
        if isinstance(item, dict) and item.get("headRefOid")
    ]
    return oids, None


def collect_safe_commit_oids(
    repo_root: Path,
    main_branch: str | None,
    *,
    use_gh: bool,
) -> tuple[set[str], list[str], bool]:
    """Collect commit OIDs known to be pushed, on default branches, or in GitHub PRs."""
    warnings: list[str] = []
    safe_oids: set[str] = set()

    remote_refs = _run_git(
        repo_root, "for-each-ref", "--format=%(objectname)", "refs/remotes/"
    )
    if remote_refs.returncode == 0:
        for line in remote_refs.stdout.splitlines():
            oid = line.strip()
            if oid:
                safe_oids.add(oid)

    default_branches: list[str] = ["main", "master"]
    if main_branch and not is_candidate_branch(main_branch):
        default_branches.append(main_branch)

    origin_head = _run_git(
        repo_root, "symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"
    )
    if origin_head.returncode == 0:
        ref = origin_head.stdout.strip()
        if ref.startswith("refs/remotes/origin/"):
            default_branches.append(ref.removeprefix("refs/remotes/origin/"))

    for branch_name in dict.fromkeys(default_branches):
        rev = _run_git(
            repo_root,
            "rev-parse",
            "--verify",
            "--quiet",
            f"refs/heads/{branch_name}^{{commit}}",
        )
        if rev.returncode == 0 and rev.stdout.strip():
            safe_oids.add(rev.stdout.strip())

    gh_ready = False
    if use_gh and shutil.which("gh"):
        remotes_res = _run_git(repo_root, "remote")
        if remotes_res.returncode == 0 and remotes_res.stdout.strip():
            gh_oids: list[str] = []
            for state in ("open", "merged"):
                oids, err = _query_gh_pr_oids(
                    repo_root,
                    ("--state", state, "--limit", "100"),
                )
                if err:
                    warnings.append(err)
                else:
                    gh_ready = True
                    gh_oids.extend(oids)
            safe_oids.update(_filter_existing_commits(repo_root, gh_oids))

    return safe_oids, warnings, gh_ready


class CommitSafetyChecker:
    """Memoized reachability checker against safe remote/base/PR commit OIDs."""

    def __init__(
        self,
        repo_root: Path,
        safe_oids: set[str],
        *,
        gh_ready: bool,
    ) -> None:
        self.repo_root = repo_root
        self.safe_oids = safe_oids
        self.gh_ready = gh_ready
        self._cache: dict[str, bool] = {}
        self._queried_heads: set[str] = set()
        self.warnings: list[str] = []

    def is_safe(self, commit_oid: str, *, branch_hint: str | None = None) -> bool:
        """Return True if `commit_oid` is reachable from `safe_oids` (with optional PR fallback)."""
        if commit_oid in self._cache:
            return self._cache[commit_oid]

        if self._check_reachable(commit_oid):
            self._cache[commit_oid] = True
            return True

        if self.gh_ready and branch_hint:
            head_candidates = self._pr_head_candidates(branch_hint)
            added = False
            for head_name in head_candidates:
                if head_name in self._queried_heads:
                    continue
                self._queried_heads.add(head_name)
                oids, err = _query_gh_pr_oids(
                    self.repo_root,
                    ("--head", head_name, "--state", "merged", "--limit", "5"),
                )
                if err:
                    self.warnings.append(err)
                    continue
                valid = _filter_existing_commits(self.repo_root, oids)
                if valid - self.safe_oids:
                    self.safe_oids.update(valid)
                    added = True
            if added and self._check_reachable(commit_oid):
                self._cache[commit_oid] = True
                return True

        self._cache[commit_oid] = False
        return False

    def _pr_head_candidates(self, branch: str) -> list[str]:
        candidates = [branch]
        merge_cfg = _run_git(
            self.repo_root, "config", "--get", f"branch.{branch}.merge"
        )
        if merge_cfg.returncode == 0:
            upstream_ref = merge_cfg.stdout.strip()
            if upstream_ref.startswith("refs/heads/"):
                upstream_branch = upstream_ref.removeprefix("refs/heads/")
                if upstream_branch not in candidates:
                    candidates.insert(0, upstream_branch)
        return candidates

    def _check_reachable(self, commit_oid: str) -> bool:
        if not self.safe_oids:
            return False
        if commit_oid in self.safe_oids:
            return True
        stdin_lines = [commit_oid, *(f"^{oid}" for oid in sorted(self.safe_oids))]
        res = _run_git(
            self.repo_root,
            "rev-list",
            "--max-count=1",
            "--stdin",
            input_text="\n".join(stdin_lines) + "\n",
        )
        if res.returncode != 0:
            return False
        return not res.stdout.strip()


def _list_local_branches(repo_root: Path) -> list[tuple[str, str]]:
    res = _run_git(
        repo_root,
        "for-each-ref",
        "--format=%(refname:short)%09%(objectname)",
        "refs/heads/",
    )
    if res.returncode != 0:
        detail = res.stderr.strip() or res.stdout.strip() or "git for-each-ref failed"
        raise RuntimeError(detail)
    branches: list[tuple[str, str]] = []
    for line in res.stdout.splitlines():
        if "\t" not in line:
            continue
        name, oid = line.split("\t", 1)
        branches.append((name, oid))
    return branches


def prune_worktrees(
    target_dir: Path,
    *,
    excludes: Sequence[str] = (),
    dry_run: bool = False,
    use_gh: bool = True,
) -> tuple[PruneReport, int]:
    """Detect and safely remove orphaned subagent worktrees and ephemeral branches."""
    resolved_target = target_dir.resolve()
    if not resolved_target.is_dir():
        raise FileNotFoundError(
            f"Repository directory does not exist: {resolved_target}"
        )

    current_toplevel = get_current_toplevel(resolved_target)
    if current_toplevel is None:
        raise RuntimeError(f"Not inside a git repository: {resolved_target}")

    worktrees = parse_worktrees(current_toplevel)
    if not worktrees:
        raise RuntimeError(f"No git worktrees found for repository: {current_toplevel}")

    main_wt = worktrees[0]
    safe_oids, warnings, gh_ready = collect_safe_commit_oids(
        main_wt.path,
        main_wt.branch,
        use_gh=use_gh,
    )
    checker = CommitSafetyChecker(main_wt.path, safe_oids, gh_ready=gh_ready)

    removed_worktrees: list[str] = []
    pruned_missing: list[str] = []
    deleted_branches: list[str] = []
    skipped_worktrees: list[dict[str, str]] = []
    skipped_branches: list[dict[str, str]] = []

    checked_out_branches: set[str] = set()
    protected_branches: set[str] = set()
    surviving_paths: list[Path] = []
    non_candidate_prunable = False
    candidate_worktrees: list[WorktreeInfo] = []

    for idx, wt in enumerate(worktrees):
        is_main = idx == 0 or wt.path == main_wt.path
        is_current = wt.path == current_toplevel
        if not is_main and not is_current and is_candidate_worktree(wt.path):
            candidate_worktrees.append(wt)
            continue
        if wt.branch:
            checked_out_branches.add(wt.branch)
        if not wt.prunable and wt.path.exists():
            surviving_paths.append(wt.path)
        if is_current and is_candidate_worktree(wt.path):
            protected_branches.add(wt.path.name)
        if not is_main and wt.prunable:
            non_candidate_prunable = True

    def _protect_wt(wt: WorktreeInfo, reason: str) -> None:
        skipped_worktrees.append({"path": str(wt.path), "reason": reason})
        if wt.branch:
            checked_out_branches.add(wt.branch)
        protected_branches.add(wt.path.name)
        if not wt.prunable and wt.path.exists():
            surviving_paths.append(wt.path)

    prunable_candidates: list[WorktreeInfo] = []
    exit_code = 0

    # Sort deepest paths first so nested candidate worktrees are evaluated before parents.
    for wt in sorted(
        candidate_worktrees, key=lambda w: len(w.path.parts), reverse=True
    ):
        if matches_exclude(excludes, path=wt.path, branch=wt.branch):
            _protect_wt(wt, "excluded")
            continue
        if wt.locked:
            _protect_wt(wt, "locked")
            continue
        if wt.prunable or not wt.path.exists():
            prunable_candidates.append(wt)
            continue
        if any(
            surviving != wt.path and surviving.is_relative_to(wt.path)
            for surviving in surviving_paths
        ):
            _protect_wt(wt, "contains surviving nested worktree")
            continue

        clean, dirty_reason = is_worktree_clean(wt.path)
        if not clean:
            _protect_wt(wt, dirty_reason or "dirty worktree")
            continue

        if wt.head and not checker.is_safe(wt.head, branch_hint=wt.branch):
            if wt.branch:
                _protect_wt(wt, f"unpushed commits on branch '{wt.branch}'")
            else:
                _protect_wt(wt, f"unpushed detached HEAD {wt.head[:8]}")
            continue

        if dry_run:
            removed_worktrees.append(str(wt.path))
        else:
            rm_res = _run_git(main_wt.path, "worktree", "remove", str(wt.path))
            if rm_res.returncode != 0:
                detail = (
                    rm_res.stderr.strip()
                    or rm_res.stdout.strip()
                    or "git worktree remove failed"
                )
                _protect_wt(wt, detail)
                exit_code = 1
            else:
                removed_worktrees.append(str(wt.path))

    if prunable_candidates:
        if non_candidate_prunable:
            warnings.append(
                "Non-candidate prunable worktree(s) exist; skipping 'git worktree prune'."
            )
            for wt in prunable_candidates:
                _protect_wt(
                    wt, "skipped prune because non-candidate prunable worktrees exist"
                )
        elif dry_run:
            for wt in prunable_candidates:
                pruned_missing.append(str(wt.path))
        else:
            prune_res = _run_git(main_wt.path, "worktree", "prune")
            if prune_res.returncode != 0:
                detail = (
                    prune_res.stderr.strip()
                    or prune_res.stdout.strip()
                    or "git worktree prune failed"
                )
                for wt in prunable_candidates:
                    _protect_wt(wt, detail)
                exit_code = 1
            else:
                for wt in prunable_candidates:
                    pruned_missing.append(str(wt.path))

    for branch, oid in _list_local_branches(main_wt.path):
        if not is_candidate_branch(branch):
            continue
        if matches_exclude(excludes, branch=branch):
            skipped_branches.append({"branch": branch, "reason": "excluded"})
            continue
        if branch in checked_out_branches or branch in protected_branches:
            skipped_branches.append(
                {
                    "branch": branch,
                    "reason": "associated with active or skipped worktree",
                }
            )
            continue
        if not checker.is_safe(oid, branch_hint=branch):
            skipped_branches.append(
                {"branch": branch, "reason": f"unpushed commits at {oid[:8]}"}
            )
            continue

        if dry_run:
            deleted_branches.append(branch)
        else:
            del_res = _run_git(main_wt.path, "branch", "-D", branch)
            if del_res.returncode != 0:
                detail = (
                    del_res.stderr.strip()
                    or del_res.stdout.strip()
                    or "git branch -D failed"
                )
                skipped_branches.append({"branch": branch, "reason": detail})
                exit_code = 1
            else:
                deleted_branches.append(branch)

    warnings.extend(checker.warnings)
    return (
        PruneReport(
            dry_run=dry_run,
            removed_worktrees=removed_worktrees,
            pruned_missing_worktrees=pruned_missing,
            deleted_branches=deleted_branches,
            skipped_worktrees=skipped_worktrees,
            skipped_branches=skipped_branches,
            warnings=warnings,
        ),
        exit_code,
    )


def _format_report(report: PruneReport) -> str:
    prefix = "[dry-run] " if report.dry_run else ""
    lines: list[str] = []
    for path in report.removed_worktrees:
        verb = "Would remove worktree" if report.dry_run else "Removed worktree"
        lines.append(f"{prefix}{verb}: {path}")
    for path in report.pruned_missing_worktrees:
        verb = (
            "Would prune missing worktree"
            if report.dry_run
            else "Pruned missing worktree"
        )
        lines.append(f"{prefix}{verb}: {path}")
    for branch in report.deleted_branches:
        verb = "Would delete branch" if report.dry_run else "Deleted branch"
        lines.append(f"{prefix}{verb}: {branch}")
    for item in report.skipped_worktrees:
        lines.append(f"{prefix}Skipped worktree {item['path']}: {item['reason']}")
    for item in report.skipped_branches:
        lines.append(f"{prefix}Skipped branch {item['branch']}: {item['reason']}")
    if not lines:
        lines.append(f"{prefix}No orphaned subagent worktrees or branches found.")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="prune-worktrees.py",
        description=(
            "Safely prune orphaned subagent-* / worktree-agent-* / .claude/worktrees/agent-* "
            "worktrees and subagent-* / worktree-agent-* branches without touching active "
            "worktrees, dirty trees, unpushed commits, or named feature branches."
        ),
    )
    parser.add_argument(
        "--root",
        default=os.getcwd(),
        help="Repository directory (default: current working directory).",
    )
    parser.add_argument(
        "--exclude",
        action="append",
        default=[],
        metavar="PATTERN",
        help=(
            "Exclude a worktree or branch by path, basename, path component "
            "(such as conversation ID), branch name, or glob pattern (repeatable)."
        ),
    )
    parser.add_argument(
        "-n",
        "--dry-run",
        action="store_true",
        help="Preview planned removals and skips without modifying git state.",
    )
    parser.add_argument(
        "--no-gh",
        action="store_true",
        help="Skip querying `gh pr list` for open/merged PR headRefOid values.",
    )
    parser.add_argument(
        "-q",
        "--quiet",
        action="store_true",
        help="Suppress informational output (warnings and errors still print to stderr).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="json_output",
        help="Emit the prune report as JSON.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        report, exit_code = prune_worktrees(
            Path(args.root),
            excludes=args.exclude,
            dry_run=args.dry_run,
            use_gh=not args.no_gh,
        )
    except (FileNotFoundError, RuntimeError) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1

    for warning in report.warnings:
        print(f"Warning: {warning}", file=sys.stderr)

    if args.json_output:
        print(json.dumps(asdict(report), indent=2))
    elif not args.quiet:
        print(_format_report(report))

    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
