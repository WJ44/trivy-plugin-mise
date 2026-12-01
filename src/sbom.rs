use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::component::{CycloneDxComponent, normalize_tools};
use crate::mise_config::{
    DiscoveryOptions, MiseConfigError, emit_omitted_tool_warnings, resolve_mise_project,
};
use crate::mise_lock::MiseLockError;
use crate::purl::{PurlError, backend_to_purl};
use crate::sidecar::{
    SidecarError, SidecarOptions, extract_project_sidecar_json_with_args,
    run_trivy_fs_cyclonedx_with_args,
};

const CYCLONEDX_1_7_SCHEMA: &str = "http://cyclonedx.org/schema/bom-1.7.schema.json";
const CYCLONEDX_SPEC_VERSION: &str = "1.7";
const DEFAULT_LIFECYCLE_PHASE: &str = "pre-build";
const MISE_TOOLCHAIN_REF: &str = "mise-toolchain";
const MISE_TOOLCHAIN_WORKFLOW_REF: &str = "workflow:mise-toolchain";
const MISE_TOOLCHAIN_WORKFLOW_NAME: &str = "mise development and build toolchain";
const MISE_TOOLCHAIN_WORKFLOW_DESCRIPTION: &str =
    "Deterministic development and build toolchain pinned in mise.toml and locked in mise.lock";

/// Output mode for `trivy-plugin-mise sbom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum SbomMode {
    /// Combined product SBOM (`components[]`) and mise toolchain MBOM (`formulation[]`).
    #[default]
    Formulation,
    /// Standalone toolchain SBOM with mise tools and transitive packages in top-level `components[]`.
    Components,
}

/// Explicit user overrides for CycloneDX `metadata.component` fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentMetadataOverrides {
    pub name: Option<String>,
    pub version: Option<String>,
    pub supplier: Option<String>,
    pub authors: Vec<String>,
}

/// Options controlling CycloneDX SBOM generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbomOptions {
    pub mode: SbomMode,
    pub target_platform: Option<String>,
    pub verify_digests: bool,
    pub include_local: bool,
    pub mise_configs: Vec<PathBuf>,
    pub mise_locks: Vec<PathBuf>,
    pub component_metadata: ComponentMetadataOverrides,
    pub trivy_args: Vec<String>,
}

impl Default for SbomOptions {
    fn default() -> Self {
        Self {
            mode: SbomMode::Formulation,
            target_platform: None,
            verify_digests: true,
            include_local: false,
            mise_configs: Vec::new(),
            mise_locks: Vec::new(),
            component_metadata: ComponentMetadataOverrides::default(),
            trivy_args: Vec::new(),
        }
    }
}

/// Errors returned while generating or writing a CycloneDX SBOM.
#[derive(Debug, Error)]
pub enum SbomError {
    #[error(transparent)]
    MiseConfig(#[from] MiseConfigError),

    #[error(transparent)]
    MiseLock(#[from] MiseLockError),

    #[error(transparent)]
    Purl(#[from] PurlError),

    #[error(transparent)]
    Sidecar(#[from] SidecarError),

    #[error("filesystem error at `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("unexpected CycloneDX JSON structure: {0}")]
    InvalidBomStructure(String),
}

/// Generates a CycloneDX 1.7 SBOM for `project_root` according to `options`.
pub fn generate_sbom(project_root: &Path, options: &SbomOptions) -> Result<Value, SbomError> {
    let discovery = DiscoveryOptions {
        include_local: options.include_local,
        config_paths: options.mise_configs.clone(),
        lock_paths: options.mise_locks.clone(),
    };
    let project = resolve_mise_project(project_root, &discovery)?;
    emit_omitted_tool_warnings(project_root, &project.omitted_tools);

    let mise_components = normalize_tools(
        project.tools.iter().map(|entry| &entry.tool),
        options.target_platform.as_deref(),
    )?;

    let sidecar_json = extract_project_sidecar_json_with_args(
        project_root,
        &project,
        &SidecarOptions {
            verify_digests: options.verify_digests,
        },
        &options.trivy_args,
    )?;

    let merged = merge_toolchain_bom(&mise_components, &sidecar_json)?;
    let skip_dirs: Vec<&str> = project.skip_dirs.iter().map(String::as_str).collect();
    let derived = derive_component_metadata(project_root);
    let enrichment = MetadataEnrichment {
        project_root,
        derived: &derived,
        overrides: &options.component_metadata,
    };

    match options.mode {
        SbomMode::Formulation => build_formulation_bom(
            project_root,
            merged,
            &skip_dirs,
            &options.trivy_args,
            &enrichment,
        ),
        SbomMode::Components => build_components_bom(merged, &enrichment),
    }
}

/// Writes a CycloneDX JSON document to `output` (or stdout when `None`).
pub fn write_sbom(bom: &Value, output: Option<&Path>) -> Result<(), SbomError> {
    let mut serialized = serde_json::to_string_pretty(bom)?;
    serialized.push('\n');

    match output {
        Some(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|source| SbomError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
            fs::write(path, serialized).map_err(|source| SbomError::Io {
                path: path.display().to_string(),
                source,
            })?;
        }
        None => {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(serialized.as_bytes())
                .map_err(|source| SbomError::Io {
                    path: "<stdout>".to_string(),
                    source,
                })?;
        }
    }

    Ok(())
}

struct MergedToolchain {
    components: Vec<Value>,
    root_refs: Vec<String>,
    dependencies: Vec<Value>,
    unknown_refs: Vec<String>,
    analyzed_refs: Vec<String>,
}

fn merge_toolchain_bom(
    mise_components: &[CycloneDxComponent],
    sidecar_json: &Value,
) -> Result<MergedToolchain, SbomError> {
    let mut components = Vec::with_capacity(mise_components.len());
    let mut seen_refs = HashSet::new();
    let mut purl_to_index: HashMap<String, usize> = HashMap::new();
    let mut mise_root_refs = BTreeSet::new();

    for comp in mise_components {
        let val = serde_json::to_value(comp)?;
        let idx = components.len();
        seen_refs.insert(comp.bom_ref.clone());
        purl_to_index.insert(comp.purl.clone(), idx);
        mise_root_refs.insert(comp.bom_ref.clone());
        components.push(val);
    }

    let sidecar_components = sidecar_json
        .get("components")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Map original sidecar bom-ref -> retained bom-ref so dependency edges stay valid after deduplication.
    let mut sidecar_ref_remap: HashMap<String, String> = HashMap::new();
    // Track components whose dependency graph was actually analyzed via sidecar lockfiles.
    let mut analyzed_set: BTreeSet<String> = BTreeSet::new();

    for raw_comp in sidecar_components {
        let Some(purl) = raw_comp
            .get("purl")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        else {
            continue;
        };

        let orig_ref = raw_comp
            .get("bom-ref")
            .and_then(Value::as_str)
            .unwrap_or(purl);

        if let Some(&existing_idx) = purl_to_index.get(purl) {
            if let Some(existing_ref) = components[existing_idx]
                .get("bom-ref")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                sidecar_ref_remap.insert(orig_ref.to_string(), existing_ref.clone());
                analyzed_set.insert(existing_ref);
            }
            if let Some(licenses) = raw_comp.get("licenses")
                && components[existing_idx].get("licenses").is_none()
                && let Some(obj) = components[existing_idx].as_object_mut()
            {
                obj.insert("licenses".to_string(), licenses.clone());
            }
            continue;
        }

        if seen_refs.contains(orig_ref) {
            sidecar_ref_remap.insert(orig_ref.to_string(), orig_ref.to_string());
            analyzed_set.insert(orig_ref.to_string());
            continue;
        }

        let mut comp = raw_comp.clone();
        if comp.get("bom-ref").and_then(Value::as_str).is_none()
            && let Some(obj) = comp.as_object_mut()
        {
            obj.insert("bom-ref".to_string(), Value::String(orig_ref.to_string()));
        }

        let idx = components.len();
        seen_refs.insert(orig_ref.to_string());
        purl_to_index.insert(purl.to_string(), idx);
        sidecar_ref_remap.insert(orig_ref.to_string(), orig_ref.to_string());
        analyzed_set.insert(orig_ref.to_string());
        components.push(comp);
    }

    // Seed every analyzed component with an empty edge set so dependency-free leaves
    // explicitly emit `dependsOn: []`, while un-analyzed opaque binaries remain absent
    // from `dependencies[]` and are reported in `compositions[]` instead.
    let mut dep_edges: BTreeMap<String, BTreeSet<String>> = analyzed_set
        .iter()
        .map(|r| (r.clone(), BTreeSet::new()))
        .collect();
    let mut has_incoming = HashSet::new();

    if let Some(raw_deps) = sidecar_json.get("dependencies").and_then(Value::as_array) {
        for dep in raw_deps {
            let Some(raw_ref) = dep.get("ref").and_then(Value::as_str) else {
                continue;
            };
            let Some(mapped_ref) = sidecar_ref_remap.get(raw_ref) else {
                continue;
            };
            let entry = dep_edges.entry(mapped_ref.clone()).or_default();

            if let Some(targets) = dep.get("dependsOn").and_then(Value::as_array) {
                for target in targets {
                    if let Some(raw_target) = target.as_str()
                        && let Some(mapped_target) = sidecar_ref_remap.get(raw_target)
                        && mapped_target != mapped_ref
                    {
                        entry.insert(mapped_target.clone());
                        has_incoming.insert(mapped_target.clone());
                    }
                }
            }
        }
    }

    let unknown_refs: Vec<String> = mise_root_refs
        .iter()
        .filter(|r| !analyzed_set.contains(*r))
        .cloned()
        .collect();
    let analyzed_refs: Vec<String> = analyzed_set.into_iter().collect();

    let mut root_depends_on = mise_root_refs;
    for r in &seen_refs {
        if !has_incoming.contains(r) {
            root_depends_on.insert(r.clone());
        }
    }
    let root_refs: Vec<String> = root_depends_on.into_iter().collect();

    let dependencies = dep_edges
        .into_iter()
        .map(|(dep_ref, targets)| {
            json!({
                "ref": dep_ref,
                "dependsOn": targets.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();

    Ok(MergedToolchain {
        components,
        root_refs,
        dependencies,
        unknown_refs,
        analyzed_refs,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DerivedComponentMetadata {
    name: Option<String>,
    version: Option<String>,
    vcs_url: Option<String>,
    purl_backend: Option<String>,
}

struct MetadataEnrichment<'a> {
    project_root: &'a Path,
    derived: &'a DerivedComponentMetadata,
    overrides: &'a ComponentMetadataOverrides,
}

fn build_formulation_bom(
    project_root: &Path,
    merged: MergedToolchain,
    skip_dirs: &[&str],
    trivy_args: &[String],
    enrichment: &MetadataEnrichment<'_>,
) -> Result<Value, SbomError> {
    let mut base = run_trivy_fs_cyclonedx_with_args(project_root, skip_dirs, trivy_args)?;
    apply_formulation_toolchain(&mut base, merged)?;
    enrich_component_metadata(&mut base, enrichment, false)?;
    Ok(base)
}

fn apply_formulation_toolchain(base: &mut Value, merged: MergedToolchain) -> Result<(), SbomError> {
    let obj = base.as_object_mut().ok_or_else(|| {
        SbomError::InvalidBomStructure("Trivy CycloneDX output is not a JSON object".to_string())
    })?;

    obj.insert(
        "$schema".to_string(),
        Value::String(CYCLONEDX_1_7_SCHEMA.to_string()),
    );
    obj.insert(
        "specVersion".to_string(),
        Value::String(CYCLONEDX_SPEC_VERSION.to_string()),
    );

    let metadata = ensure_metadata_object(obj)?;
    ensure_plugin_tool_component(metadata);
    ensure_lifecycles(metadata);

    let subject_ref = metadata
        .get("component")
        .and_then(|c| c.get("bom-ref"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if !merged.components.is_empty() {
        let mut workflow = json!({
            "bom-ref": MISE_TOOLCHAIN_WORKFLOW_REF,
            "uid": MISE_TOOLCHAIN_REF,
            "name": MISE_TOOLCHAIN_WORKFLOW_NAME,
            "description": MISE_TOOLCHAIN_WORKFLOW_DESCRIPTION,
            "taskTypes": ["build", "lint", "test", "scan"],
        });
        if let Some(workflow_obj) = workflow.as_object_mut() {
            if !merged.root_refs.is_empty() {
                let resource_refs: Vec<Value> = merged
                    .root_refs
                    .iter()
                    .map(|r| json!({ "ref": r }))
                    .collect();
                workflow_obj.insert(
                    "resourceReferences".to_string(),
                    Value::Array(resource_refs),
                );
            }
            if let Some(ref target_ref) = subject_ref {
                workflow_obj.insert(
                    "outputs".to_string(),
                    json!([{
                        "type": "artifact",
                        "resource": { "ref": target_ref },
                    }]),
                );
            }
        }

        let formula = json!({
            "bom-ref": MISE_TOOLCHAIN_REF,
            "components": merged.components,
            "workflows": [workflow],
        });

        match obj.get_mut("formulation").and_then(Value::as_array_mut) {
            Some(existing) => existing.push(formula),
            None => {
                obj.insert("formulation".to_string(), Value::Array(vec![formula]));
            }
        }

        merge_dependencies(obj, merged.dependencies);
        let compositions = build_compositions(&merged.unknown_refs, &merged.analyzed_refs);
        merge_compositions(obj, compositions);
    }

    Ok(())
}

fn build_compositions(unknown_refs: &[String], analyzed_refs: &[String]) -> Vec<Value> {
    let mut compositions = Vec::new();
    if !unknown_refs.is_empty() {
        compositions.push(json!({
            "aggregate": "unknown",
            "assemblies": unknown_refs,
            "dependencies": unknown_refs,
        }));
    }
    if !analyzed_refs.is_empty() {
        compositions.push(json!({
            "aggregate": "complete",
            "dependencies": analyzed_refs,
        }));
    }
    compositions
}

fn merge_compositions(obj: &mut Map<String, Value>, toolchain_compositions: Vec<Value>) {
    if toolchain_compositions.is_empty() {
        return;
    }

    match obj.get_mut("compositions").and_then(Value::as_array_mut) {
        Some(existing) => existing.extend(toolchain_compositions),
        None => {
            obj.insert(
                "compositions".to_string(),
                Value::Array(toolchain_compositions),
            );
        }
    }
}

fn merge_dependencies(obj: &mut Map<String, Value>, toolchain_deps: Vec<Value>) {
    if toolchain_deps.is_empty() {
        return;
    }

    let Some(existing_deps) = obj.get_mut("dependencies").and_then(Value::as_array_mut) else {
        obj.insert("dependencies".to_string(), Value::Array(toolchain_deps));
        return;
    };

    let mut ref_to_index: HashMap<String, usize> = HashMap::with_capacity(existing_deps.len());
    for (idx, dep) in existing_deps.iter().enumerate() {
        if let Some(dep_ref) = dep.get("ref").and_then(Value::as_str) {
            ref_to_index.entry(dep_ref.to_string()).or_insert(idx);
        }
    }

    for dep in toolchain_deps {
        let Some(dep_ref) = dep.get("ref").and_then(Value::as_str) else {
            continue;
        };

        if let Some(&existing_idx) = ref_to_index.get(dep_ref) {
            if let Some(new_targets) = dep.get("dependsOn").and_then(Value::as_array)
                && !new_targets.is_empty()
                && let Some(existing_obj) = existing_deps[existing_idx].as_object_mut()
            {
                let targets_arr = existing_obj
                    .entry("dependsOn")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = targets_arr.as_array_mut() {
                    let mut seen: HashSet<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    for target in new_targets {
                        if let Some(target_str) = target.as_str()
                            && seen.insert(target_str.to_string())
                        {
                            arr.push(Value::String(target_str.to_string()));
                        }
                    }
                }
            }
        } else {
            ref_to_index.insert(dep_ref.to_string(), existing_deps.len());
            existing_deps.push(dep);
        }
    }
}

fn build_components_bom(
    merged: MergedToolchain,
    enrichment: &MetadataEnrichment<'_>,
) -> Result<Value, SbomError> {
    let serial_number = format!("urn:uuid:{}", generate_uuid_v4(&merged.components));

    let mut root = Map::new();
    root.insert(
        "$schema".to_string(),
        Value::String(CYCLONEDX_1_7_SCHEMA.to_string()),
    );
    root.insert(
        "bomFormat".to_string(),
        Value::String("CycloneDX".to_string()),
    );
    root.insert(
        "specVersion".to_string(),
        Value::String(CYCLONEDX_SPEC_VERSION.to_string()),
    );
    root.insert("serialNumber".to_string(), Value::String(serial_number));
    root.insert("version".to_string(), json!(1));
    root.insert(
        "metadata".to_string(),
        json!({
            "timestamp": utc_now_rfc3339(),
            "component": {
                "bom-ref": MISE_TOOLCHAIN_REF,
                "type": "application",
            }
        }),
    );
    let mut dependencies = Vec::with_capacity(1 + merged.dependencies.len());
    dependencies.push(json!({
        "ref": MISE_TOOLCHAIN_REF,
        "dependsOn": merged.root_refs,
    }));
    dependencies.extend(merged.dependencies);

    let compositions = build_compositions(&merged.unknown_refs, &merged.analyzed_refs);

    root.insert("components".to_string(), Value::Array(merged.components));
    root.insert("dependencies".to_string(), Value::Array(dependencies));
    if !compositions.is_empty() {
        root.insert("compositions".to_string(), Value::Array(compositions));
    }

    let mut bom = Value::Object(root);
    let obj = bom
        .as_object_mut()
        .ok_or_else(|| SbomError::InvalidBomStructure("BOM root is not an object".to_string()))?;
    let metadata = ensure_metadata_object(obj)?;
    ensure_plugin_tool_component(metadata);
    ensure_lifecycles(metadata);
    enrich_component_metadata(&mut bom, enrichment, true)?;

    Ok(bom)
}

fn ensure_metadata_object(
    obj: &mut Map<String, Value>,
) -> Result<&mut Map<String, Value>, SbomError> {
    if !obj.contains_key("metadata") {
        obj.insert("metadata".to_string(), Value::Object(Map::new()));
    }
    obj.get_mut("metadata")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            SbomError::InvalidBomStructure("`metadata` is not a JSON object".to_string())
        })
}

fn plugin_tool_component() -> Value {
    let mut tool = json!({
        "type": "application",
        "name": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
    });
    let repo = env!("CARGO_PKG_REPOSITORY").trim();
    if !repo.is_empty()
        && let Some(obj) = tool.as_object_mut()
    {
        obj.insert(
            "externalReferences".to_string(),
            json!([{
                "type": "vcs",
                "url": repo,
            }]),
        );
    }
    tool
}

fn ensure_plugin_tool_component(metadata: &mut Map<String, Value>) {
    let plugin_tool = plugin_tool_component();
    let plugin_name = env!("CARGO_PKG_NAME");
    let plugin_version = env!("CARGO_PKG_VERSION");

    if !metadata.get("tools").is_some_and(Value::is_object) {
        metadata.insert("tools".to_string(), json!({ "components": [plugin_tool] }));
        return;
    }

    let Some(tools_obj) = metadata.get_mut("tools").and_then(Value::as_object_mut) else {
        return;
    };

    match tools_obj
        .get_mut("components")
        .and_then(Value::as_array_mut)
    {
        Some(components) => {
            let already_present = components.iter().any(|item| {
                item.get("name").and_then(Value::as_str) == Some(plugin_name)
                    && item.get("version").and_then(Value::as_str) == Some(plugin_version)
            });
            if !already_present {
                components.push(plugin_tool);
            }
        }
        None => {
            tools_obj.insert("components".to_string(), Value::Array(vec![plugin_tool]));
        }
    }
}

fn ensure_lifecycles(metadata: &mut Map<String, Value>) {
    if metadata
        .get("lifecycles")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        metadata.insert(
            "lifecycles".to_string(),
            json!([{ "phase": DEFAULT_LIFECYCLE_PHASE }]),
        );
    }
}

fn enrich_component_metadata(
    bom: &mut Value,
    enrichment: &MetadataEnrichment<'_>,
    fallback_to_toolchain_name: bool,
) -> Result<(), SbomError> {
    let root_obj = bom
        .as_object_mut()
        .ok_or_else(|| SbomError::InvalidBomStructure("BOM root is not an object".to_string()))?;
    let metadata = ensure_metadata_object(root_obj)?;

    let explicit_name = non_empty_trimmed(enrichment.overrides.name.as_deref());
    let explicit_version = non_empty_trimmed(enrichment.overrides.version.as_deref());
    let explicit_supplier = non_empty_trimmed(enrichment.overrides.supplier.as_deref());
    let explicit_authors: Vec<String> = enrichment
        .overrides
        .authors
        .iter()
        .filter_map(|a| non_empty_trimmed(Some(a.as_str())))
        .collect();

    let existing_name = metadata
        .get("component")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !is_placeholder_component_name(name, enrichment.project_root))
        .map(str::to_string);

    let dir_name = canonical_dir_name(enrichment.project_root);
    let resolved_name = explicit_name
        .clone()
        .or_else(|| enrichment.derived.name.clone())
        .or(existing_name)
        .or(dir_name)
        .or_else(|| fallback_to_toolchain_name.then(|| MISE_TOOLCHAIN_REF.to_string()));

    let has_component = metadata.get("component").is_some_and(Value::is_object);
    if !has_component && resolved_name.is_none() {
        return Ok(());
    }
    if !has_component {
        metadata.insert(
            "component".to_string(),
            json!({
                "type": "application",
            }),
        );
    }

    let component = metadata
        .get_mut("component")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            SbomError::InvalidBomStructure("`metadata.component` is not a JSON object".to_string())
        })?;

    if component.get("type").and_then(Value::as_str).is_none() {
        component.insert("type".to_string(), Value::String("application".to_string()));
    }
    if let Some(ref name) = resolved_name {
        component.insert("name".to_string(), Value::String(name.clone()));
    }

    let existing_version = non_empty_trimmed(component.get("version").and_then(Value::as_str));
    let resolved_version = explicit_version
        .or_else(|| enrichment.derived.version.clone())
        .or(existing_version);
    if let Some(ref version) = resolved_version {
        component.insert("version".to_string(), Value::String(version.clone()));
    }

    let name_matches_derived = explicit_name.is_none() || explicit_name == enrichment.derived.name;
    let existing_purl = non_empty_trimmed(component.get("purl").and_then(Value::as_str));
    if existing_purl.is_none()
        && name_matches_derived
        && let (Some(backend), Some(name), Some(version)) = (
            enrichment.derived.purl_backend.as_deref(),
            resolved_name.as_deref(),
            resolved_version.as_deref(),
        )
        && let Ok(purl) = backend_to_purl(backend, name, version, None)
    {
        component.insert("purl".to_string(), Value::String(purl.to_string()));
    }

    if let Some(ref vcs_url) = enrichment.derived.vcs_url {
        append_vcs_external_ref(component, vcs_url);
    }

    if let Some(supplier) = explicit_supplier {
        component.insert("supplier".to_string(), json!({ "name": supplier }));
    }

    if !explicit_authors.is_empty() {
        let authors_json: Vec<Value> = explicit_authors
            .into_iter()
            .map(|name| json!({ "name": name }))
            .collect();
        component.insert("authors".to_string(), Value::Array(authors_json));
    }

    Ok(())
}

fn append_vcs_external_ref(component: &mut Map<String, Value>, vcs_url: &str) {
    if !component
        .get("externalReferences")
        .is_some_and(Value::is_array)
    {
        component.insert("externalReferences".to_string(), Value::Array(Vec::new()));
    }
    let Some(refs) = component
        .get_mut("externalReferences")
        .and_then(Value::as_array_mut)
    else {
        return;
    };

    let already_has_vcs = refs.iter().any(|entry| {
        entry.get("type").and_then(Value::as_str) == Some("vcs")
            || entry.get("url").and_then(Value::as_str) == Some(vcs_url)
    });
    if !already_has_vcs {
        refs.push(json!({
            "type": "vcs",
            "url": vcs_url,
        }));
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_placeholder_component_name(name: &str, project_root: &Path) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == project_root.to_string_lossy()
}

fn canonical_dir_name(project_root: &Path) -> Option<String> {
    project_root
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .and_then(|n| non_empty_trimmed(Some(&n)))
}

fn derive_component_metadata(project_root: &Path) -> DerivedComponentMetadata {
    let manifest = derive_from_manifest(project_root);
    let git = derive_from_git(project_root);

    let vcs_url = git.vcs_url.or(manifest.vcs_url);
    let slug = vcs_url.as_deref().and_then(repo_slug_from_vcs_url);
    let git_name = if git.is_repo_root {
        slug.as_ref().map(|(_, repo)| repo.clone())
    } else {
        None
    };
    let git_purl_backend = if git.is_repo_root {
        slug.as_ref()
            .and_then(|(gh, _)| gh.as_ref())
            .map(|(owner, repo)| format!("github:{owner}/{repo}"))
    } else {
        None
    };

    DerivedComponentMetadata {
        name: manifest.name.or(git_name),
        version: manifest.version.or(git.version),
        vcs_url,
        purl_backend: manifest.purl_backend.or(git_purl_backend),
    }
}

fn derive_from_manifest(project_root: &Path) -> DerivedComponentMetadata {
    let cargo_path = project_root.join("Cargo.toml");
    if cargo_path.is_file()
        && let Some(meta) = derive_from_cargo_toml(&cargo_path)
    {
        return meta;
    }

    let pkg_json_path = project_root.join("package.json");
    if pkg_json_path.is_file()
        && let Some(meta) = derive_from_package_json(&pkg_json_path)
    {
        return meta;
    }

    let pyproject_path = project_root.join("pyproject.toml");
    if pyproject_path.is_file()
        && let Some(meta) = derive_from_pyproject_toml(&pyproject_path)
    {
        return meta;
    }

    let go_mod_path = project_root.join("go.mod");
    if go_mod_path.is_file()
        && let Some(meta) = derive_from_go_mod(&go_mod_path)
    {
        return meta;
    }

    DerivedComponentMetadata::default()
}

fn derive_from_cargo_toml(path: &Path) -> Option<DerivedComponentMetadata> {
    let content = fs::read_to_string(path).ok()?;
    let doc: toml::Value = toml::from_str(&content).ok()?;
    let pkg = doc.get("package")?.as_table()?;
    let workspace_pkg = doc
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(toml::Value::as_table);

    let name = non_empty_trimmed(pkg.get("name").and_then(toml::Value::as_str))?;
    let version = resolve_cargo_string_or_workspace(pkg.get("version"), workspace_pkg, "version");
    let vcs_url =
        resolve_cargo_string_or_workspace(pkg.get("repository"), workspace_pkg, "repository")
            .and_then(|raw| normalize_vcs_url(&raw));

    Some(DerivedComponentMetadata {
        purl_backend: Some(format!("cargo:{name}")),
        name: Some(name),
        version,
        vcs_url,
    })
}

fn resolve_cargo_string_or_workspace(
    value: Option<&toml::Value>,
    workspace_pkg: Option<&toml::map::Map<String, toml::Value>>,
    key: &str,
) -> Option<String> {
    if let Some(s) = non_empty_trimmed(value.and_then(toml::Value::as_str)) {
        return Some(s);
    }
    let inherited = value
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("workspace"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    if inherited {
        return non_empty_trimmed(
            workspace_pkg
                .and_then(|wp| wp.get(key))
                .and_then(toml::Value::as_str),
        );
    }
    None
}

fn derive_from_package_json(path: &Path) -> Option<DerivedComponentMetadata> {
    let content = fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&content).ok()?;
    let name = non_empty_trimmed(doc.get("name").and_then(Value::as_str))?;
    let version = non_empty_trimmed(doc.get("version").and_then(Value::as_str));
    let vcs_url = doc
        .get("repository")
        .and_then(|repo| {
            repo.as_str()
                .or_else(|| repo.get("url").and_then(Value::as_str))
        })
        .and_then(normalize_vcs_url);

    Some(DerivedComponentMetadata {
        purl_backend: Some(format!("npm:{name}")),
        name: Some(name),
        version,
        vcs_url,
    })
}

fn derive_from_pyproject_toml(path: &Path) -> Option<DerivedComponentMetadata> {
    let content = fs::read_to_string(path).ok()?;
    let doc: toml::Value = toml::from_str(&content).ok()?;

    if let Some(project) = doc.get("project").and_then(toml::Value::as_table)
        && let Some(name) = non_empty_trimmed(project.get("name").and_then(toml::Value::as_str))
    {
        let version = non_empty_trimmed(project.get("version").and_then(toml::Value::as_str));
        let vcs_url = project
            .get("urls")
            .and_then(toml::Value::as_table)
            .and_then(|urls| {
                ["repository", "source", "source code", "homepage"]
                    .into_iter()
                    .find_map(|target| {
                        urls.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(target))
                            .and_then(|(_, v)| v.as_str())
                            .and_then(normalize_vcs_url)
                    })
            });
        return Some(DerivedComponentMetadata {
            purl_backend: Some(format!("pipx:{name}")),
            name: Some(name),
            version,
            vcs_url,
        });
    }

    let poetry = doc
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(toml::Value::as_table)?;
    let name = non_empty_trimmed(poetry.get("name").and_then(toml::Value::as_str))?;
    let version = non_empty_trimmed(poetry.get("version").and_then(toml::Value::as_str));
    let vcs_url = non_empty_trimmed(
        poetry
            .get("repository")
            .or_else(|| poetry.get("homepage"))
            .and_then(toml::Value::as_str),
    )
    .and_then(|raw| normalize_vcs_url(&raw));

    Some(DerivedComponentMetadata {
        purl_backend: Some(format!("pipx:{name}")),
        name: Some(name),
        version,
        vcs_url,
    })
}

fn derive_from_go_mod(path: &Path) -> Option<DerivedComponentMetadata> {
    let content = fs::read_to_string(path).ok()?;
    let module = content.lines().find_map(|line| {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        let rest = trimmed.strip_prefix("module")?.trim();
        let path_token = rest
            .split_whitespace()
            .next()?
            .trim_matches(|c| c == '"' || c == '`');
        non_empty_trimmed(Some(path_token))
    })?;

    let vcs_url = normalize_vcs_url(&format!("https://{module}")).filter(|url| {
        url.starts_with("https://github.com/")
            || url.starts_with("https://gitlab.com/")
            || url.starts_with("https://bitbucket.org/")
    });

    Some(DerivedComponentMetadata {
        purl_backend: Some(format!("go:{module}")),
        name: Some(module),
        version: None,
        vcs_url,
    })
}

#[derive(Debug, Default)]
struct DerivedGitMetadata {
    is_repo_root: bool,
    version: Option<String>,
    vcs_url: Option<String>,
}

fn derive_from_git(project_root: &Path) -> DerivedGitMetadata {
    let Some(toplevel) = run_git(project_root, &["rev-parse", "--show-toplevel"]) else {
        return DerivedGitMetadata::default();
    };

    let is_repo_root = match (
        Path::new(&toplevel).canonicalize(),
        project_root.canonicalize(),
    ) {
        (Ok(top), Ok(root)) => top == root,
        _ => false,
    };

    let remote_raw = run_git(project_root, &["remote", "get-url", "origin"]).or_else(|| {
        run_git(project_root, &["remote"]).and_then(|remotes| {
            let first = remotes.lines().next()?.trim();
            if first.is_empty() {
                None
            } else {
                run_git(project_root, &["remote", "get-url", first])
            }
        })
    });
    let vcs_url = remote_raw.as_deref().and_then(normalize_vcs_url);

    let version = run_git(project_root, &["describe", "--tags", "--always"])
        .map(|raw| normalize_git_version(&raw))
        .filter(|v| !v.is_empty());

    DerivedGitMetadata {
        is_repo_root,
        version,
        vcs_url,
    }
}

fn run_git(project_root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    non_empty_trimmed(Some(&stdout))
}

fn normalize_git_version(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('v')
        && rest.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

fn normalize_vcs_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().strip_prefix("git+").unwrap_or(raw.trim()).trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(gh_slug) = trimmed.strip_prefix("github:") {
        let stripped = gh_slug.trim_matches('/');
        let clean = stripped.strip_suffix(".git").unwrap_or(stripped);
        if clean.split('/').filter(|s| !s.is_empty()).count() >= 2 {
            return Some(format!("https://github.com/{clean}"));
        }
        return None;
    }

    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let lower_scheme = scheme.to_ascii_lowercase();
        if !matches!(lower_scheme.as_str(), "http" | "https" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        if host.is_empty() {
            return None;
        }
        let no_trailing = path.trim_end_matches('/');
        let clean_path = no_trailing.strip_suffix(".git").unwrap_or(no_trailing);
        if clean_path.is_empty() {
            return None;
        }
        let is_known_https_host = matches!(
            host.to_ascii_lowercase().as_str(),
            "github.com" | "gitlab.com" | "bitbucket.org"
        );
        let out_scheme = if lower_scheme == "git" || (lower_scheme == "ssh" && is_known_https_host)
        {
            "https"
        } else {
            lower_scheme.as_str()
        };
        return Some(format!("{out_scheme}://{host}/{clean_path}"));
    }

    // SCP-style `git@host:owner/repo.git`.
    if let Some((user_host, path)) = trimmed.split_once(':')
        && let Some((_, host)) = user_host.split_once('@')
        && !host.is_empty()
        && !path.is_empty()
        && !path.starts_with('\\')
    {
        let no_trailing = path.trim_start_matches('/').trim_end_matches('/');
        let clean_path = no_trailing.strip_suffix(".git").unwrap_or(no_trailing);
        if clean_path.is_empty() {
            return None;
        }
        let scheme = if matches!(
            host.to_ascii_lowercase().as_str(),
            "github.com" | "gitlab.com" | "bitbucket.org"
        ) {
            "https"
        } else {
            "ssh"
        };
        return Some(format!("{scheme}://{host}/{clean_path}"));
    }

    None
}

fn repo_slug_from_vcs_url(vcs_url: &str) -> Option<(Option<(String, String)>, String)> {
    let (_, rest) = vcs_url.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let repo = (*segments.last()?).to_string();
    let github_owner_repo = if host.eq_ignore_ascii_case("github.com") && segments.len() >= 2 {
        Some((segments[0].to_string(), segments[1].to_string()))
    } else {
        None
    };
    Some((github_owner_repo, repo))
}

fn generate_uuid_v4(components: &[Value]) -> String {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut hasher = Sha256::new();
    hasher.update(now_nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    if let Ok(serialized) = serde_json::to_vec(components) {
        hasher.update(serialized);
    }
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{CycloneDxHash, CycloneDxProperty, CycloneDxScope};

    #[test]
    fn merge_deduplicates_mise_tool_with_sidecar_package_and_remaps_deps() {
        let mise_components = vec![CycloneDxComponent {
            bom_ref: "pkg:npm/%40commitlint/cli@21.2.4".to_string(),
            component_type: "application".to_string(),
            group: Some("@commitlint".to_string()),
            name: "cli".to_string(),
            version: "21.2.4".to_string(),
            scope: Some(CycloneDxScope::Excluded),
            purl: "pkg:npm/%40commitlint/cli@21.2.4".to_string(),
            hashes: vec![CycloneDxHash {
                alg: "SHA-256".to_string(),
                content: "deadbeef".to_string(),
            }],
            external_references: Vec::new(),
            properties: vec![CycloneDxProperty {
                name: "mise:tool".to_string(),
                value: "npm:@commitlint/cli".to_string(),
            }],
        }];

        let sidecar_json = json!({
            "components": [
                {
                    "bom-ref": "lockfile-root-uuid",
                    "type": "application",
                    "name": "pnpm-lock.yaml"
                },
                {
                    "bom-ref": "pkg:npm/%40commitlint/cli@21.2.4",
                    "type": "library",
                    "name": "@commitlint/cli",
                    "version": "21.2.4",
                    "purl": "pkg:npm/%40commitlint/cli@21.2.4",
                    "licenses": [{ "license": { "id": "MIT" } }]
                },
                {
                    "bom-ref": "pkg:npm/chalk@5.3.0",
                    "type": "library",
                    "name": "chalk",
                    "version": "5.3.0",
                    "purl": "pkg:npm/chalk@5.3.0"
                }
            ],
            "dependencies": [
                {
                    "ref": "lockfile-root-uuid",
                    "dependsOn": ["pkg:npm/%40commitlint/cli@21.2.4"]
                },
                {
                    "ref": "pkg:npm/%40commitlint/cli@21.2.4",
                    "dependsOn": ["pkg:npm/chalk@5.3.0"]
                }
            ]
        });

        let merged = merge_toolchain_bom(&mise_components, &sidecar_json).unwrap();
        assert_eq!(merged.components.len(), 2);
        assert!(merged.components[0].get("licenses").is_some());
        assert_eq!(merged.components[1]["name"], "chalk");
        assert_eq!(
            merged.root_refs,
            vec!["pkg:npm/%40commitlint/cli@21.2.4".to_string()]
        );
        assert!(merged.unknown_refs.is_empty());
        assert_eq!(
            merged.analyzed_refs,
            vec![
                "pkg:npm/%40commitlint/cli@21.2.4".to_string(),
                "pkg:npm/chalk@5.3.0".to_string(),
            ]
        );
        assert_eq!(
            merged.dependencies,
            vec![
                json!({
                    "ref": "pkg:npm/%40commitlint/cli@21.2.4",
                    "dependsOn": ["pkg:npm/chalk@5.3.0"],
                }),
                json!({
                    "ref": "pkg:npm/chalk@5.3.0",
                    "dependsOn": [],
                }),
            ]
        );
    }

    #[test]
    fn apply_formulation_preserves_dep_graph_and_workflows_on_empty_and_mixed_boms() {
        let mise_components = vec![CycloneDxComponent {
            bom_ref: "pkg:npm/%40commitlint/cli@21.2.4".to_string(),
            component_type: "application".to_string(),
            group: Some("@commitlint".to_string()),
            name: "cli".to_string(),
            version: "21.2.4".to_string(),
            scope: Some(CycloneDxScope::Excluded),
            purl: "pkg:npm/%40commitlint/cli@21.2.4".to_string(),
            hashes: Vec::new(),
            external_references: Vec::new(),
            properties: vec![CycloneDxProperty {
                name: "mise:tool".to_string(),
                value: "npm:@commitlint/cli".to_string(),
            }],
        }];
        let sidecar_json = json!({
            "components": [
                {
                    "bom-ref": "pkg:npm/%40commitlint/cli@21.2.4",
                    "type": "library",
                    "name": "@commitlint/cli",
                    "version": "21.2.4",
                    "purl": "pkg:npm/%40commitlint/cli@21.2.4"
                },
                {
                    "bom-ref": "pkg:npm/chalk@5.3.0",
                    "type": "library",
                    "name": "chalk",
                    "version": "5.3.0",
                    "purl": "pkg:npm/chalk@5.3.0"
                }
            ],
            "dependencies": [
                {
                    "ref": "pkg:npm/%40commitlint/cli@21.2.4",
                    "dependsOn": ["pkg:npm/chalk@5.3.0"]
                }
            ]
        });

        // Empty-repo case: no shipped components, root ref has empty dependsOn.
        let merged_empty = merge_toolchain_bom(&mise_components, &sidecar_json).unwrap();
        let mut empty_base = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "metadata": { "component": { "bom-ref": "repo-root-uuid" } },
            "components": [],
            "dependencies": [{ "ref": "repo-root-uuid", "dependsOn": [] }]
        });
        apply_formulation_toolchain(&mut empty_base, merged_empty).unwrap();

        assert_eq!(empty_base["$schema"], CYCLONEDX_1_7_SCHEMA);
        assert_eq!(empty_base["specVersion"], CYCLONEDX_SPEC_VERSION);
        assert!(empty_base["components"].as_array().unwrap().is_empty());
        assert_eq!(empty_base["formulation"][0]["bom-ref"], MISE_TOOLCHAIN_REF);
        assert_eq!(
            empty_base["formulation"][0]["workflows"][0],
            json!({
                "bom-ref": MISE_TOOLCHAIN_WORKFLOW_REF,
                "uid": MISE_TOOLCHAIN_REF,
                "name": MISE_TOOLCHAIN_WORKFLOW_NAME,
                "description": MISE_TOOLCHAIN_WORKFLOW_DESCRIPTION,
                "taskTypes": ["build", "lint", "test", "scan"],
                "resourceReferences": [
                    { "ref": "pkg:npm/%40commitlint/cli@21.2.4" }
                ],
                "outputs": [
                    {
                        "type": "artifact",
                        "resource": { "ref": "repo-root-uuid" }
                    }
                ],
            })
        );
        let empty_deps = empty_base["dependencies"].as_array().unwrap();
        assert_eq!(empty_deps.len(), 3);
        assert_eq!(
            empty_deps[0],
            json!({ "ref": "repo-root-uuid", "dependsOn": [] })
        );
        assert_eq!(
            empty_deps[1],
            json!({
                "ref": "pkg:npm/%40commitlint/cli@21.2.4",
                "dependsOn": ["pkg:npm/chalk@5.3.0"]
            })
        );
        assert_eq!(
            empty_deps[2],
            json!({
                "ref": "pkg:npm/chalk@5.3.0",
                "dependsOn": []
            })
        );
        assert_eq!(
            empty_base["compositions"],
            json!([{
                "aggregate": "complete",
                "dependencies": [
                    "pkg:npm/%40commitlint/cli@21.2.4",
                    "pkg:npm/chalk@5.3.0"
                ]
            }])
        );

        // Mixed-repo case: shipped dependencies exist and one package overlaps without duplicating `ref`.
        let merged_mixed = merge_toolchain_bom(&mise_components, &sidecar_json).unwrap();
        let mut mixed_base = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "metadata": { "component": { "bom-ref": "app-root-uuid" } },
            "components": [
                { "bom-ref": "pkg:cargo/clap@4.5.0", "type": "library", "name": "clap" }
            ],
            "dependencies": [
                { "ref": "app-root-uuid", "dependsOn": ["pkg:cargo/clap@4.5.0"] },
                { "ref": "pkg:npm/%40commitlint/cli@21.2.4", "dependsOn": ["pkg:npm/ansi-styles@4.3.0"] }
            ]
        });
        apply_formulation_toolchain(&mut mixed_base, merged_mixed).unwrap();

        let mixed_deps = mixed_base["dependencies"].as_array().unwrap();
        assert_eq!(mixed_deps.len(), 3);
        assert_eq!(
            mixed_deps[0],
            json!({ "ref": "app-root-uuid", "dependsOn": ["pkg:cargo/clap@4.5.0"] })
        );
        assert_eq!(
            mixed_deps[1],
            json!({
                "ref": "pkg:npm/%40commitlint/cli@21.2.4",
                "dependsOn": ["pkg:npm/ansi-styles@4.3.0", "pkg:npm/chalk@5.3.0"]
            })
        );
        assert_eq!(
            mixed_deps[2],
            json!({
                "ref": "pkg:npm/chalk@5.3.0",
                "dependsOn": []
            })
        );
        assert!(
            !mixed_deps
                .iter()
                .any(|d| d.get("ref").and_then(Value::as_str) == Some(MISE_TOOLCHAIN_REF)),
            "formula bom-ref must not appear in top-level dependencies[]"
        );
    }

    #[test]
    fn merge_and_modes_distinguish_opaque_binaries_from_analyzed_leaf_nodes() {
        let mise_components = vec![
            CycloneDxComponent {
                bom_ref: "pkg:github/evilmartians/lefthook@2.2.4".to_string(),
                component_type: "application".to_string(),
                group: Some("evilmartians".to_string()),
                name: "lefthook".to_string(),
                version: "2.2.4".to_string(),
                scope: Some(CycloneDxScope::Excluded),
                purl: "pkg:github/evilmartians/lefthook@2.2.4".to_string(),
                hashes: Vec::new(),
                external_references: Vec::new(),
                properties: Vec::new(),
            },
            CycloneDxComponent {
                bom_ref: "pkg:npm/prettier@3.10.1".to_string(),
                component_type: "application".to_string(),
                group: None,
                name: "prettier".to_string(),
                version: "3.10.1".to_string(),
                scope: Some(CycloneDxScope::Excluded),
                purl: "pkg:npm/prettier@3.10.1".to_string(),
                hashes: Vec::new(),
                external_references: Vec::new(),
                properties: Vec::new(),
            },
        ];
        // Sidecar only analyzed prettier (zero dependencies); lefthook is an opaque binary.
        let sidecar_json = json!({
            "components": [
                {
                    "bom-ref": "pkg:npm/prettier@3.10.1",
                    "type": "library",
                    "name": "prettier",
                    "version": "3.10.1",
                    "purl": "pkg:npm/prettier@3.10.1"
                }
            ],
            "dependencies": []
        });

        let merged = merge_toolchain_bom(&mise_components, &sidecar_json).unwrap();
        assert_eq!(
            merged.unknown_refs,
            vec!["pkg:github/evilmartians/lefthook@2.2.4".to_string()]
        );
        assert_eq!(
            merged.analyzed_refs,
            vec!["pkg:npm/prettier@3.10.1".to_string()]
        );
        assert_eq!(
            merged.dependencies,
            vec![json!({
                "ref": "pkg:npm/prettier@3.10.1",
                "dependsOn": [],
            })]
        );

        // Verify formulation mode.
        let mut base = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "metadata": { "component": { "bom-ref": "repo-root-uuid" } },
            "components": [],
            "dependencies": [{ "ref": "repo-root-uuid", "dependsOn": [] }]
        });
        apply_formulation_toolchain(&mut base, merged).unwrap();

        assert_eq!(
            base["compositions"],
            json!([
                {
                    "aggregate": "unknown",
                    "assemblies": ["pkg:github/evilmartians/lefthook@2.2.4"],
                    "dependencies": ["pkg:github/evilmartians/lefthook@2.2.4"]
                },
                {
                    "aggregate": "complete",
                    "dependencies": ["pkg:npm/prettier@3.10.1"]
                }
            ])
        );
        assert_eq!(
            base["formulation"][0]["workflows"][0]["resourceReferences"],
            json!([
                { "ref": "pkg:github/evilmartians/lefthook@2.2.4" },
                { "ref": "pkg:npm/prettier@3.10.1" }
            ])
        );
        assert_eq!(
            base["formulation"][0]["workflows"][0]["outputs"],
            json!([{
                "type": "artifact",
                "resource": { "ref": "repo-root-uuid" }
            }])
        );

        // Verify components mode keeps `mise-toolchain` root (metadata.component) + compositions.
        let merged_comp = merge_toolchain_bom(&mise_components, &sidecar_json).unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let derived = DerivedComponentMetadata {
            name: Some("sample-tools".to_string()),
            ..Default::default()
        };
        let overrides = ComponentMetadataOverrides::default();
        let enrichment = MetadataEnrichment {
            project_root: project_dir.path(),
            derived: &derived,
            overrides: &overrides,
        };
        let comp_bom = build_components_bom(merged_comp, &enrichment).unwrap();
        assert_eq!(
            comp_bom["dependencies"],
            json!([
                {
                    "ref": MISE_TOOLCHAIN_REF,
                    "dependsOn": [
                        "pkg:github/evilmartians/lefthook@2.2.4",
                        "pkg:npm/prettier@3.10.1"
                    ]
                },
                {
                    "ref": "pkg:npm/prettier@3.10.1",
                    "dependsOn": []
                }
            ])
        );
        assert_eq!(
            comp_bom["compositions"],
            json!([
                {
                    "aggregate": "unknown",
                    "assemblies": ["pkg:github/evilmartians/lefthook@2.2.4"],
                    "dependencies": ["pkg:github/evilmartians/lefthook@2.2.4"]
                },
                {
                    "aggregate": "complete",
                    "dependencies": ["pkg:npm/prettier@3.10.1"]
                }
            ])
        );
    }

    #[test]
    fn apply_formulation_skips_formula_and_deps_when_toolchain_is_empty() {
        let merged = merge_toolchain_bom(&[], &json!({})).unwrap();
        let mut base = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "components": [],
            "dependencies": [{ "ref": "repo-root-uuid", "dependsOn": [] }]
        });
        apply_formulation_toolchain(&mut base, merged).unwrap();

        assert!(base.get("formulation").is_none());
        assert!(base.get("compositions").is_none());
        assert_eq!(
            base["dependencies"],
            json!([{ "ref": "repo-root-uuid", "dependsOn": [] }])
        );
        assert_eq!(
            base["metadata"]["lifecycles"],
            json!([{ "phase": "pre-build" }])
        );
        let tools = base["metadata"]["tools"]["components"].as_array().unwrap();
        assert!(tools.iter().any(|t| {
            t["name"] == env!("CARGO_PKG_NAME") && t["version"] == env!("CARGO_PKG_VERSION")
        }));
    }

    #[test]
    fn apply_formulation_appends_plugin_tool_alongside_trivy_without_duplicates() {
        let merged = merge_toolchain_bom(&[], &json!({})).unwrap();
        let mut base = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "metadata": {
                "tools": {
                    "components": [
                        { "type": "application", "name": "trivy", "version": "0.76.2" }
                    ]
                }
            },
            "components": []
        });
        apply_formulation_toolchain(&mut base, merged).unwrap();
        let merged_again = merge_toolchain_bom(&[], &json!({})).unwrap();
        apply_formulation_toolchain(&mut base, merged_again).unwrap();

        let tools = base["metadata"]["tools"]["components"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "trivy");
        assert_eq!(tools[1]["name"], env!("CARGO_PKG_NAME"));
        assert_eq!(tools[1]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            base["metadata"]["lifecycles"],
            json!([{ "phase": "pre-build" }])
        );
    }

    #[test]
    fn normalizes_vcs_urls_and_strips_credentials() {
        assert_eq!(
            normalize_vcs_url("https://github.com/WJ44/trivy-plugin-mise.git").as_deref(),
            Some("https://github.com/WJ44/trivy-plugin-mise")
        );
        assert_eq!(
            normalize_vcs_url("git+https://x-access-token:secret@github.com/WJ44/harness.git")
                .as_deref(),
            Some("https://github.com/WJ44/harness")
        );
        assert_eq!(
            normalize_vcs_url("git@github.com:WJ44/harness.git").as_deref(),
            Some("https://github.com/WJ44/harness")
        );
        assert_eq!(
            normalize_vcs_url("ssh://git@gitlab.com/org/sub/repo.git").as_deref(),
            Some("https://gitlab.com/org/sub/repo")
        );
        assert_eq!(
            normalize_vcs_url("github:WJ44/trivy-plugin-mise").as_deref(),
            Some("https://github.com/WJ44/trivy-plugin-mise")
        );
        assert_eq!(normalize_vcs_url("/tmp/local-bare.git"), None);
        assert_eq!(normalize_vcs_url("file:///tmp/repo"), None);
    }

    #[test]
    fn derives_metadata_from_supported_manifests() {
        let tmp = tempfile::tempdir().unwrap();

        // package.json (scoped npm package + object repository)
        let npm_dir = tmp.path().join("npm");
        fs::create_dir_all(&npm_dir).unwrap();
        fs::write(
            npm_dir.join("package.json"),
            r#"{"name":"@acme/web-ui","version":"2.1.0","repository":{"type":"git","url":"git+https://github.com/acme/web-ui.git"}}"#,
        )
        .unwrap();
        let npm_meta = derive_component_metadata(&npm_dir);
        assert_eq!(npm_meta.name.as_deref(), Some("@acme/web-ui"));
        assert_eq!(npm_meta.version.as_deref(), Some("2.1.0"));
        assert_eq!(
            npm_meta.vcs_url.as_deref(),
            Some("https://github.com/acme/web-ui")
        );
        assert_eq!(npm_meta.purl_backend.as_deref(), Some("npm:@acme/web-ui"));

        // pyproject.toml (PEP 621)
        let py_dir = tmp.path().join("py");
        fs::create_dir_all(&py_dir).unwrap();
        fs::write(
            py_dir.join("pyproject.toml"),
            "[project]\nname = \"my_cli\"\nversion = \"0.4.2\"\n[project.urls]\nRepository = \"https://github.com/acme/my-cli\"\n",
        )
        .unwrap();
        let py_meta = derive_component_metadata(&py_dir);
        assert_eq!(py_meta.name.as_deref(), Some("my_cli"));
        assert_eq!(py_meta.version.as_deref(), Some("0.4.2"));
        assert_eq!(
            py_meta.vcs_url.as_deref(),
            Some("https://github.com/acme/my-cli")
        );
        assert_eq!(py_meta.purl_backend.as_deref(), Some("pipx:my_cli"));

        // go.mod
        let go_dir = tmp.path().join("go");
        fs::create_dir_all(&go_dir).unwrap();
        fs::write(
            go_dir.join("go.mod"),
            "module github.com/acme/go-service\n\ngo 1.24.0\n",
        )
        .unwrap();
        let go_meta = derive_component_metadata(&go_dir);
        assert_eq!(go_meta.name.as_deref(), Some("github.com/acme/go-service"));
        assert_eq!(
            go_meta.vcs_url.as_deref(),
            Some("https://github.com/acme/go-service")
        );
        assert_eq!(
            go_meta.purl_backend.as_deref(),
            Some("go:github.com/acme/go-service")
        );
    }

    #[test]
    fn enrich_component_metadata_preserves_bom_ref_and_applies_overrides() {
        let project_dir = tempfile::tempdir().unwrap();
        let derived = DerivedComponentMetadata {
            name: Some("derived-app".to_string()),
            version: Some("1.0.0".to_string()),
            vcs_url: Some("https://github.com/acme/derived-app".to_string()),
            purl_backend: Some("cargo:derived-app".to_string()),
        };

        // Case 1: Version override updates PURL cleanly while keeping bom-ref and Trivy properties.
        let mut bom_ver_override = json!({
            "metadata": {
                "component": {
                    "bom-ref": "trivy-root-uuid",
                    "type": "application",
                    "name": ".",
                    "properties": [{ "name": "aquasecurity:trivy:SchemaVersion", "value": "2" }]
                }
            }
        });
        let ver_overrides = ComponentMetadataOverrides {
            name: None,
            version: Some("1.2.3".to_string()),
            supplier: Some("Acme Corp".to_string()),
            authors: vec!["Alice".to_string(), "Bob".to_string()],
        };
        enrich_component_metadata(
            &mut bom_ver_override,
            &MetadataEnrichment {
                project_root: project_dir.path(),
                derived: &derived,
                overrides: &ver_overrides,
            },
            false,
        )
        .unwrap();

        let comp = &bom_ver_override["metadata"]["component"];
        assert_eq!(comp["bom-ref"], "trivy-root-uuid");
        assert_eq!(comp["name"], "derived-app");
        assert_eq!(comp["version"], "1.2.3");
        assert_eq!(comp["purl"], "pkg:cargo/derived-app@1.2.3");
        assert_eq!(comp["supplier"], json!({ "name": "Acme Corp" }));
        assert_eq!(
            comp["authors"],
            json!([{ "name": "Alice" }, { "name": "Bob" }])
        );
        assert_eq!(
            comp["externalReferences"],
            json!([{ "type": "vcs", "url": "https://github.com/acme/derived-app" }])
        );
        assert_eq!(
            comp["properties"],
            json!([{ "name": "aquasecurity:trivy:SchemaVersion", "value": "2" }])
        );

        // Case 2: Explicit name override replaces `.` and skips mismatched derived PURL.
        let mut bom_name_override = json!({
            "metadata": {
                "component": {
                    "bom-ref": "trivy-root-uuid",
                    "type": "application",
                    "name": "."
                }
            }
        });
        let name_overrides = ComponentMetadataOverrides {
            name: Some("custom-name".to_string()),
            version: None,
            supplier: None,
            authors: Vec::new(),
        };
        enrich_component_metadata(
            &mut bom_name_override,
            &MetadataEnrichment {
                project_root: project_dir.path(),
                derived: &derived,
                overrides: &name_overrides,
            },
            false,
        )
        .unwrap();

        assert_eq!(
            bom_name_override["metadata"]["component"]["name"],
            "custom-name"
        );
        assert_eq!(
            bom_name_override["metadata"]["component"]["version"],
            "1.0.0"
        );
        assert!(
            bom_name_override["metadata"]["component"]
                .get("purl")
                .is_none()
        );
    }
}
