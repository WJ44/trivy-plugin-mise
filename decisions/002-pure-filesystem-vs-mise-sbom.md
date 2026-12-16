# 002: Pure-filesystem SBOM generation vs. delegating to `mise sbom`

- **Status:** Active
- **Finality:** Standard
- **Scope:** SBOM generation (`sbom` subcommand), `mise` discovery/parsing
  (`src/mise_config.rs`, `src/mise_lock.rs`, `src/component.rs`, `src/purl.rs`,
  `src/sidecar.rs`, `src/sbom.rs`), and runtime prerequisites
- **Date:** 2026-12-16

## Context

`jdx/mise` v2026.12.9 introduced a built-in `mise sbom` command that emits
CycloneDX 1.6 JSON for tools configured in a workspace.

`trivy-plugin-mise` solves a complementary set of supply-chain and security
requirements:

1. **CycloneDX 1.7 `formulation[]` (MBOM) merging:** Separating build/dev tools
   from shipped runtime `components[]` produced by `trivy fs` so downstream
   scanners do not conflate toolchain licenses or CVEs with distributed code.
2. **Transitive sidecar lockfile extraction:** Verifying SHA-256 digests and
   extracting full transitive dependency graphs from sidecar directories
   (`aube-lock.yaml`, `uv.lock`, `pnpm-lock.yaml`, `Cargo.lock`).
3. **Zero `mise` runtime dependency:** Running `sbom` (and repository/toolchain
   tiers of `scan`) in locked-down CI jobs, minimal containers, or Trivy-only
   environments without requiring a `mise` binary or `mise trust`.

At the same time, `mise sbom` introduced useful CycloneDX conventions—broader
backend-to-PURL coverage (`gem:`, `dotnet:`, `gitlab:`, `go:` `/cmd/` module
splitting), `vcs` and SLSA `attestation` external references, and credential
redaction on emitted download URLs—that improve SBOM quality and ecosystem
compatibility.

## Decision

Keep `trivy-plugin-mise sbom` **pure-filesystem** with zero runtime dependency
on the `mise` binary or `mise trust`, while adopting high-value PURL, external
reference, and URL credential-redaction parity with `mise sbom`.

## Options Considered

- **Pure-filesystem implementation with `mise sbom` parity:**
  - _Pros:_ Preserves zero `mise` binary and zero `mise trust` execution for
    `sbom`; keeps repository-scoped discovery deterministic (excluding global
    and local overrides unless `--include-local` is passed); retains direct
    control over CycloneDX 1.7 `formulation[]` merging, sidecar lockfiles, and
    URL redaction.
  - _Cons:_ Requires maintaining backend-to-PURL mappings and `mise.lock` schema
    updates in Rust; omits `mise`-runtime-only global or monorepo resolution
    outside repository config/lockfile layouts. Intentionally preserves
    lockfile-oriented PURLs (`pkg:generic/` for `core:*` and `packslip:`, `ubi:`
    compatibility for older lockfiles, `#cmd/<rest>` subpaths on `go:`, and
    `https://gitlab.com/...` `vcs_url` + `#<subpath>` on `gitlab:`).
  - _Outcome:_ **Chosen.**
- **Delegate `sbom` discovery to a `mise sbom` subprocess:**
  - _Pros:_ Avoids maintaining backend-to-PURL and `mise.lock` parsing in this
    repository and automatically inherits upstream `mise` config resolution.
  - _Cons:_ Adds a mandatory `mise >= v2026.12.9` binary and `mise trust`
    prerequisite to `sbom`; `mise sbom` emits CycloneDX 1.6 without
    `formulation[]` merging or sidecar transitive extraction, so post-processing
    and `trivy fs` orchestration would still be required; includes global/env
    tools unless `--no-global` is passed, and prompts for trust or silently
    drops lockfile URLs and provenance in untrusted workspaces unless isolated.
  - _Outcome:_ **Rejected.**
- **Hybrid runtime detection (`mise sbom` when installed, filesystem
  fallback):**
  - _Pros:_ Reuses native `mise` resolution when a binary happens to exist on
    `PATH`.
  - _Cons:_ Doubles discovery/normalization code paths and creates subtle SBOM
    drift between environments that have `mise` installed and those that do not.
  - _Outcome:_ **Rejected.**

## Consequences

- `trivy-plugin-mise sbom` (and Tiers 1–2 of `scan`) continue to execute purely
  from the filesystem with only `trivy` on `PATH` (`mise` remains required only
  for opt-in `scan --include-gobinary`).
- New `mise.lock` format versions, backends, or provenance tables require
  explicit parser and PURL updates in `trivy-plugin-mise`.
- User-facing documentation (`docs/usage.md` and `README.md`) explains when to
  use native `mise sbom` versus `trivy-plugin-mise`.
- **Revisit triggers:** Revisit this decision if `mise` introduces essential
  monorepo or dynamic config semantics that cannot be derived reliably from
  repository files, or if ecosystem tooling standardizes on consuming
  `mise sbom` directly as an upstream CycloneDX 1.7 input.
