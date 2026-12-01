use std::collections::BTreeSet;

use serde::Serialize;

use crate::mise_lock::{LockedTool, MiseLock, PlatformAsset};
use crate::purl::{PurlError, tool_to_purl};

/// CycloneDX component scope (`required`, `optional`, or `excluded`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CycloneDxScope {
    Required,
    Optional,
    Excluded,
}

/// Structured CycloneDX component representation for a locked `mise` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxComponent {
    #[serde(rename = "bom-ref")]
    pub bom_ref: String,
    #[serde(rename = "type")]
    pub component_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<CycloneDxScope>,
    pub purl: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<CycloneDxHash>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub external_references: Vec<CycloneDxExternalReference>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<CycloneDxProperty>,
}

/// CycloneDX cryptographic hash entry (`alg` + hex `content`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycloneDxHash {
    pub alg: String,
    pub content: String,
}

/// CycloneDX external reference entry (for example distribution download URLs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycloneDxExternalReference {
    #[serde(rename = "type")]
    pub ref_type: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<CycloneDxHash>,
}

/// CycloneDX key-value property entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CycloneDxProperty {
    pub name: String,
    pub value: String,
}

/// Normalizes all tool entries in a [`MiseLock`] into [`CycloneDxComponent`]s.
///
/// When `target_platform` is `Some(triple)`, platform-specific `hashes`,
/// `download_url` PURL qualifiers, and top-level `mise:provenance` are derived
/// from that platform. When `None`, all platform metadata is still recorded in
/// `properties` and `external_references`, and `mise:provenance` is set if all
/// provenance-bearing platforms agree on a single provenance type.
pub fn normalize_lock(
    lock: &MiseLock,
    target_platform: Option<&str>,
) -> Result<Vec<CycloneDxComponent>, PurlError> {
    normalize_tools(lock.iter_tools(), target_platform)
}

/// Normalizes an iterator of [`LockedTool`] entries into [`CycloneDxComponent`]s.
pub fn normalize_tools<'a>(
    tools: impl IntoIterator<Item = &'a LockedTool>,
    target_platform: Option<&str>,
) -> Result<Vec<CycloneDxComponent>, PurlError> {
    tools
        .into_iter()
        .map(|tool| normalize_tool(tool, target_platform))
        .collect()
}

/// Normalizes a single [`LockedTool`] into a [`CycloneDxComponent`].
pub fn normalize_tool(
    tool: &LockedTool,
    target_platform: Option<&str>,
) -> Result<CycloneDxComponent, PurlError> {
    let purl = tool_to_purl(tool, target_platform)?.to_string();
    let backend = tool.effective_backend();
    let (group, display_name) = derive_coordinates(tool);

    let mut properties = vec![
        CycloneDxProperty {
            name: "mise:tool".to_string(),
            value: tool.name.clone(),
        },
        CycloneDxProperty {
            name: "mise:backend".to_string(),
            value: backend.to_string(),
        },
    ];

    if let Some(provenance) = resolve_provenance(tool, target_platform) {
        properties.push(CycloneDxProperty {
            name: "mise:provenance".to_string(),
            value: provenance,
        });
    }

    if let Some(pkg_provenance) = &tool.provenance {
        properties.push(CycloneDxProperty {
            name: "mise:provenance:repository".to_string(),
            value: pkg_provenance.repository.clone(),
        });
    }

    for (sidecar_name, sidecar) in &tool.sidecars {
        properties.push(CycloneDxProperty {
            name: format!("mise:{sidecar_name}:path"),
            value: sidecar.path.clone(),
        });
        if let Some(digest) = &sidecar.digest {
            properties.push(CycloneDxProperty {
                name: format!("mise:{sidecar_name}:digest"),
                value: digest.clone(),
            });
        }
    }

    let mut hashes = Vec::new();
    let mut external_references = Vec::new();

    if let Some(plat) = target_platform {
        if let Some(asset) = tool.platforms.get(plat) {
            if let Some(checksum) = &asset.checksum
                && let Some(hash) = parse_checksum_to_hash(checksum)
            {
                hashes.push(hash);
            }
            push_platform_metadata(plat, asset, &mut properties, &mut external_references);
        }
    } else {
        for (plat, asset) in &tool.platforms {
            push_platform_metadata(plat, asset, &mut properties, &mut external_references);
        }
    }

    Ok(CycloneDxComponent {
        bom_ref: purl.clone(),
        component_type: "application".to_string(),
        group,
        name: display_name,
        version: tool.version.clone(),
        // `mise` tools are build/dev/lint/test toolchain components rather than shipped runtime code.
        scope: Some(CycloneDxScope::Excluded),
        purl,
        hashes,
        external_references,
        properties,
    })
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn strip_backend_prefix(value: &str) -> &str {
    let trimmed = value.trim();
    if is_http_url(trimmed) {
        return trimmed;
    }
    trimmed
        .split_once(':')
        .map(|(_, rest)| rest.trim())
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed)
}

fn split_namespace_tail(path: &str) -> (Option<String>, String) {
    let trimmed = path.trim().trim_matches('/');
    match trimmed.rsplit_once('/') {
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() => {
            (Some(ns.to_string()), name.to_string())
        }
        _ => (None, trimmed.to_string()),
    }
}

fn derive_coordinates(tool: &LockedTool) -> (Option<String>, String) {
    let backend = tool.effective_backend().trim();

    if let Some(pkg) = backend.strip_prefix("npm:") {
        let pkg = pkg.trim();
        if let Some(scoped) = pkg.strip_prefix('@')
            && let Some((scope, name)) = scoped.split_once('/')
            && !scope.is_empty()
            && !name.is_empty()
        {
            return (Some(format!("@{scope}")), name.to_string());
        }
        return (None, pkg.to_string());
    }

    if let Some(repo) = backend
        .strip_prefix("aqua:")
        .or_else(|| backend.strip_prefix("github:"))
        .or_else(|| backend.strip_prefix("ubi:"))
    {
        let repo = repo.trim();
        if is_http_url(repo) {
            return (None, strip_backend_prefix(&tool.name).to_string());
        }
        let mut parts = repo.trim_matches('/').splitn(3, '/');
        let owner = parts.next().unwrap_or_default();
        let name = parts.next().unwrap_or_default();
        if !owner.is_empty() && !name.is_empty() {
            return (Some(owner.to_string()), name.to_string());
        }
        return (None, repo.to_string());
    }

    if let Some(module) = backend.strip_prefix("go:") {
        return split_namespace_tail(module);
    }

    if let Some(pkg) = backend
        .strip_prefix("cargo:")
        .or_else(|| backend.strip_prefix("pipx:"))
        .or_else(|| backend.strip_prefix("python:"))
        .or_else(|| backend.strip_prefix("core:"))
    {
        let pkg = pkg.trim();
        if !pkg.is_empty() {
            return (None, pkg.to_string());
        }
        return (None, strip_backend_prefix(&tool.name).to_string());
    }

    if is_http_url(backend) {
        return (None, strip_backend_prefix(&tool.name).to_string());
    }

    let rest = backend
        .split_once(':')
        .map(|(_, r)| r.trim())
        .unwrap_or(backend);
    if rest.is_empty() || is_http_url(rest) {
        return (None, strip_backend_prefix(&tool.name).to_string());
    }

    split_namespace_tail(rest)
}

/// Parses a `mise.lock` checksum string (e.g. `"sha256:abcdef..."`) into a [`CycloneDxHash`].
pub fn parse_checksum_to_hash(checksum: &str) -> Option<CycloneDxHash> {
    let (alg_raw, digest) = checksum.split_once(':')?;
    let digest = digest.trim();
    if digest.is_empty() {
        return None;
    }

    let alg = match alg_raw.trim().to_ascii_lowercase().as_str() {
        "sha256" => "SHA-256",
        "sha384" => "SHA-384",
        "sha512" => "SHA-512",
        "sha1" => "SHA-1",
        "md5" => "MD5",
        _ => return None,
    };

    Some(CycloneDxHash {
        alg: alg.to_string(),
        content: digest.to_string(),
    })
}

fn resolve_provenance(tool: &LockedTool, target_platform: Option<&str>) -> Option<String> {
    if let Some(plat) = target_platform {
        return tool
            .platforms
            .get(plat)
            .and_then(|asset| asset.provenance.clone());
    }

    let unique: BTreeSet<&str> = tool
        .platforms
        .values()
        .filter_map(|asset| asset.provenance.as_deref())
        .collect();

    if unique.len() == 1 {
        unique.into_iter().next().map(str::to_string)
    } else {
        None
    }
}

fn push_platform_metadata(
    platform: &str,
    asset: &PlatformAsset,
    properties: &mut Vec<CycloneDxProperty>,
    external_references: &mut Vec<CycloneDxExternalReference>,
) {
    if let Some(checksum) = &asset.checksum {
        properties.push(CycloneDxProperty {
            name: format!("mise:platform:{platform}:checksum"),
            value: checksum.clone(),
        });
    }
    if let Some(url) = &asset.url {
        properties.push(CycloneDxProperty {
            name: format!("mise:platform:{platform}:url"),
            value: url.clone(),
        });
        let hashes = asset
            .checksum
            .as_deref()
            .and_then(parse_checksum_to_hash)
            .into_iter()
            .collect();
        external_references.push(CycloneDxExternalReference {
            ref_type: "distribution".to_string(),
            url: url.clone(),
            comment: Some(format!("Platform {platform} download")),
            hashes,
        });
    }
    if let Some(provenance) = &asset.provenance {
        properties.push(CycloneDxProperty {
            name: format!("mise:platform:{platform}:provenance"),
            value: provenance.clone(),
        });
    }
    if let Some(source) = &asset.checksum_source {
        properties.push(CycloneDxProperty {
            name: format!("mise:platform:{platform}:checksum_source"),
            value: source.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn make_tool(name: &str, backend: Option<&str>) -> LockedTool {
        LockedTool {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            backend: backend.map(str::to_string),
            specifiers: vec!["1.0.0".to_string()],
            options: BTreeMap::new(),
            provenance: None,
            sidecars: BTreeMap::new(),
            platforms: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_sha256_checksum_to_cyclonedx_hash() {
        let hash = parse_checksum_to_hash(
            "sha256:2b8d7fd52771f26d7a50260ef10cd6fe704d66f60102e566362b84da09884ab7",
        )
        .unwrap();
        assert_eq!(hash.alg, "SHA-256");
        assert_eq!(
            hash.content,
            "2b8d7fd52771f26d7a50260ef10cd6fe704d66f60102e566362b84da09884ab7"
        );
    }

    #[test]
    fn splits_group_and_name_and_strips_backend_prefixes() {
        let cases = [
            (
                "aqua:rvben/rumdl",
                Some("aqua:rvben/rumdl"),
                Some("rvben"),
                "rumdl",
            ),
            (
                "kubectl",
                Some("aqua:kubernetes/kubernetes/kubectl"),
                Some("kubernetes"),
                "kubernetes",
            ),
            ("shfmt", Some("aqua:mvdan/sh"), Some("mvdan"), "sh"),
            (
                "github:WJ44/trivy-plugin-mise",
                Some("github:WJ44/trivy-plugin-mise"),
                Some("WJ44"),
                "trivy-plugin-mise",
            ),
            (
                "ubi:sharkdp/bat",
                Some("ubi:sharkdp/bat"),
                Some("sharkdp"),
                "bat",
            ),
            (
                "tool",
                Some("ubi:https://example.com/tool.tar.gz"),
                None,
                "tool",
            ),
            (
                "npm:@commitlint/cli",
                Some("npm:@commitlint/cli"),
                Some("@commitlint"),
                "cli",
            ),
            ("npm:prettier", Some("npm:prettier"), None, "prettier"),
            (
                "go:mvdan.cc/sh/v3/cmd/shfmt",
                Some("go:mvdan.cc/sh/v3/cmd/shfmt"),
                Some("mvdan.cc/sh/v3/cmd"),
                "shfmt",
            ),
            ("go:gotest", Some("go:gotest"), None, "gotest"),
            ("cargo:ripgrep", Some("cargo:ripgrep"), None, "ripgrep"),
            ("pipx:black", Some("pipx:black"), None, "black"),
            ("python:ansible", Some("python:ansible"), None, "ansible"),
            ("core:node", Some("core:node"), None, "node"),
            (
                "vfox:mise-plugins/vfox-cmake",
                Some("vfox:mise-plugins/vfox-cmake"),
                Some("mise-plugins"),
                "vfox-cmake",
            ),
            ("asdf:jq", Some("asdf:jq"), None, "jq"),
            ("mytool", None, None, "mytool"),
        ];

        for (tool_name, backend, expected_group, expected_name) in cases {
            let tool = make_tool(tool_name, backend);
            let component = normalize_tool(&tool, None).expect("normalize_tool should succeed");
            assert_eq!(
                component.group.as_deref(),
                expected_group,
                "group mismatch for {tool_name} ({backend:?})"
            );
            assert_eq!(
                component.name, expected_name,
                "name mismatch for {tool_name} ({backend:?})"
            );
            assert_eq!(component.scope, Some(CycloneDxScope::Excluded));
        }
    }

    #[test]
    fn populates_external_reference_hashes_from_platform_checksums() {
        let mut tool = make_tool("lefthook", Some("aqua:evilmartians/lefthook"));
        tool.platforms.insert(
            "linux-x64".to_string(),
            PlatformAsset {
                checksum: Some(
                    "sha256:2b8d7fd52771f26d7a50260ef10cd6fe704d66f60102e566362b84da09884ab7"
                        .to_string(),
                ),
                url: Some("https://example.com/lefthook-linux-x64.gz".to_string()),
                ..Default::default()
            },
        );
        tool.platforms.insert(
            "macos-arm64".to_string(),
            PlatformAsset {
                checksum: Some("sha512:abcdef".to_string()),
                url: Some("https://example.com/lefthook-macos-arm64.gz".to_string()),
                ..Default::default()
            },
        );
        tool.platforms.insert(
            "windows-x64".to_string(),
            PlatformAsset {
                checksum: None,
                url: Some("https://example.com/lefthook-windows-x64.zip".to_string()),
                ..Default::default()
            },
        );

        let multi = normalize_tool(&tool, None).expect("multi-platform normalize");
        assert!(multi.hashes.is_empty());
        assert_eq!(multi.external_references.len(), 3);
        assert_eq!(
            multi.external_references[0].hashes,
            vec![CycloneDxHash {
                alg: "SHA-256".to_string(),
                content: "2b8d7fd52771f26d7a50260ef10cd6fe704d66f60102e566362b84da09884ab7"
                    .to_string(),
            }]
        );
        assert_eq!(
            multi.external_references[1].hashes,
            vec![CycloneDxHash {
                alg: "SHA-512".to_string(),
                content: "abcdef".to_string(),
            }]
        );
        assert!(multi.external_references[2].hashes.is_empty());

        let json = serde_json::to_value(&multi).expect("serialize component");
        assert_eq!(json["group"], "evilmartians");
        assert_eq!(json["name"], "lefthook");
        assert_eq!(json["scope"], "excluded");
        assert_eq!(
            json["externalReferences"][0]["hashes"][0],
            serde_json::json!({
                "alg": "SHA-256",
                "content": "2b8d7fd52771f26d7a50260ef10cd6fe704d66f60102e566362b84da09884ab7"
            })
        );
        assert!(json["externalReferences"][2].get("hashes").is_none());

        let single = normalize_tool(&tool, Some("linux-x64")).expect("single-platform normalize");
        assert_eq!(single.hashes.len(), 1);
        assert_eq!(single.external_references.len(), 1);
        assert_eq!(single.external_references[0].hashes, single.hashes);
    }
}
