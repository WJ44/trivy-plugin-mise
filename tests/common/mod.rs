//! Shared helpers for integration tests that read this repository's own
//! `mise.lock` files. Tool versions are derived at test time so Renovate bumps
//! of those tools never require test edits.
// Each integration test crate compiles this module separately and uses a subset.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use trivy_plugin_mise::mise_lock::MiseLock;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn repo_tool_version(lock_relpath: &str, tool: &str) -> String {
    let lock = MiseLock::from_path(repo_root().join(lock_relpath))
        .unwrap_or_else(|e| panic!("{lock_relpath} should parse: {e}"));
    lock.tools
        .get(tool)
        .and_then(|v| v.first())
        .unwrap_or_else(|| panic!("{tool} missing from {lock_relpath}"))
        .version
        .clone()
}

const HARNESS_LOCK: &str = ".config/mise/mise.lock";

/// Version of `rust` pinned in the repository root `mise.lock`.
pub fn rust_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| repo_tool_version("mise.lock", "rust"))
}

/// Version of `npm:prettier` pinned in `.config/mise/mise.lock`.
pub fn prettier_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| repo_tool_version(HARNESS_LOCK, "npm:prettier"))
}

/// Version of `npm:@commitlint/cli` pinned in `.config/mise/mise.lock`.
pub fn commitlint_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| repo_tool_version(HARNESS_LOCK, "npm:@commitlint/cli"))
}

/// Version of `lefthook` pinned in `.config/mise/mise.lock`.
pub fn lefthook_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| repo_tool_version(HARNESS_LOCK, "lefthook"))
}

pub fn rust_purl() -> &'static str {
    leak(format!("pkg:generic/rust@{}", rust_version()))
}

pub fn prettier_purl() -> &'static str {
    leak(format!("pkg:npm/prettier@{}", prettier_version()))
}

pub fn commitlint_purl() -> &'static str {
    leak(format!(
        "pkg:npm/%40commitlint/cli@{}",
        commitlint_version()
    ))
}

pub fn lefthook_purl_prefix() -> &'static str {
    leak(format!(
        "pkg:github/evilmartians/lefthook@{}",
        lefthook_version()
    ))
}

/// Repo sidecar directory for prettier, e.g. `.config/mise/locks/npm-prettier/<ver>`.
pub fn prettier_sidecar_repo_dir() -> PathBuf {
    repo_root()
        .join(".config/mise/locks/npm-prettier")
        .join(prettier_version())
}
