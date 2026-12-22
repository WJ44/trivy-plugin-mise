# `trivy-plugin-mise` Usage Guide

`trivy-plugin-mise` bridges [`jdx/mise`](https://github.com/jdx/mise)
(`mise.toml`, `mise.lock`, and `.mise/locks/`) with
[`aquasecurity/trivy`](https://github.com/aquasecurity/trivy) to generate
[CycloneDX 1.7](https://cyclonedx.org/) Software Bills of Materials (SBOMs) and
run multi-tier vulnerability and license scans across both repository
dependencies and `mise`-managed developer toolchains.

---

## Installation & Invocation

`trivy-plugin-mise` is distributed as a single static binary with a root
`plugin.yaml` manifest, supporting two interchangeable installation and
invocation methods.

### Runtime Prerequisites

- **`trivy` on `PATH` _(required)_:** `trivy-plugin-mise` shells out to `trivy`
  (`trivy fs` and `trivy rootfs`) for filesystem extraction, vulnerability
  scanning, and license scanning.
- **`mise` on `PATH` _(required only for `scan --include-gobinary`)_:** When
  `--include-gobinary` is passed to `scan`, `trivy-plugin-mise` invokes
  `mise ls --json` in the target directory to discover active tool installation
  paths.

### Method 1: As a Trivy Plugin (`trivy mise ...`)

Install the plugin from the
[`aquasecurity/trivy-plugin-index`](https://github.com/aquasecurity/trivy-plugin-index)
by shorthand name (or pinned version tag), or directly from GitHub:

```bash
# Refresh the local plugin index and search for the mise plugin
trivy plugin update
trivy plugin search mise

# Install the latest indexed version (or pin a specific release tag)
trivy plugin install mise
trivy plugin install mise@v1.6.0 # x-release-please-version

# Or install directly from the GitHub repository URL (works even before index refresh)
trivy plugin install github.com/WJ44/trivy-plugin-mise
```

Invoke through `trivy mise` (running with no subcommand defaults to `scan`):

```bash
trivy mise --help
trivy mise
trivy mise scan -s HIGH,CRITICAL
trivy mise sbom --output sbom.cdx.json
```

#### Inspecting Installed Plugin Metadata

List installed plugins or inspect the `mise` plugin's version, summary, and
usage description (from `plugin.yaml`):

```bash
trivy plugin list
trivy plugin info mise
```

#### Running On the Fly (`trivy plugin run`)

Run the plugin directly without keeping a permanent manual step between install
and execution (by indexed name or repository URL):

```bash
trivy plugin run mise
trivy plugin run mise scan
trivy plugin run mise sbom --output sbom.cdx.json

# Or via full repository path:
trivy plugin run github.com/WJ44/trivy-plugin-mise
```

#### Running via `TRIVY_RUN_AS_PLUGIN`

Set `TRIVY_RUN_AS_PLUGIN=mise` to make `trivy` dispatch directly to the `mise`
plugin without repeating `mise` on the command line:

```bash
TRIVY_RUN_AS_PLUGIN=mise trivy
TRIVY_RUN_AS_PLUGIN=mise trivy scan
TRIVY_RUN_AS_PLUGIN=mise trivy sbom --output sbom.cdx.json
```

#### Upgrading & Uninstalling

Update the local plugin index, upgrade the installed `mise` plugin to the latest
release, or uninstall it:

```bash
trivy plugin update
trivy plugin upgrade mise
trivy plugin uninstall mise
```

#### Upstream `aquasecurity/trivy-plugin-index` Registration (`plugins/mise.yaml`)

To register `trivy-plugin-mise` in
[`aquasecurity/trivy-plugin-index`](https://github.com/aquasecurity/trivy-plugin-index)
so `trivy plugin search mise`, `trivy plugin install mise`, and
`trivy plugin install mise@v<VERSION>` resolve through the official index, open
a pull request against `aquasecurity/trivy-plugin-index` adding
`plugins/mise.yaml`:

```yaml
name: mise
repository: github.com/WJ44/trivy-plugin-mise
```

The upstream index crawler fetches [`plugin.yaml`](../plugin.yaml) from this
repository and validates its required fields (`name`, `version`, `repository`,
alphanumeric `maintainer`, `summary`, `output: false`, and platform release
URIs).

#### Plugin Cache Directory (`XDG_DATA_HOME`)

Trivy resolves the plugin installation directory as follows:

- **`$XDG_DATA_HOME/.trivy/plugins`** when `XDG_DATA_HOME` is set (for example,
  `$XDG_DATA_HOME/.trivy/plugins/mise/`).
- **`~/.trivy/plugins`** when `XDG_DATA_HOME` is unset.

Setting `XDG_DATA_HOME` to a temporary or project-scoped directory allows CI
jobs and integration tests to install and run `trivy-plugin-mise` without
mutating the user's global `~/.trivy/plugins` directory.

### Method 2: Standalone Binary via `mise` (`trivy-plugin-mise ...`)

Pin `trivy` and `trivy-plugin-mise` in your repository's `mise.toml` using the
`github:` backend:

```toml
[tools]
trivy = "0.76.2"
"github:WJ44/trivy-plugin-mise" = "1.6.0" # x-release-please-version
```

Install the tools (and optionally run `mise lock` to lock platform URLs and
checksums in `mise.lock`):

```bash
mise install
```

Invoke `trivy-plugin-mise` directly (or via `mise x --` / `mise run`):

```bash
trivy-plugin-mise --help
trivy-plugin-mise
trivy-plugin-mise scan -s HIGH,CRITICAL
trivy-plugin-mise sbom --output sbom.cdx.json
```

---

## CLI Reference

All commands accept identically structured flags whether invoked as
`trivy mise ...` or `trivy-plugin-mise ...`. Running `trivy mise` or
`trivy-plugin-mise` **with no subcommand** executes `scan` by default (accepting
all `scan` positional arguments, options, and trailing `-- <TRIVY_ARGS>...`).

### `sbom`

Generate a CycloneDX 1.7 JSON SBOM including `mise`-managed tools and transitive
sidecar dependencies.

```text
trivy-plugin-mise sbom [OPTIONS] [PATH] [-- <TRIVY_ARGS>...]
trivy mise sbom [OPTIONS] [PATH] [-- <TRIVY_ARGS>...]
```

| Argument / Flag               | Default       | Description                                                                                                                                                                                            |
| ----------------------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `[PATH]`                      | `.`           | Target repository directory containing `mise` configuration files, lockfiles, and/or sidecar lock directories.                                                                                         |
| `--mode <MODE>`               | `formulation` | Output mode: `formulation` (product SBOM via `trivy fs` + `mise` toolchain under `formulation[]`) or `components` (standalone `mise` toolchain SBOM under top-level `components[]`).                   |
| `-o, --output <PATH>`         | stdout        | Write pretty-printed CycloneDX 1.7 JSON to `<PATH>` (creating parent directories if needed) instead of standard output.                                                                                |
| `--platform <TRIPLE>`         | _(none)_      | Target platform triple (for example `linux-x64`, `linux-arm64`, `macos-arm64`, `windows-x64`). Selects platform-specific component `hashes[]`, download URLs, and provenance; when omitted, emits all. |
| `--no-verify-digests`         | `false`       | Skip SHA-256 digest verification for sidecar lockfiles against `mise.lock` `digest` entries. By default, digest mismatches abort SBOM generation with a non-zero exit code.                            |
| `--include-local`             | `false`       | Include machine-local `mise` configuration and lockfiles (`*.local.toml` and `*.local.lock`), which are excluded by default for reproducible repository/CI SBOMs.                                      |
| `--mise-config <PATH>`        | _(auto)_      | Custom `mise` configuration file path (repeatable). Overrides standard config file discovery; relative paths resolve against `[PATH]` first, then the current working directory.                       |
| `--mise-lock <PATH>`          | _(auto)_      | Custom `mise` lockfile path (repeatable). Overrides standard lockfile discovery; relative paths resolve against `[PATH]` first, then the current working directory.                                    |
| `--component-name <NAME>`     | _(auto)_      | Override `metadata.component.name` in the generated SBOM (env: `TRIVY_PLUGIN_MISE_COMPONENT_NAME`). When omitted, auto-derived from manifests, git remote, or directory basename.                      |
| `--component-version <VER>`   | _(auto)_      | Override `metadata.component.version` in the generated SBOM (env: `TRIVY_PLUGIN_MISE_COMPONENT_VERSION`). When omitted, auto-derived from manifests or `git describe --tags --always`.                 |
| `--component-supplier <NAME>` | _(none)_      | Set `metadata.component.supplier.name` in the generated SBOM (env: `TRIVY_PLUGIN_MISE_COMPONENT_SUPPLIER`).                                                                                            |
| `--component-author <AUTHOR>` | _(none)_      | Set `metadata.component.authors[].name` in the generated SBOM (repeatable; alias: `--component-authors`; env: `TRIVY_PLUGIN_MISE_COMPONENT_AUTHORS` comma-separated).                                  |
| `-- <TRIVY_ARGS>...`          | _(none)_      | Additional arguments forwarded directly to underlying `trivy fs --format cyclonedx` invocations (for example `-- --skip-dirs vendor --offline-scan`).                                                  |

### `scan` (Default Subcommand)

Scan the repository and `mise`-managed tool dependencies for vulnerabilities and
license compliance. Can be invoked either explicitly via `scan` or as the
default command when no subcommand is given:

```text
trivy-plugin-mise [scan] [OPTIONS] [TARGET] [-- <TRIVY_ARGS>...]
trivy mise [scan] [OPTIONS] [TARGET] [-- <TRIVY_ARGS>...]
```

| Argument / Flag             | Default                                        | Description                                                                                                                                                                        |
| --------------------------- | ---------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `[TARGET]`                  | `.`                                            | Target repository directory to scan.                                                                                                                                               |
| `-c, --config <PATH>`       | `<TARGET>/trivy.yaml`                          | Path to a Trivy configuration file. If omitted and `<TARGET>/trivy.yaml` exists as a file, it is passed automatically to every Trivy invocation.                                   |
| `--ignorefile <PATH>`       | `<TARGET>/.trivyignore.yaml` or `.trivyignore` | Path to a Trivy ignore file. If omitted, `scan` checks `<TARGET>/.trivyignore.yaml` first and falls back to `<TARGET>/.trivyignore` if present as a file.                          |
| `-s, --severity <SEVERITY>` | _(from config / Trivy)_                        | Comma-separated list of severities to include (for example `HIGH,CRITICAL` or `UNKNOWN,MEDIUM,HIGH,CRITICAL`), forwarded as `--severity` to Trivy.                                 |
| `-q, --quiet`               | `false`                                        | Suppress `==> ...` tier progress headers and `==> Scan summary: ...` on `stderr`, and pass `--quiet` to underlying Trivy invocations.                                              |
| `--ignore-unfixed`          | `false`                                        | Ignore unfixed vulnerabilities (forwarded as `--ignore-unfixed` to underlying Trivy invocations).                                                                                  |
| `--scanners <SCANNERS>`     | `vuln,license`                                 | Comma-separated list of scanners for the Tier 1 repository scan (for example `vuln` or `vuln,license`). Tier 2 (`toolchain`) and Tier 3 (`gobinary`) always run `--scanners vuln`. |
| `--exit-code <CODE>`        | `1`                                            | Exit code returned when unaccepted vulnerability or license findings are detected in any enabled scan tier.                                                                        |
| `--repo-only`               | `false`                                        | Run only Tier 1 (repository scan) and skip `mise` toolchain sidecar lockfiles and `--include-gobinary`. Conflicts with `--toolchain-only`.                                         |
| `--toolchain-only`          | `false`                                        | Run only Tier 2 (`mise` sidecar lockfiles, plus Tier 3 if `--include-gobinary` is also set) and skip the Tier 1 repository root scan. Conflicts with `--repo-only`.                |
| `--include-gobinary`        | `false`                                        | Enable Tier 3: query active `mise` tool install directories via `mise ls --json` and scan each directory with `trivy rootfs --scanners vuln` (ignored when `--repo-only` is set).  |
| `--include-local`           | `false`                                        | Include machine-local `mise` configuration and lockfiles (`*.local.toml` and `*.local.lock`), which are excluded by default for reproducible repository/CI scans.                  |
| `--mise-config <PATH>`      | _(auto)_                                       | Custom `mise` configuration file path (repeatable). Overrides standard config file discovery; relative paths resolve against `[TARGET]` first, then the current working directory. |
| `--mise-lock <PATH>`        | _(auto)_                                       | Custom `mise` lockfile path (repeatable). Overrides standard lockfile discovery; relative paths resolve against `[TARGET]` first, then the current working directory.              |
| `-- <TRIVY_ARGS>...`        | _(none)_                                       | Additional arguments forwarded directly to underlying `trivy` invocations across all active tiers (for example `-- --skip-db-update --offline-scan`).                              |

### `version` / `--version`

Print the CLI package name and version (`trivy-plugin-mise <version>`) and exit
with code `0`:

```bash
trivy-plugin-mise version
trivy-plugin-mise --version
trivy mise version
```

---

## Layered `mise` Config, Lockfile & Sidecar Discovery

`trivy-plugin-mise` discovers standard repository-scoped `mise` configurations,
lockfiles, and sidecar lock directories via pure filesystem parsing (no `mise`
binary required), following the
[official `mise` configuration hierarchy](https://mise.jdx.dev/configuration.html).

### Supported Standard Paths (Lowest to Highest Precedence)

- **Configuration files (default, non-local):**
  1. `.config/mise/conf.d/*.toml` (alphabetical, excluding `*.local.toml`)
  2. `.config/mise/config.toml`
  3. `.config/mise/mise.toml`
  4. `.config/mise.toml`
  5. `.mise/conf.d/*.toml` (alphabetical, excluding `*.local.toml`)
  6. `.mise/config.toml`
  7. `mise/conf.d/*.toml` (alphabetical, excluding `*.local.toml`)
  8. `mise/config.toml`
  9. `mise.toml`
  10. `.mise.toml`
- **Lockfiles (default, non-local):**
  1. `.config/mise/mise.lock`
  2. `.config/mise.lock`
  3. `.mise/mise.lock`
  4. `mise/mise.lock`
  5. `mise.lock`
- **Sidecar lock directories:**
  - `.config/mise/locks/`, `.config/.mise/locks/`, `.mise/locks/`, and
    `mise/locks/`. Sidecar paths recorded inside a lockfile (for example
    `path = "locks/npm-prettier/3.10.1"` in `.config/mise/mise.lock` or
    `path = ".mise/locks/npm-prettier/3.10.1"` in root `mise.lock`) resolve
    relative to that lockfile's parent directory first, falling back to the
    target root.

When the same tool key appears in multiple lockfiles, higher-precedence
lockfiles override lower-precedence entries (for example, root `mise.lock`
overrides `.config/mise/mise.lock`).

### Machine-Local Overrides (`--include-local`)

Machine-local files (`*.local.toml` and `*.local.lock`, including
`.config/mise/conf.d/*.local.toml`, `.config/mise/config.local.toml`,
`.config/mise/mise.local.toml`, `.config/mise.local.toml`,
`.mise/conf.d/*.local.toml`, `.mise/config.local.toml`,
`mise/conf.d/*.local.toml`, `mise/config.local.toml`, `mise.local.toml`,
`.mise.local.toml`, and their corresponding `*.local.lock` files) are **excluded
by default** so repository and CI SBOMs/scans stay reproducible. Pass
`--include-local` on `sbom` or `scan` to opt in.

### Custom / Non-Standard Paths (`--mise-config`, `--mise-lock`)

For non-standard layouts or targeted scans, pass repeatable
`--mise-config <PATH>` and/or `--mise-lock <PATH>` flags on `sbom` or `scan`:

```bash
trivy-plugin-mise sbom \
  --mise-config infra/base.toml \
  --mise-config infra/extra.toml \
  --mise-lock infra/base.lock \
  --mise-lock infra/extra.lock \
  --output sbom.cdx.json

trivy-plugin-mise scan --mise-config infra/mise.toml --mise-lock infra/mise.lock
```

- Passing one or more `--mise-config` flags overrides standard config discovery;
  passing one or more `--mise-lock` flags overrides standard lockfile discovery.
- Later flags take higher precedence than earlier flags.
- Missing explicit files fail fast with an error.

### Stale / Unconfigured Lockfile Filtering

When one or more active `mise` configuration files are discovered (or supplied
via `--mise-config`), `trivy-plugin-mise` extracts declared tools from `[tools]`
and `[tasks.<name>.tools]` and filters discovered lockfiles to those active
tools:

- Any lockfile tool entry not declared in an active config is **omitted** from
  both `sbom` and `scan` output (along with its sidecar lockfile directory), and
  a warning is emitted to `stderr`:

  ```text
  warning: omitting unconfigured tool `<tool>` from `<lockfile>` (not declared in active mise config)
  ```

- **Backward compatibility:** Lockfile-only repositories or fixtures with zero
  `mise` configuration files keep all lockfile entries and sidecar directories
  without warnings.

### `mise.lock` Parsing (`lockfile_version = 3`, `4`, `5`, and `6`)

`trivy-plugin-mise` parses every discovered (or `--mise-lock`-configured)
lockfile. It supports `lockfile_version = 3`, `4`, `5`, and `6` (returning an
error on unsupported lockfile versions) and supports both single-table
(`[tools.<name>]`) and array-of-tables (`[[tools.<name>]]`) tool definitions.
Top-level `[[skills.<name>]]` entries introduced in `lockfile_version = 6` are
currently ignored for SBOM emission.

Each locked tool entry is normalized into a CycloneDX `application` component
using its effective backend (`tool.backend` when present, or the
`[tools.<name>]` key when `backend` is omitted).

### Backend-to-PURL Mappings

Locked tools are mapped to standard
[Package URLs (PURLs)](https://github.com/package-url/purl-spec) as follows:

| `mise.lock` Backend Prefix                 | Generated Package URL (PURL)                                          | Example (`backend` + `version`)                                                                                |
| ------------------------------------------ | --------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `npm:<package>` (unscoped)                 | `pkg:npm/<lowercased-name>@<version>`                                 | `npm:prettier` (`3.5.3`) -> `pkg:npm/prettier@3.5.3`                                                           |
| `npm:@<scope>/<name>` (scoped)             | `pkg:npm/%40<lowercased-scope>/<lowercased-name>@<version>`           | `npm:@commitlint/cli` (`19.8.0`) -> `pkg:npm/%40commitlint/cli@19.8.0`                                         |
| `pipx:<package>` or `python:<package>`     | `pkg:pypi/<normalized-name>@<version>` (lowercased, `_` -> `-`)       | `pipx:pre_commit` (`4.2.0`) -> `pkg:pypi/pre-commit@4.2.0`                                                     |
| `cargo:<crate>`                            | `pkg:cargo/<crate>@<version>`                                         | `cargo:cargo-audit` (`0.21.2`) -> `pkg:cargo/cargo-audit@0.21.2`                                               |
| `gem:<package>`                            | `pkg:gem/<package>@<version>`                                         | `gem:rubocop` (`1.75.0`) -> `pkg:gem/rubocop@1.75.0`                                                           |
| `dotnet:<package>`                         | `pkg:nuget/<package>@<version>`                                       | `dotnet:dotnet-ef` (`9.0.0`) -> `pkg:nuget/dotnet-ef@9.0.0`                                                    |
| `aqua:<owner>/<repo>[/<subpath>]`          | `pkg:github/<owner>/<repo>@<version>[#<subpath>]` (lowercased)        | `aqua:aquasecurity/trivy` (`0.76.2`) -> `pkg:github/aquasecurity/trivy@0.76.2`                                 |
| `github:<owner>/<repo>[/<subpath>]`        | `pkg:github/<owner>/<repo>@<version>[#<subpath>]` (lowercased)        | `github:WJ44/trivy-plugin-mise` (`1.1.0`) -> `pkg:github/wj44/trivy-plugin-mise@1.1.0`                         |
| `ubi:<owner>/<repo>[/<subpath>]`           | `pkg:github/<owner>/<repo>@<version>[#<subpath>]` (lowercased)        | `ubi:BurntSushi/ripgrep` (`14.1.1`) -> `pkg:github/burntsushi/ripgrep@14.1.1`                                  |
| `ubi:https://...` (direct URL)             | `pkg:generic/<tool-name>@<version>?download_url=<redacted-url>`       | `ubi:https://example.com/tool.tar.gz` -> `pkg:generic/tool@1.0.0?download_url=https%3A%2F%2Fexample.com%2F...` |
| `gitlab:<owner>/<repo>[/<subpath>]`        | `pkg:generic/<repo>@<version>?vcs_url=https%3A%2F%2Fgitlab.com%2F...` | `gitlab:inkscape/inkscape` (`1.4.0`) -> `pkg:generic/inkscape@1.4.0?vcs_url=https%3A%2F%2Fgitlab.com%2F...`    |
| `go:<module>/cmd/<rest>`                   | `pkg:golang/<module>@<version>#cmd/<rest>`                            | `go:mvdan.cc/sh/v3/cmd/shfmt` (`3.11.0`) -> `pkg:golang/mvdan.cc/sh/v3@3.11.0#cmd/shfmt`                       |
| `go:<module-path>` (without `/cmd/`)       | `pkg:golang/[<namespace>/]<name>@<version>`                           | `go:github.com/junegunn/fzf` (`0.60.0`) -> `pkg:golang/github.com/junegunn/fzf@0.60.0`                         |
| `core:<name>` or any other / bare tool key | `pkg:generic/<name>@<version>[?download_url=<redacted-platform-url>]` | `core:node` (`22.14.0`) -> `pkg:generic/node@22.14.0`                                                          |

### Platform Checksums, Download URLs, References & Redaction

Each normalized `mise.lock` component sets `bom-ref` to its PURL and records
`mise:*` properties and `externalReferences[]` entries from
`[tools.<name>.platforms.<triple>]` and the tool's backend:

- **Base properties (always emitted):**
  - `mise:tool`: Tool name key in `mise.lock`.
  - `mise:backend`: Effective backend specifier (e.g. `aqua:aquasecurity/trivy`
    or `npm:@commitlint/cli`).
  - `mise:provenance:repository`: Emitted when a `lockfile_version >= 4` tool
    entry records a package provenance repository pin (for example
    `provenance = { repository = "github.com/sigstore/sigstore-js" }`).
  - `mise:<sidecar>:path` and `mise:<sidecar>:digest`: Emitted when a tool entry
    references a sidecar lockfile table (for example
    `aube = { path = ".mise/locks/...", digest = "sha256:..." }`).
- **Forge `vcs` external references (always emitted for forge shorthands):**
  - GitHub- and GitLab-backed tools (`aqua:`, `github:`, `ubi:` non-URL
    shorthands, and `gitlab:`) emit a `vcs` entry in `externalReferences[]`
    (`https://github.com/<owner>/<repo>` or `https://gitlab.com/<owner>/<repo>`)
    regardless of whether `--platform` is set.
- **URL credential redaction:**
  - Before emitting any download or attestation URL into `externalReferences[]`,
    `mise:platform:<plat>:url` properties, or `pkg:generic/?download_url=...`
    PURLs, embedded `user:pass@` / `user@` userinfo and sensitive query
    parameters (`token`, `access_token`, `auth`, `authorization`, `key`,
    `api_key`, `apikey`, `sig`, `signature`, `password`, `passwd`, `secret`,
    `client_secret`, `private_token`, `job_token`, `id_token`, `refresh_token`,
    `session_token`, `X-Amz-Signature`, `X-Amz-Credential`,
    `X-Amz-Security-Token`, `AWSAccessKeyId`, `X-Goog-Signature`,
    `X-Goog-Credential`, matched case-insensitively) are stripped while
    preserving non-sensitive query parameters and URL fragments.
- **When `--platform <TRIPLE>` is specified (and present on the tool):**
  - Top-level component `hashes[]` is populated from
    `platforms.<TRIPLE>.checksum` (supporting `sha256:`, `sha384:`, `sha512:`,
    `sha1:`, and `md5:` prefixes mapped to CycloneDX `SHA-256`, `SHA-384`,
    `SHA-512`, `SHA-1`, and `MD5`).
  - `mise:provenance` is set if `platforms.<TRIPLE>.provenance` is present (e.g.
    `github-attestations`, `cosign`, `slsa`).
  - Platform properties `mise:platform:<TRIPLE>:checksum`,
    `mise:platform:<TRIPLE>:url` (redacted),
    `mise:platform:<TRIPLE>:provenance`, and
    `mise:platform:<TRIPLE>:checksum_source` are emitted for `<TRIPLE>`, along
    with a `distribution` entry in `externalReferences[]` when `url` is present,
    and an `attestation` entry in `externalReferences[]` when
    `provenance = { slsa = { url = "..." } }` provides an attestation URL.
  - For `pkg:generic` tools (and `ubi:` URL backends),
    `?download_url=<redacted-url>` is appended to the PURL when
    `platforms.<TRIPLE>.url` is available.
- **When `--platform` is omitted (default):**
  - Top-level `hashes[]` is left empty because a single component entry
    represents all locked platforms.
  - `mise:platform:<plat>:*` properties, `distribution` `externalReferences`,
    and SLSA `attestation` `externalReferences` are emitted for **every**
    matching platform present in `mise.lock`.
  - Top-level `mise:provenance` is emitted when all provenance-bearing platforms
    on the tool agree on the same provenance type.

### Sidecar Lockfiles (`locks/<tool>/<version>/`) & Digest Verification

When `mise` installs ecosystem-backed tools (such as `npm:` packages locked via
`aube` or Python tools locked via `uv`), transitive dependency lockfiles can be
stored in sidecar directories (`.config/mise/locks/<tool>/<version>/`,
`.mise/locks/<tool>/<version>/`, `mise/locks/<tool>/<version>/`, or a
lockfile-relative `locks/` directory).

1. **Discovery & Path Validation:**
   - `trivy-plugin-mise` first reads sidecar references declared on active tools
     in each discovered (or `--mise-lock`) lockfile (resolving relative to that
     lockfile's directory first, e.g. `locks/npm-prettier/3.10.1` in
     `.config/mise/mise.lock`, then falling back to the project root, e.g.
     `.mise/locks/npm-prettier/3.5.3`), and then scans standard sidecar lock
     directories for any additional active sidecars.
   - All sidecar paths are validated to ensure they remain strictly inside the
     base root they resolved under (the target project root, or the explicit
     lockfile directory for external `--mise-lock` paths), rejecting absolute
     paths, `..` traversal, or symlinks escaping that root.
2. **SHA-256 Digest Verification:**
   - When a sidecar entry in `mise.lock` specifies `digest = "sha256:<64-hex>"`,
     `trivy-plugin-mise` computes the SHA-256 digest of the sidecar lockfile
     (`aube-lock.yaml` for `aube`, `uv.lock` for `uv`, or the first present file
     among `aube-lock.yaml`, `uv.lock`, `pnpm-lock.yaml`, `package-lock.json`,
     and `Cargo.lock`) and verifies that it matches.
   - Digest verification is active by default in both `sbom` and `scan`. In
     `sbom`, it can be bypassed with `--no-verify-digests`.
3. **Ephemeral Workspace Materialization (`aube-lock.yaml` ->
   `pnpm-lock.yaml`):**
   - Because Trivy's filesystem analyzer recognizes standard ecosystem filenames
     (`pnpm-lock.yaml`, `package-lock.json`, `yarn.lock`, `uv.lock`,
     `Cargo.lock`) rather than `aube-lock.yaml`, `trivy-plugin-mise` creates an
     ephemeral temporary directory (`trivy-plugin-mise-*`) and copies recognized
     manifests and lockfiles (`package.json`, `pnpm-lock.yaml`,
     `package-lock.json`, `yarn.lock`, `uv.lock`, `pyproject.toml`,
     `Cargo.lock`, `Cargo.toml`) into it.
   - Any `aube-lock.yaml` file (which uses standard pnpm lockfile syntax) is
     materialized as `pnpm-lock.yaml` inside the temporary workspace so
     `trivy fs` parses every transitive npm dependency and dependency edge
     without modifying `.mise/locks/` in the working tree.

---

## SBOM Generation Modes

`trivy-plugin-mise sbom` always outputs a CycloneDX `1.7` document
(`"$schema": "http://cyclonedx.org/schema/bom-1.7.schema.json"`,
`"specVersion": "1.7"`). It deduplicates components across `mise.lock` and
`.mise/locks/` sidecars by PURL (preserving `mise.lock` hashes and `mise:*`
properties while merging license metadata discovered by Trivy from sidecars) and
remaps transitive dependency edges under a `"mise-toolchain"` root reference.

In both `--mode formulation` and `--mode components`, `sbom` also enriches
top-level `metadata`:

- **`metadata.component`:** Auto-derives `name`, `version`, VCS
  `externalReferences`, and `purl` (when applicable) from project manifests
  (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`) and local `git`
  metadata (`origin` remote, `git describe --tags --always`), falling back to
  the canonicalized directory basename instead of `"."`. Optional
  `--component-name`, `--component-version`, `--component-supplier`, and
  `--component-author` flags (or `TRIVY_PLUGIN_MISE_COMPONENT_*` environment
  variables) override derived values without affecting
  `metadata.component.bom-ref`.
- **`metadata.tools.components`:** Includes `trivy-plugin-mise` (name, version,
  and repository VCS reference) alongside `trivy` in `formulation` mode as well
  as `components` mode.
- **`metadata.lifecycles`:** Populates `[{"phase": "pre-build"}]` when no
  lifecycle phase is already present.

### `--mode formulation` (Default)

Use `--mode formulation` when generating the primary SBOM for a repository or
deliverable product:

1. Runs
   `trivy fs --format cyclonedx --quiet --skip-dirs <sidecar-locks>... <PATH>`
   (skipping `.mise/locks`, `.config/mise/locks`, and any other discovered
   sidecar lock directories) to produce the base product SBOM (whose top-level
   `components[]` contains only shipped runtime/application dependencies).
2. Upgrades the document schema to CycloneDX `1.7` and appends a formula entry
   (`"bom-ref": "mise-toolchain"`) to top-level **`formulation[]`** containing:
   - `components`: All normalized `mise.lock` tools and deduplicated transitive
     `.mise/locks/` sidecar components.
   - `workflows`: A standardized workflow descriptor
     (`"bom-ref": "workflow:mise-toolchain"`, `"uid": "mise-toolchain"`,
     `"taskTypes": ["build", "lint", "test", "scan"]`).
3. Merges the `"mise-toolchain"` dependency graph into top-level
   `dependencies[]` without adding toolchain packages to the shipped application
   root component's `dependsOn` list.

**Why `formulation[]`?** In CycloneDX 1.7 (and supply-chain standards such as
CISA SBOM Minimum Elements and the EU Cyber Resilience Act), build and
development tools belong in the Manufacturing BOM (`formulation[]`) rather than
shipped `components[]`. Separating them prevents downstream consumers and
license scanners from mistaking build-time linters or formatters (e.g.
GPL-licensed CLI tools) for code linked into the distributed product.

### `--mode components`

Use `--mode components` when you want a standalone SBOM of the `mise` toolchain
itself (for example, to ingest into an external SBOM analysis tool that only
inspects top-level `components[]`):

- Skips scanning the repository root for product dependencies.
- Emits a standalone CycloneDX 1.7 document whose `metadata.component` has
  `"bom-ref": "mise-toolchain"`, `"type": "application"`, and the enriched
  subject identity (`name`, `version`, `purl`, VCS `externalReferences`, and any
  configured `supplier`/`authors`), and whose top-level `components[]` and
  `dependencies[]` contain the `mise.lock` tools and `.mise/locks/` transitive
  packages directly.

---

## Comparison with `mise sbom`

[`jdx/mise`](https://github.com/jdx/mise) v2026.12.9+ provides a built-in
`mise sbom` command that outputs CycloneDX 1.6 JSON for configured tools.
`trivy-plugin-mise` adopts `mise sbom`-style PURL coverage (`gem:`, `dotnet:`,
`gitlab:`, `go:` `/cmd/` module splitting), forge `vcs` and SLSA `attestation`
external references, and URL credential redaction, while staying pure-filesystem
and complementary in scope (see
[Decision 002](../decisions/002-pure-filesystem-vs-mise-sbom.md)). Intentional
differences reflect `trivy-plugin-mise`'s lockfile-first model: it preserves
`#cmd/<rest>` subpaths on `go:` tools (where `mise sbom` strips `/cmd/...` and
omits single-segment Go tool PURLs), uses `vcs_url=https://gitlab.com/...` with
optional `#<subpath>` for `gitlab:` (where `mise sbom` emits `git+https://...`
and treats subgroups as repo paths), emits explicit `@<version>` strings without
`v` tag prefixes, retains `ubi:` support for existing lockfiles (removed in
`mise` v2026.12), and keeps `core:*` tools on `pkg:generic/` (whereas
`mise sbom` maps `go`, `node`, `python`, `deno`, `bun`, and `erlang` to upstream
GitHub/generic PURLs and omits PURLs for `core:rust` or `http:`):

| Capability                             | Native `mise sbom`                                                  | `trivy-plugin-mise`                                                                                       |
| -------------------------------------- | ------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| **CycloneDX spec version**             | `1.6`                                                               | `1.7`                                                                                                     |
| **Product BOM + `formulation[]` MBOM** | Toolchain-only `components[]`                                       | Merges `trivy fs` runtime `components[]` with toolchain `formulation[]` (default)                         |
| **Transitive sidecar lockfiles**       | No (`mise`-configured tools only)                                   | Yes (`aube-lock.yaml`, `uv.lock`, `pnpm-lock.yaml`, `Cargo.lock`) + SHA-256 verify                        |
| **Vulnerability & license scanning**   | No (SBOM emission only)                                             | Yes (`scan`: `repo`, `toolchain`, and opt-in `gobinary` tiers)                                            |
| **Runtime `mise` / `mise trust`**      | Required (`mise` evaluates workspace; untrusted omits lock URLs)    | Not required for `sbom` or `scan` Tiers 1–2 (pure-filesystem)                                             |
| **Global / monorepo `mise` context**   | Yes (native `mise` config & `--monorepo`, `--no-global` to exclude) | Repository-scoped configs/lockfiles (`--include-local` opt-in)                                            |
| **PURL, `vcs`, `attestation`, redact** | Built-in (`packslip` & core subset; omits `core:rust` / `http:`)    | Aligned ecosystem PURLs (`#cmd/` & `ubi:` preserved; `core:*` generic), `vcs`, SLSA `attestation`, redact |

**When to use which:**

- **Use native `mise sbom`** when you already run `mise >= v2026.12.9` in a
  trusted environment and only need a quick CycloneDX 1.6 list of configured
  tools (including global configs or `--monorepo` layouts) without product BOM
  merging, sidecar transitive graphs, or Trivy scanning.
- **Use `trivy-plugin-mise`** when you want a complete CycloneDX 1.7 product
  SBOM keeping developer tools isolated under `formulation[]`, transitive
  dependencies extracted from `.mise/locks/`, multi-tier vulnerability and
  license scanning via `trivy`, or pure-filesystem SBOM generation in CI/CD
  pipelines where `mise` is absent or `mise trust` should not run.

---

## Scanning Tiers & Configuration

`trivy-plugin-mise scan` (or bare `trivy-plugin-mise` / `trivy mise`) runs up to
three distinct scanning tiers. Tier progress headers (`==> ...`) and the final
summary line (`==> Scan summary: repo=..., toolchain=..., gobinary=... -> ...`)
are written to **`stderr`** so `stdout` stays clean for piped or
machine-readable Trivy output, and are suppressed when `-q` / `--quiet` is
passed. If any enabled tier detects unaccepted findings, `scan` exits with
`--exit-code` (default `1`).

### The Three Scan Tiers

| Tier               | Default State | Underlying Trivy Command                                                    | Scanners                              | Purpose                                                                                                                                                                                                                       |
| ------------------ | ------------- | --------------------------------------------------------------------------- | ------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. `repo`**      | **Enabled**   | `trivy fs --scanners <SCANNERS> --skip-dirs <sidecar-locks>... <TARGET>`    | `vuln,license` (`--scanners` default) | Scans shipped repository manifests and lockfiles for both CVEs and license policy compliance (customizable via `--scanners`), skipping all discovered sidecar lock directories (`.config/mise/locks/`, `.mise/locks/`, etc.). |
| **2. `toolchain`** | **Enabled**   | `trivy fs --scanners vuln <materialized-sidecar-workspace>`                 | `vuln` only                           | Verifies SHA-256 digests, materializes active sidecar lockfiles (`aube-lock.yaml` -> `pnpm-lock.yaml`, `uv.lock`, etc.), and scans tool dependencies for CVEs. Skipped if no active sidecars exist or `--repo-only` is set.   |
| **3. `gobinary`**  | **Opt-in**    | `trivy rootfs --scanners vuln <active-mise-install-path>` (per active tool) | `vuln` only                           | Enabled with `--include-gobinary` (unless `--repo-only` is set). Runs `mise ls --json` in `<TARGET>` and scans every installed, active tool directory (catching Go stdlib/module CVEs compiled into prebuilt CLI binaries).   |

### Automatic Discovery of `trivy.yaml`, `.trivyignore.yaml`, and `.trivyignore`

Unless overridden via `-c` / `--config <PATH>` or `--ignorefile <PATH>`,
`trivy-plugin-mise scan` automatically discovers configuration and ignore files
in `<TARGET>` and forwards them to every Trivy invocation across all active
tiers:

- **Config file (`-c, --config`):** Uses `<TARGET>/trivy.yaml` when it exists as
  a file.
- **Ignore file (`--ignorefile`):** Checks `<TARGET>/.trivyignore.yaml` first,
  and falls back to `<TARGET>/.trivyignore` when `.trivyignore.yaml` is absent
  and `<TARGET>/.trivyignore` exists as a file.

#### Example `trivy.yaml`

```yaml
exit-code: 1
ignorefile: .trivyignore.yaml

severity:
  - UNKNOWN
  - MEDIUM
  - HIGH
  - CRITICAL

scan:
  scanners:
    - vuln
    - license
```

#### Example `.trivyignore.yaml`

```yaml
vulnerabilities:
  - id: CVE-2026-1234
    statement: "Dev-only CLI dependency; not reachable in non-interactive runs."
    expired_at: 2026-12-31
    purls:
      - "pkg:npm/example-pkg"

licenses:
  - id: MPL-2.0
    statement: "Weak copyleft license approved for file-level use."
```

> **Note:** Keep `expired_at` dates unquoted (`YYYY-MM-DD`) in
> `.trivyignore.yaml`, as Trivy's YAML parser rejects quoted date-only strings.

---

## `mise.toml` Tasks & CI Integration

### `mise.toml` Task Recipes

Add `sbom` and `scan` tasks to your repository's `mise.toml`:

```toml
[tools]
trivy = "0.76.2"
"github:WJ44/trivy-plugin-mise" = "1.6.0" # x-release-please-version

[tasks.sbom]
description = "Generate CycloneDX SBOM (sbom.cdx.json)"
run = "trivy-plugin-mise sbom --output sbom.cdx.json"

[tasks.scan]
description = "Scan repository and mise toolchain for CVEs and license compliance"
run = "trivy-plugin-mise scan"
```

Then run locally:

```bash
mise run sbom
mise run scan
```

### GitHub Actions Workflow Example

Below is a copy-pasteable GitHub Actions job that installs `mise` tools,
generates `sbom.cdx.json`, uploads it as a workflow artifact, and gates CI on
`mise run scan` (including a daily scheduled run for newly disclosed CVEs):

```yaml
name: Security Scan

on:
  push:
    branches:
      - main
  pull_request:
  schedule:
    - cron: "0 6 * * *"

jobs:
  scan:
    name: SBOM and security scan
    runs-on: ubuntu-latest
    steps:
      - name: Checkout repository
        uses: actions/checkout@v4

      - name: Install mise tools
        uses: jdx/mise-action@v2
        with:
          cache: true

      - name: Generate CycloneDX SBOM
        run: mise run sbom

      - name: Upload SBOM artifact
        uses: actions/upload-artifact@v4
        with:
          name: sbom.cdx.json
          path: sbom.cdx.json

      - name: Vulnerability and license scan
        run: mise run scan
```
