use std::fmt;

use thiserror::Error;

use crate::mise_lock::LockedTool;

/// Errors produced when mapping a `mise.lock` tool entry to a Package URL (PURL).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PurlError {
    #[error("cannot build PURL for tool `{tool}`: version is empty")]
    EmptyVersion { tool: String },

    #[error("cannot build PURL for tool `{tool}` with backend `{backend}`: {reason}")]
    InvalidBackend {
        tool: String,
        backend: String,
        reason: String,
    },
}

/// Canonical Package URL (`pkg:<type>/...`) representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUrl {
    pub pkg_type: String,
    pub namespace: Option<String>,
    pub name: String,
    pub version: String,
    pub qualifiers: Vec<(String, String)>,
    pub subpath: Option<String>,
}

impl fmt::Display for PackageUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pkg:{}/", self.pkg_type)?;
        if let Some(ns) = &self.namespace {
            write!(f, "{ns}/")?;
        }
        write!(f, "{}@{}", self.name, percent_encode(&self.version))?;
        if !self.qualifiers.is_empty() {
            f.write_str("?")?;
            for (i, (k, v)) in self.qualifiers.iter().enumerate() {
                if i > 0 {
                    f.write_str("&")?;
                }
                write!(f, "{k}={}", percent_encode(v))?;
            }
        }
        if let Some(subpath) = &self.subpath {
            let encoded_subpath = subpath
                .split('/')
                .filter(|seg| !seg.is_empty())
                .map(percent_encode)
                .collect::<Vec<_>>()
                .join("/");
            if !encoded_subpath.is_empty() {
                write!(f, "#{encoded_subpath}")?;
            }
        }
        Ok(())
    }
}

/// Maps a [`LockedTool`] to a canonical [`PackageUrl`].
///
/// When `platform` is `Some(triple)`, any `url` on that platform entry is used
/// as `download_url` for `generic` PURLs (such as `core:` backends).
pub fn tool_to_purl(tool: &LockedTool, platform: Option<&str>) -> Result<PackageUrl, PurlError> {
    let download_url = platform
        .and_then(|plat| tool.platforms.get(plat))
        .and_then(|asset| asset.url.as_deref());

    backend_to_purl(
        tool.effective_backend(),
        &tool.name,
        &tool.version,
        download_url,
    )
}

/// Maps a `mise` backend string, tool name, version, and optional download URL to a [`PackageUrl`].
pub fn backend_to_purl(
    backend: &str,
    tool_name: &str,
    version: &str,
    download_url: Option<&str>,
) -> Result<PackageUrl, PurlError> {
    let version = version.trim();
    if version.is_empty() {
        return Err(PurlError::EmptyVersion {
            tool: tool_name.to_string(),
        });
    }

    if let Some(pkg) = backend.strip_prefix("npm:") {
        return map_npm(pkg, tool_name, backend, version);
    }

    if let Some(pkg) = backend
        .strip_prefix("pipx:")
        .or_else(|| backend.strip_prefix("python:"))
    {
        return map_pypi(pkg, tool_name, backend, version);
    }

    if let Some(crate_name) = backend.strip_prefix("cargo:") {
        let name = crate_name.trim();
        if name.is_empty() {
            return Err(PurlError::InvalidBackend {
                tool: tool_name.to_string(),
                backend: backend.to_string(),
                reason: "cargo crate name is empty".to_string(),
            });
        }
        return Ok(PackageUrl {
            pkg_type: "cargo".to_string(),
            namespace: None,
            name: name.to_string(),
            version: version.to_string(),
            qualifiers: Vec::new(),
            subpath: None,
        });
    }

    if let Some(gem_name) = backend.strip_prefix("gem:") {
        return map_registry_package("gem", gem_name, tool_name, backend, version, "gem");
    }

    if let Some(dotnet_name) = backend.strip_prefix("dotnet:") {
        return map_registry_package("nuget", dotnet_name, tool_name, backend, version, "dotnet");
    }

    if let Some(repo) = backend
        .strip_prefix("aqua:")
        .or_else(|| backend.strip_prefix("github:"))
        .or_else(|| backend.strip_prefix("ubi:"))
    {
        return map_github(repo, tool_name, backend, version, download_url);
    }

    if let Some(repo) = backend.strip_prefix("gitlab:") {
        return map_gitlab(repo, tool_name, backend, version);
    }

    if let Some(module) = backend.strip_prefix("go:") {
        return map_golang(module, tool_name, backend, version);
    }

    let generic_name = backend
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(tool_name)
        .trim();
    if generic_name.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "tool name is empty".to_string(),
        });
    }

    let mut qualifiers = Vec::new();
    if let Some(url) = download_url
        .map(redact_url_credentials)
        .filter(|u| !u.is_empty())
    {
        qualifiers.push(("download_url".to_string(), url));
    }

    Ok(PackageUrl {
        pkg_type: "generic".to_string(),
        namespace: None,
        name: percent_encode(generic_name),
        version: version.to_string(),
        qualifiers,
        subpath: None,
    })
}

fn map_npm(
    pkg: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
) -> Result<PackageUrl, PurlError> {
    let pkg = pkg.trim();
    if pkg.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "npm package name is empty".to_string(),
        });
    }

    if let Some(scoped) = pkg.strip_prefix('@') {
        let Some((scope, name)) = scoped.split_once('/') else {
            return Err(PurlError::InvalidBackend {
                tool: tool_name.to_string(),
                backend: backend.to_string(),
                reason: "scoped npm package must be in `@scope/name` format".to_string(),
            });
        };
        if scope.is_empty() || name.is_empty() || name.contains('/') {
            return Err(PurlError::InvalidBackend {
                tool: tool_name.to_string(),
                backend: backend.to_string(),
                reason: "invalid scoped npm package name".to_string(),
            });
        }
        return Ok(PackageUrl {
            pkg_type: "npm".to_string(),
            namespace: Some(format!("%40{}", scope.to_ascii_lowercase())),
            name: name.to_ascii_lowercase(),
            version: version.to_string(),
            qualifiers: Vec::new(),
            subpath: None,
        });
    }

    if pkg.contains('/') {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "unscoped npm package must not contain `/`".to_string(),
        });
    }

    Ok(PackageUrl {
        pkg_type: "npm".to_string(),
        namespace: None,
        name: pkg.to_ascii_lowercase(),
        version: version.to_string(),
        qualifiers: Vec::new(),
        subpath: None,
    })
}

fn map_pypi(
    pkg: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
) -> Result<PackageUrl, PurlError> {
    let pkg = pkg.trim();
    if pkg.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "pypi package name is empty".to_string(),
        });
    }

    let normalized = pkg.to_ascii_lowercase().replace('_', "-");
    Ok(PackageUrl {
        pkg_type: "pypi".to_string(),
        namespace: None,
        name: normalized,
        version: version.to_string(),
        qualifiers: Vec::new(),
        subpath: None,
    })
}

fn map_registry_package(
    pkg_type: &str,
    raw_name: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
    ecosystem_label: &str,
) -> Result<PackageUrl, PurlError> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: format!("{ecosystem_label} package name is empty"),
        });
    }
    if name.contains('/') || name.chars().any(char::is_whitespace) {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: format!("invalid {ecosystem_label} package name `{name}`"),
        });
    }

    Ok(PackageUrl {
        pkg_type: pkg_type.to_string(),
        namespace: None,
        name: percent_encode(name),
        version: version.to_string(),
        qualifiers: Vec::new(),
        subpath: None,
    })
}

/// Parses a forge repository slug (`owner/repo[/subpath]`) into `(owner, repo, subpath)`.
pub(crate) fn parse_forge_repo(repo: &str) -> Option<(&str, &str, Option<&str>)> {
    let trimmed = repo.trim();
    if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return None;
    }

    let mut parts = trimmed.splitn(3, '/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    let subpath = parts.next().filter(|s| !s.is_empty());

    if owner.is_empty()
        || name.is_empty()
        || owner.chars().any(char::is_whitespace)
        || name.chars().any(char::is_whitespace)
    {
        return None;
    }

    Some((owner, name, subpath))
}

fn map_github(
    repo: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
    download_url: Option<&str>,
) -> Result<PackageUrl, PurlError> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "repository slug is empty".to_string(),
        });
    }

    // `ubi:` can occasionally reference an arbitrary URL rather than `owner/repo`.
    if repo.starts_with("http://") || repo.starts_with("https://") {
        let raw_url = download_url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or(repo);
        let url = redact_url_credentials(raw_url);
        let qualifiers = if url.is_empty() {
            Vec::new()
        } else {
            vec![("download_url".to_string(), url)]
        };
        return Ok(PackageUrl {
            pkg_type: "generic".to_string(),
            namespace: None,
            name: percent_encode(tool_name),
            version: version.to_string(),
            qualifiers,
            subpath: None,
        });
    }

    let Some((owner, name, subpath)) = parse_forge_repo(repo) else {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "expected `owner/repo` format".to_string(),
        });
    };

    Ok(PackageUrl {
        pkg_type: "github".to_string(),
        namespace: Some(owner.to_ascii_lowercase()),
        name: name.to_ascii_lowercase(),
        version: version.to_string(),
        qualifiers: Vec::new(),
        subpath: subpath.map(str::to_string),
    })
}

fn map_gitlab(
    repo: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
) -> Result<PackageUrl, PurlError> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "gitlab repository slug is empty".to_string(),
        });
    }

    let Some((owner, name, subpath)) = parse_forge_repo(repo) else {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "expected `owner/repo` format".to_string(),
        });
    };

    let vcs_url = format!("https://gitlab.com/{owner}/{name}");
    Ok(PackageUrl {
        pkg_type: "generic".to_string(),
        namespace: None,
        name: percent_encode(name),
        version: version.to_string(),
        qualifiers: vec![("vcs_url".to_string(), vcs_url)],
        subpath: subpath.map(str::to_string),
    })
}

fn map_golang(
    module: &str,
    tool_name: &str,
    backend: &str,
    version: &str,
) -> Result<PackageUrl, PurlError> {
    let trimmed = module.trim();
    if trimmed.is_empty() {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: "go module path is empty".to_string(),
        });
    }

    if trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.split('/').any(str::is_empty)
    {
        return Err(PurlError::InvalidBackend {
            tool: tool_name.to_string(),
            backend: backend.to_string(),
            reason: format!("invalid go module path `{trimmed}`"),
        });
    }

    let (module_path, subpath) = match trimmed.rsplit_once("/cmd/") {
        Some((mod_part, rest)) => (mod_part, Some(format!("cmd/{rest}"))),
        None => (trimmed, None),
    };

    let (namespace, name) = match module_path.rsplit_once('/') {
        Some((ns, n)) if !ns.is_empty() && !n.is_empty() => (Some(ns.to_string()), n.to_string()),
        _ => (None, module_path.to_string()),
    };

    Ok(PackageUrl {
        pkg_type: "golang".to_string(),
        namespace,
        name,
        version: version.to_string(),
        qualifiers: Vec::new(),
        subpath,
    })
}

/// Strips embedded URL userinfo (`user:pass@`) and sensitive query parameters
/// case-insensitively while preserving non-sensitive query parameters and fragments.
#[must_use]
pub fn redact_url_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let (before_frag, fragment) = match trimmed.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (trimmed, None),
    };
    let (base, query) = match before_frag.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (before_frag, None),
    };

    let sanitized_base = if let Some((scheme, rest)) = base.split_once("://")
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        let (authority, path) = match rest.split_once('/') {
            Some((auth, p)) => (auth, Some(p)),
            None => (rest, None),
        };
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        match path {
            Some(p) => format!("{scheme}://{host}/{p}"),
            None => format!("{scheme}://{host}"),
        }
    } else {
        base.to_string()
    };

    let mut out = sanitized_base;
    if let Some(q) = query {
        let kept: Vec<&str> = q
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter(|pair| {
                let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
                !is_sensitive_query_param(key)
            })
            .collect();
        if !kept.is_empty() {
            out.push('?');
            out.push_str(&kept.join("&"));
        }
    }
    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(frag);
    }
    out
}

fn is_sensitive_query_param(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "token"
            | "access_token"
            | "auth"
            | "authorization"
            | "key"
            | "api_key"
            | "apikey"
            | "sig"
            | "signature"
            | "password"
            | "passwd"
            | "secret"
            | "client_secret"
            | "private_token"
            | "job_token"
            | "id_token"
            | "refresh_token"
            | "session_token"
            | "x-amz-signature"
            | "x-amz-credential"
            | "x-amz-security-token"
            | "awsaccesskeyid"
            | "x-goog-signature"
            | "x-goog-credential"
    )
}

/// Percent-encodes a string according to RFC 3986 unreserved characters (`A-Za-z0-9-._~`).
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0f));
        }
    }
    out
}

fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_supported_backends_to_purls() {
        assert_eq!(
            backend_to_purl("npm:prettier", "npm:prettier", "3.9.10", None)
                .unwrap()
                .to_string(),
            "pkg:npm/prettier@3.9.10"
        );
        assert_eq!(
            backend_to_purl("npm:@commitlint/cli", "npm:@commitlint/cli", "21.2.4", None)
                .unwrap()
                .to_string(),
            "pkg:npm/%40commitlint/cli@21.2.4"
        );
        assert_eq!(
            backend_to_purl("pipx:black", "black", "25.1.0", None)
                .unwrap()
                .to_string(),
            "pkg:pypi/black@25.1.0"
        );
        assert_eq!(
            backend_to_purl("pipx:my_tool", "my_tool", "1.2.3", None)
                .unwrap()
                .to_string(),
            "pkg:pypi/my-tool@1.2.3"
        );
        assert_eq!(
            backend_to_purl("cargo:ripgrep", "ripgrep", "14.1.1", None)
                .unwrap()
                .to_string(),
            "pkg:cargo/ripgrep@14.1.1"
        );
        assert_eq!(
            backend_to_purl("aqua:evilmartians/lefthook", "lefthook", "2.2.2", None)
                .unwrap()
                .to_string(),
            "pkg:github/evilmartians/lefthook@2.2.2"
        );
        assert_eq!(
            backend_to_purl("github:cli/cli", "gh", "2.67.0", None)
                .unwrap()
                .to_string(),
            "pkg:github/cli/cli@2.67.0"
        );
        assert_eq!(
            backend_to_purl("ubi:sharkdp/bat", "bat", "0.25.0", None)
                .unwrap()
                .to_string(),
            "pkg:github/sharkdp/bat@0.25.0"
        );
        assert_eq!(
            backend_to_purl(
                "core:node",
                "node",
                "26.13.1",
                Some("https://nodejs.org/dist/v26.13.1/node-v26.13.1-linux-x64.tar.gz")
            )
            .unwrap()
            .to_string(),
            "pkg:generic/node@26.13.1?download_url=https%3A%2F%2Fnodejs.org%2Fdist%2Fv26.13.1%2Fnode-v26.13.1-linux-x64.tar.gz"
        );
        assert_eq!(
            backend_to_purl("core:rust", "rust", "1.100.0", None)
                .unwrap()
                .to_string(),
            "pkg:generic/rust@1.100.0"
        );
    }

    #[test]
    fn maps_aqua_subpath() {
        assert_eq!(
            backend_to_purl(
                "aqua:kubernetes/kubernetes/kubectl",
                "kubectl",
                "1.32.0",
                None
            )
            .unwrap()
            .to_string(),
            "pkg:github/kubernetes/kubernetes@1.32.0#kubectl"
        );
        assert_eq!(
            backend_to_purl("aqua:owner/repo/cmd/my tool", "my-tool", "1.0.0", None)
                .unwrap()
                .to_string(),
            "pkg:github/owner/repo@1.0.0#cmd/my%20tool"
        );
    }

    #[test]
    fn maps_gem_dotnet_gitlab_and_go_cmd_backends() {
        assert_eq!(
            backend_to_purl("gem:rubocop", "gem:rubocop", "1.75.0", None)
                .unwrap()
                .to_string(),
            "pkg:gem/rubocop@1.75.0"
        );
        assert_eq!(
            backend_to_purl("gem:active_support", "active_support", "8.0.0", None)
                .unwrap()
                .to_string(),
            "pkg:gem/active_support@8.0.0"
        );
        assert_eq!(
            backend_to_purl("dotnet:dotnet-ef", "dotnet:dotnet-ef", "9.0.0", None)
                .unwrap()
                .to_string(),
            "pkg:nuget/dotnet-ef@9.0.0"
        );
        assert_eq!(
            backend_to_purl(
                "dotnet:Microsoft.EntityFrameworkCore.Design",
                "ef",
                "9.0.1",
                None
            )
            .unwrap()
            .to_string(),
            "pkg:nuget/Microsoft.EntityFrameworkCore.Design@9.0.1"
        );
        assert_eq!(
            backend_to_purl("gitlab:inkscape/inkscape", "inkscape", "1.4.0", None)
                .unwrap()
                .to_string(),
            "pkg:generic/inkscape@1.4.0?vcs_url=https%3A%2F%2Fgitlab.com%2Finkscape%2Finkscape"
        );
        assert_eq!(
            backend_to_purl(
                "gitlab:MyOrg/MyTool/bin/my cli",
                "my-cli",
                "2.1.0",
                Some("https://gitlab.com/MyOrg/MyTool/-/releases/v2.1.0/downloads/my-cli.tar.gz")
            )
            .unwrap()
            .to_string(),
            "pkg:generic/MyTool@2.1.0?vcs_url=https%3A%2F%2Fgitlab.com%2FMyOrg%2FMyTool#bin/my%20cli"
        );
        assert_eq!(
            backend_to_purl("go:github.com/foo/bar/cmd/baz", "baz", "1.2.3", None)
                .unwrap()
                .to_string(),
            "pkg:golang/github.com/foo/bar@1.2.3#cmd/baz"
        );
        assert_eq!(
            backend_to_purl("go:mvdan.cc/sh/v3/cmd/shfmt", "shfmt", "3.11.0", None)
                .unwrap()
                .to_string(),
            "pkg:golang/mvdan.cc/sh/v3@3.11.0#cmd/shfmt"
        );
        assert_eq!(
            backend_to_purl("go:github.com/cmd/foo/cmd/bar/sub", "bar", "0.9.0", None)
                .unwrap()
                .to_string(),
            "pkg:golang/github.com/cmd/foo@0.9.0#cmd/bar/sub"
        );
        assert_eq!(
            backend_to_purl("go:github.com/junegunn/fzf", "fzf", "0.60.0", None)
                .unwrap()
                .to_string(),
            "pkg:golang/github.com/junegunn/fzf@0.60.0"
        );
        assert_eq!(
            backend_to_purl("go:gotest", "gotest", "1.0.0", None)
                .unwrap()
                .to_string(),
            "pkg:golang/gotest@1.0.0"
        );
    }

    #[test]
    fn rejects_malformed_backend_inputs() {
        let invalid_cases = [
            ("gem:", "gem"),
            ("gem:   ", "gem"),
            ("gem:org/repo", "gem"),
            ("gem:bad name", "gem"),
            ("dotnet:", "dotnet"),
            ("dotnet:   ", "dotnet"),
            ("dotnet:org/pkg", "dotnet"),
            ("dotnet:bad name", "dotnet"),
            ("gitlab:", "gitlab"),
            ("gitlab:onlyowner", "gitlab"),
            ("gitlab:/repo", "gitlab"),
            ("gitlab:owner/", "gitlab"),
            ("gitlab:owner//repo", "gitlab"),
            ("gitlab:owner name/repo", "gitlab"),
            ("gitlab:https://gitlab.com/owner/repo", "gitlab"),
            ("go:", "go"),
            ("go:   ", "go"),
            ("go:/github.com/foo/bar", "go"),
            ("go:github.com/foo/bar/", "go"),
            ("go:github.com/foo/bar/cmd/", "go"),
            ("go:github.com//bar", "go"),
            ("go:github.com/foo bar", "go"),
        ];

        for (backend, tool_name) in invalid_cases {
            let err = backend_to_purl(backend, tool_name, "1.0.0", None).unwrap_err();
            assert!(
                matches!(err, PurlError::InvalidBackend { .. }),
                "expected InvalidBackend for `{backend}`, got {err:?}"
            );
        }
    }

    #[test]
    fn redacts_credentials_in_urls_and_generic_download_url_purls() {
        assert_eq!(
            redact_url_credentials(
                "https://user:secret@downloads.example.com:8443/tools/pkg.tar.gz?version=1.2&token=abc&X-Amz-Signature=sig123&X-Amz-Credential=cred&X-Amz-Security-Token=st&arch=x64#sha256"
            ),
            "https://downloads.example.com:8443/tools/pkg.tar.gz?version=1.2&arch=x64#sha256"
        );
        assert_eq!(
            redact_url_credentials(
                "https://ghp_token@artifacts.example.com/file.zip?ACCESS_TOKEN=a&Api_Key=b&APIKEY=c&Auth=d&Key=e&Sig=f&Signature=g&Password=h&Secret=i"
            ),
            "https://artifacts.example.com/file.zip"
        );
        assert_eq!(
            redact_url_credentials("https://token@example.com?token=only&keep=yes"),
            "https://example.com?keep=yes"
        );
        assert_eq!(
            redact_url_credentials(
                "https://example.com/tool.tgz?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=deadbeef"
            ),
            "https://example.com/tool.tgz?X-Amz-Algorithm=AWS4-HMAC-SHA256"
        );

        let generic_purl = backend_to_purl(
            "core:node",
            "node",
            "26.13.1",
            Some("https://user:pass@nodejs.org/dist/node.tar.gz?token=secret&mirror=eu"),
        )
        .unwrap()
        .to_string();
        assert_eq!(
            generic_purl,
            "pkg:generic/node@26.13.1?download_url=https%3A%2F%2Fnodejs.org%2Fdist%2Fnode.tar.gz%3Fmirror%3Deu"
        );

        let ubi_url_purl = backend_to_purl(
            "ubi:https://user:pass@example.com/tool.tar.gz?api_key=secret&os=linux",
            "tool",
            "1.0.0",
            None,
        )
        .unwrap()
        .to_string();
        assert_eq!(
            ubi_url_purl,
            "pkg:generic/tool@1.0.0?download_url=https%3A%2F%2Fexample.com%2Ftool.tar.gz%3Fos%3Dlinux"
        );
    }
}
