use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use jsonschema::{Draft, Retrieve, Uri, Validator};
use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

// Serialize Trivy-invoking tests so concurrent threads do not race to download
// or lock the shared Trivy cache on fresh CI runners.
static TRIVY_LOCK: Mutex<()> = Mutex::new(());
static CYCLONEDX_1_7_VALIDATOR: OnceLock<Validator> = OnceLock::new();

struct VendoredCycloneDxRetriever;

impl Retrieve for VendoredCycloneDxRetriever {
    fn retrieve(&self, uri: &Uri<String>) -> Result<Value, Box<dyn Error + Send + Sync>> {
        let raw = match uri.as_str() {
            "http://cyclonedx.org/schema/bom-1.7.schema.json" => {
                include_str!("fixtures/cyclonedx/bom-1.7.schema.json")
            }
            "http://cyclonedx.org/schema/cryptography-defs.schema.json" => {
                include_str!("fixtures/cyclonedx/cryptography-defs.schema.json")
            }
            "http://cyclonedx.org/schema/jsf-0.82.schema.json" => {
                include_str!("fixtures/cyclonedx/jsf-0.82.schema.json")
            }
            "http://cyclonedx.org/schema/spdx.schema.json" => {
                include_str!("fixtures/cyclonedx/spdx.schema.json")
            }
            other => {
                return Err(format!("unexpected external schema URI: {other}").into());
            }
        };
        Ok(serde_json::from_str(raw)?)
    }
}

fn cyclonedx_1_7_validator() -> &'static Validator {
    CYCLONEDX_1_7_VALIDATOR.get_or_init(|| {
        let schema: Value =
            serde_json::from_str(include_str!("fixtures/cyclonedx/bom-1.7.schema.json"))
                .expect("vendored bom-1.7.schema.json should be valid JSON");
        jsonschema::options()
            .with_draft(Draft::Draft7)
            .with_retriever(VendoredCycloneDxRetriever)
            .should_validate_formats(true)
            .build(&schema)
            .expect("vendored CycloneDX 1.7 schema should compile offline")
    })
}

fn validate_cyclonedx_1_7(bom: &Value) -> Result<(), String> {
    let errors = cyclonedx_1_7_validator().iter_errors(bom).into_errors();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.to_string())
    }
}

fn assert_valid_cyclonedx_1_7(bom: &Value) {
    if let Err(err) = validate_cyclonedx_1_7(bom) {
        panic!("BOM failed CycloneDX 1.7 schema validation:\n{err}");
    }
}

fn lock_trivy() -> MutexGuard<'static, ()> {
    TRIVY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_trivy-plugin-mise"))
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_all(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

fn copy_harness_mise_lock_as_root(dst_dir: &Path) {
    let raw = fs::read_to_string(repo_root().join(".config/mise/mise.lock")).unwrap();
    let adjusted = raw.replace("path = \"locks/", "path = \".mise/locks/");
    fs::write(dst_dir.join("mise.lock"), adjusted).unwrap();
    copy_dir_all(
        &repo_root().join(".config/mise/locks"),
        &dst_dir.join(".mise/locks"),
    );
}

fn collect_purls(components: &[Value]) -> HashSet<String> {
    components
        .iter()
        .filter_map(|c| c.get("purl").and_then(Value::as_str).map(str::to_string))
        .collect()
}

#[test]
fn sbom_formulation_mode_on_repo_with_app_lockfile_and_mise_lock() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();
    fs::copy(
        repo_root().join("Cargo.toml"),
        project_dir.join("Cargo.toml"),
    )
    .unwrap();
    fs::copy(
        repo_root().join("Cargo.lock"),
        project_dir.join("Cargo.lock"),
    )
    .unwrap();
    copy_dir_all(&repo_root().join("src"), &project_dir.join("src"));
    copy_harness_mise_lock_as_root(&project_dir);

    let output_path = tmp.path().join("sbom.cdx.json");

    let output = bin()
        .args([
            "sbom",
            "--platform",
            "linux-x64",
            "--output",
            output_path.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom command");

    assert!(
        output.status.success(),
        "sbom failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output_path.is_file(), "output file should be created");

    let raw = fs::read_to_string(&output_path).unwrap();
    let bom: Value = serde_json::from_str(&raw).unwrap();
    assert_valid_cyclonedx_1_7(&bom);

    assert_eq!(
        bom["$schema"],
        "http://cyclonedx.org/schema/bom-1.7.schema.json"
    );
    assert_eq!(bom["bomFormat"], "CycloneDX");
    assert_eq!(bom["specVersion"], "1.7");

    // Top-level components[] contains shipped Cargo dependencies, NOT mise tools.
    let top_components = bom["components"]
        .as_array()
        .expect("top-level components[] should be an array");
    let top_purls = collect_purls(top_components);
    assert!(
        top_purls.iter().any(|p| p.starts_with("pkg:cargo/clap@")),
        "expected shipped Cargo dependency in top-level components[]"
    );
    assert!(
        !top_purls.iter().any(|p| p.starts_with("pkg:npm/prettier@")),
        "mise tool prettier must not leak into top-level components[]"
    );

    // formulation[] contains mise.lock tools (with hashes & mise:* props), .mise/locks/ transitive deps,
    // and workflow metadata describing the mise toolchain.
    let formulation = bom["formulation"]
        .as_array()
        .expect("formulation[] should be populated");
    assert!(!formulation.is_empty());
    assert_eq!(formulation[0]["bom-ref"], "mise-toolchain");

    let workflows = formulation[0]["workflows"]
        .as_array()
        .expect("formulation[0].workflows should be an array");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0]["bom-ref"], "workflow:mise-toolchain");
    assert_eq!(workflows[0]["uid"], "mise-toolchain");
    assert_eq!(workflows[0]["name"], "mise development and build toolchain");
    assert!(
        workflows[0]["description"]
            .as_str()
            .is_some_and(|d| !d.is_empty()),
        "expected non-empty workflow description"
    );
    assert_eq!(
        workflows[0]["taskTypes"],
        serde_json::json!(["build", "lint", "test", "scan"])
    );

    let formula_components = formulation[0]["components"]
        .as_array()
        .expect("formulation[0].components should be an array");
    let formula_purls = collect_purls(formula_components);

    assert!(
        formula_purls
            .iter()
            .any(|p| p.starts_with(common::lefthook_purl_prefix())),
        "expected lefthook from mise.lock in formulation[]"
    );
    assert!(
        formula_purls.contains(common::prettier_purl()),
        "expected prettier in formulation[]"
    );
    assert!(
        formula_purls.contains(common::commitlint_purl()),
        "expected @commitlint/cli in formulation[]"
    );
    assert!(
        formula_components.len() > 15,
        "expected transitive .mise/locks/ dependencies in formulation[], got {}",
        formula_components.len()
    );

    // Verify lefthook has group/name, scope, platform hash, externalReferences hashes, and mise:* properties.
    let lefthook = formula_components
        .iter()
        .find(|c| {
            c.get("purl")
                .and_then(Value::as_str)
                .is_some_and(|p| p.starts_with(common::lefthook_purl_prefix()))
        })
        .expect("lefthook component present");
    assert_eq!(lefthook["group"], "evilmartians");
    assert_eq!(lefthook["name"], "lefthook");
    assert_eq!(lefthook["scope"], "excluded");
    assert!(
        !lefthook["hashes"].as_array().unwrap().is_empty(),
        "expected platform hashes on lefthook when --platform linux-x64 is set"
    );
    assert!(
        !lefthook["externalReferences"][0]["hashes"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected distribution externalReferences[].hashes[] on lefthook"
    );
    assert!(
        lefthook["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mise:tool" && p["value"] == "lefthook")
    );

    let commitlint = formula_components
        .iter()
        .find(|c| c.get("purl").and_then(Value::as_str) == Some(common::commitlint_purl()))
        .expect("@commitlint/cli component present");
    assert_eq!(commitlint["group"], "@commitlint");
    assert_eq!(commitlint["name"], "cli");
    assert_eq!(commitlint["scope"], "excluded");

    // Ensure unique bom-refs across formulation components.
    let bom_refs: Vec<&str> = formula_components
        .iter()
        .filter_map(|c| c.get("bom-ref").and_then(Value::as_str))
        .collect();
    let unique_refs: HashSet<&str> = bom_refs.iter().copied().collect();
    assert_eq!(bom_refs.len(), unique_refs.len(), "bom-refs must be unique");

    // Top-level dependencies[] includes both shipped Cargo graph and analyzed toolchain graphs without polluting root.
    let dependencies = bom["dependencies"]
        .as_array()
        .expect("top-level dependencies[] should be an array");
    let dep_refs: Vec<&str> = dependencies
        .iter()
        .filter_map(|d| d.get("ref").and_then(Value::as_str))
        .collect();
    let unique_dep_refs: HashSet<&str> = dep_refs.iter().copied().collect();
    assert_eq!(
        dep_refs.len(),
        unique_dep_refs.len(),
        "dependencies[].ref entries must be unique"
    );

    let repo_root_ref = bom["metadata"]["component"]["bom-ref"]
        .as_str()
        .expect("metadata.component.bom-ref should be present");
    assert_eq!(
        workflows[0]["outputs"],
        serde_json::json!([{
            "type": "artifact",
            "resource": { "ref": repo_root_ref }
        }]),
        "workflow outputs should link back to metadata.component.bom-ref"
    );
    let workflow_resource_refs: Vec<&str> = workflows[0]["resourceReferences"]
        .as_array()
        .expect("workflow resourceReferences should be an array")
        .iter()
        .filter_map(|r| r.get("ref").and_then(Value::as_str))
        .collect();
    assert!(workflow_resource_refs.contains(&common::prettier_purl()));
    assert!(workflow_resource_refs.contains(&common::commitlint_purl()));
    assert!(
        workflow_resource_refs
            .iter()
            .any(|r| r.starts_with(common::lefthook_purl_prefix())),
        "workflow resourceReferences should include lefthook"
    );

    let repo_root_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some(repo_root_ref))
        .expect("repository root should have a dependencies[] entry");
    let repo_root_depends_on: Vec<&str> = repo_root_dep["dependsOn"]
        .as_array()
        .expect("repository root dependsOn should be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !repo_root_depends_on.contains(&"mise-toolchain"),
        "repository root dependsOn must not include mise-toolchain"
    );
    assert!(
        !repo_root_depends_on
            .iter()
            .any(|r| r.starts_with("pkg:npm/prettier@")
                || r.starts_with("pkg:github/evilmartians/lefthook@")),
        "repository root dependsOn must not include mise toolchain nodes"
    );

    assert!(
        !dependencies
            .iter()
            .any(|d| d.get("ref").and_then(Value::as_str) == Some("mise-toolchain")),
        "top-level dependencies[] in formulation mode must not use formula bom-ref as graph root"
    );
    assert!(
        !dependencies.iter().any(|d| {
            d.get("ref")
                .and_then(Value::as_str)
                .is_some_and(|r| r.starts_with("pkg:github/evilmartians/lefthook@"))
        }),
        "opaque binary tool lefthook must not appear as a dependencies[] ref"
    );

    let prettier_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some(common::prettier_purl()))
        .expect("analyzed dependency-free tool prettier should have a dependencies[] entry");
    assert!(
        prettier_dep["dependsOn"].as_array().unwrap().is_empty(),
        "analyzed leaf tool prettier should declare dependsOn: []"
    );

    let commitlint_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some(common::commitlint_purl()))
        .expect("expected transitive dependency entry for @commitlint/cli");
    assert!(
        !commitlint_dep["dependsOn"].as_array().unwrap().is_empty(),
        "expected @commitlint/cli to retain transitive dependsOn edges"
    );

    let compositions = bom["compositions"]
        .as_array()
        .expect("compositions[] should be populated");
    let unknown_comp = compositions
        .iter()
        .find(|c| c.get("aggregate").and_then(Value::as_str) == Some("unknown"))
        .expect("compositions[] should declare unknown coverage for opaque binaries");
    let unknown_deps: Vec<&str> = unknown_comp["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        unknown_deps
            .iter()
            .any(|r| r.starts_with(common::lefthook_purl_prefix())),
        "opaque binary lefthook should be declared under compositions[unknown]"
    );
    assert!(
        !unknown_deps.contains(&common::prettier_purl()),
        "analyzed prettier must not appear under compositions[unknown]"
    );

    let complete_comp = compositions
        .iter()
        .find(|c| c.get("aggregate").and_then(Value::as_str) == Some("complete"))
        .expect("compositions[] should declare complete coverage for resolved sidecar graphs");
    let complete_deps: Vec<&str> = complete_comp["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(complete_deps.contains(&common::prettier_purl()));
    assert!(complete_deps.contains(&common::commitlint_purl()));

    // Formulation output must be accepted by `trivy sbom` without regressions.
    let trivy_out = Command::new("trivy")
        .args(["sbom", "--quiet", output_path.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on formulation output");
    assert!(
        trivy_out.status.success(),
        "trivy sbom failed on formulation output with status {}: {}",
        trivy_out.status,
        String::from_utf8_lossy(&trivy_out.stderr)
    );
}

#[test]
fn sbom_formulation_mode_on_mise_only_repo_has_empty_components_and_populated_formulation() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp mise-only repo");
    copy_harness_mise_lock_as_root(tmp.path());

    let output_path = tmp.path().join("sbom.cdx.json");
    let output = bin()
        .args([
            "sbom",
            "--output",
            output_path.to_str().unwrap(),
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .expect("run sbom on mise-only repo");

    assert!(
        output.status.success(),
        "sbom failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    assert_eq!(bom["bomFormat"], "CycloneDX");
    assert_eq!(bom["specVersion"], "1.7");

    let top_components = bom["components"].as_array().unwrap();
    assert!(
        top_components.is_empty(),
        "mise-only repo should have empty top-level components[], got {}",
        top_components.len()
    );

    assert_eq!(bom["formulation"][0]["bom-ref"], "mise-toolchain");
    let workflows = bom["formulation"][0]["workflows"]
        .as_array()
        .expect("formulation[0].workflows should be populated");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0]["bom-ref"], "workflow:mise-toolchain");
    assert_eq!(workflows[0]["uid"], "mise-toolchain");
    assert_eq!(
        workflows[0]["taskTypes"],
        serde_json::json!(["build", "lint", "test", "scan"])
    );

    let formula_components = bom["formulation"][0]["components"]
        .as_array()
        .expect("formulation[0].components should be populated");
    assert!(
        formula_components.len() > 15,
        "expected mise.lock + .mise/locks/ components in formulation[]"
    );

    let dependencies = bom["dependencies"]
        .as_array()
        .expect("dependencies[] should be populated on mise-only repo");
    assert!(
        dependencies.len() > 2,
        "expected root and analyzed toolchain entries in dependencies[], got {}",
        dependencies.len()
    );

    let repo_root_ref = bom["metadata"]["component"]["bom-ref"]
        .as_str()
        .expect("metadata.component.bom-ref should be present");
    assert_eq!(
        workflows[0]["outputs"],
        serde_json::json!([{
            "type": "artifact",
            "resource": { "ref": repo_root_ref }
        }])
    );
    let workflow_resource_refs: Vec<&str> = workflows[0]["resourceReferences"]
        .as_array()
        .expect("workflow resourceReferences should be populated")
        .iter()
        .filter_map(|r| r.get("ref").and_then(Value::as_str))
        .collect();
    assert!(workflow_resource_refs.contains(&common::commitlint_purl()));

    let repo_root_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some(repo_root_ref))
        .expect("empty repo root should remain in dependencies[]");
    assert!(
        repo_root_dep["dependsOn"].as_array().unwrap().is_empty(),
        "empty repo root dependsOn must remain empty"
    );

    assert!(
        !dependencies
            .iter()
            .any(|d| d.get("ref").and_then(Value::as_str) == Some("mise-toolchain")),
        "formulation mode dependencies[] must not use formula bom-ref"
    );
    assert!(
        dependencies
            .iter()
            .any(|d| d.get("ref").and_then(Value::as_str) == Some(common::commitlint_purl())),
        "expected @commitlint/cli graph root in dependencies[]"
    );
    let compositions = bom["compositions"]
        .as_array()
        .expect("compositions[] should be populated on mise-only repo");
    assert!(
        compositions
            .iter()
            .any(|c| c.get("aggregate").and_then(Value::as_str) == Some("unknown"))
    );
    assert!(
        compositions
            .iter()
            .any(|c| c.get("aggregate").and_then(Value::as_str) == Some("complete"))
    );

    let trivy_out = Command::new("trivy")
        .args(["sbom", "--quiet", output_path.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on mise-only formulation output");
    assert!(
        trivy_out.status.success(),
        "trivy sbom failed on mise-only formulation output with status {}: {}",
        trivy_out.status,
        String::from_utf8_lossy(&trivy_out.stderr)
    );
}

#[test]
fn sbom_components_mode_emits_valid_cyclonedx_accepted_by_trivy_sbom() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();
    fs::copy(
        repo_root().join("Cargo.toml"),
        project_dir.join("Cargo.toml"),
    )
    .unwrap();
    fs::copy(
        repo_root().join("Cargo.lock"),
        project_dir.join("Cargo.lock"),
    )
    .unwrap();
    copy_harness_mise_lock_as_root(&project_dir);

    let output_path = tmp.path().join("sbom-tools.cdx.json");

    let output = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--output",
            output_path.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom --mode components");

    assert!(
        output.status.success(),
        "sbom --mode components failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    assert_eq!(bom["bomFormat"], "CycloneDX");
    assert_eq!(bom["specVersion"], "1.7");
    assert!(bom.get("formulation").is_none());

    let components = bom["components"].as_array().unwrap();
    let purls = collect_purls(components);
    assert!(purls.contains(common::prettier_purl()));
    assert!(purls.contains(common::commitlint_purl()));
    assert!(
        !purls.iter().any(|p| p.starts_with("pkg:cargo/clap@")),
        "standalone toolchain SBOM should not include shipped Cargo dependencies"
    );

    // Without --platform, multi-platform distribution externalReferences still carry hashes.
    let lefthook = components
        .iter()
        .find(|c| {
            c.get("purl")
                .and_then(Value::as_str)
                .is_some_and(|p| p.starts_with(common::lefthook_purl_prefix()))
        })
        .expect("lefthook in components mode");
    assert_eq!(lefthook["group"], "evilmartians");
    assert_eq!(lefthook["name"], "lefthook");
    assert_eq!(lefthook["scope"], "excluded");
    assert!(lefthook.get("hashes").is_none());
    let ext_refs = lefthook["externalReferences"]
        .as_array()
        .expect("lefthook externalReferences");
    let dist_refs: Vec<&Value> = ext_refs
        .iter()
        .filter(|r| r["type"] == "distribution")
        .collect();
    assert!(dist_refs.len() > 1);
    assert!(
        dist_refs.iter().all(|r| {
            r["hashes"]
                .as_array()
                .is_some_and(|h| !h.is_empty() && h[0]["alg"] == "SHA-256")
        }),
        "expected SHA-256 hashes on all multi-platform distribution externalReferences"
    );
    assert!(
        ext_refs.iter().any(|r| {
            r["type"] == "vcs" && r["url"] == "https://github.com/evilmartians/lefthook"
        }),
        "expected vcs externalReference on lefthook"
    );

    let dependencies = bom["dependencies"].as_array().unwrap();
    assert!(
        dependencies.len() > 1,
        "expected dependency graph entries in --mode components"
    );
    let root_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some("mise-toolchain"))
        .expect("components mode metadata.component bom-ref should anchor dependencies[]");
    let root_depends_on: Vec<&str> = root_dep["dependsOn"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(root_depends_on.contains(&common::prettier_purl()));
    assert!(
        root_depends_on
            .iter()
            .any(|r| r.starts_with(common::lefthook_purl_prefix()))
    );
    assert!(
        !dependencies.iter().any(|d| {
            d.get("ref")
                .and_then(Value::as_str)
                .is_some_and(|r| r.starts_with("pkg:github/evilmartians/lefthook@"))
        }),
        "opaque binary lefthook must not appear as a dependencies[] ref in components mode"
    );
    let prettier_dep = dependencies
        .iter()
        .find(|d| d.get("ref").and_then(Value::as_str) == Some(common::prettier_purl()))
        .expect("analyzed prettier leaf should appear in components mode dependencies[]");
    assert!(prettier_dep["dependsOn"].as_array().unwrap().is_empty());

    let compositions = bom["compositions"]
        .as_array()
        .expect("components mode should emit compositions[]");
    assert!(
        compositions
            .iter()
            .any(|c| c.get("aggregate").and_then(Value::as_str) == Some("unknown"))
    );
    assert!(
        compositions
            .iter()
            .any(|c| c.get("aggregate").and_then(Value::as_str) == Some("complete"))
    );

    // Acceptance criterion: passing --mode components output to `trivy sbom` succeeds with exit code 0.
    let trivy_out = Command::new("trivy")
        .args(["sbom", "--quiet", output_path.to_str().unwrap()])
        .output()
        .expect("run trivy sbom");

    assert!(
        trivy_out.status.success(),
        "trivy sbom failed with status {}: {}",
        trivy_out.status,
        String::from_utf8_lossy(&trivy_out.stderr)
    );
}

#[test]
fn sbom_succeeds_on_v4_lockfile_with_provenance_and_sidecars() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();

    // Start from the repo's harness lockfile & sidecars, upgrade header to lockfile_version = 4,
    // and add a v4 npm tool entry with `provenance = { repository = "..." }`.
    copy_harness_mise_lock_as_root(&project_dir);
    let raw = fs::read_to_string(project_dir.join("mise.lock")).unwrap();
    let v4_lock = format!(
        "{}\n[[tools.\"npm:@sigstore/bundle\"]]\nversion = \"3.1.0\"\nbackend = \"npm:@sigstore/bundle\"\nspecifiers = [\"3.1.0\"]\nprovenance = {{ repository = \"github.com/sigstore/sigstore-js\" }}\n",
        raw.replacen("lockfile_version = 3", "lockfile_version = 4", 1)
    );
    fs::write(project_dir.join("mise.lock"), v4_lock).unwrap();

    // Formulation mode
    let formulation_out = tmp.path().join("sbom-v4-formulation.cdx.json");
    let output = bin()
        .args([
            "sbom",
            "--platform",
            "linux-x64",
            "--output",
            formulation_out.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom on v4 lockfile");
    assert!(
        output.status.success(),
        "sbom formulation mode failed on v4 lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&formulation_out).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    let formula_components = bom["formulation"][0]["components"]
        .as_array()
        .expect("formulation[0].components should be populated");
    let bundle = formula_components
        .iter()
        .find(|c| c.get("purl").and_then(Value::as_str) == Some("pkg:npm/%40sigstore/bundle@3.1.0"))
        .expect("v4 npm:@sigstore/bundle component should be present");
    assert!(
        bundle["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mise:provenance:repository"
                && p["value"] == "github.com/sigstore/sigstore-js"),
        "expected mise:provenance:repository property on @sigstore/bundle"
    );

    let trivy_formulation = Command::new("trivy")
        .args(["sbom", "--quiet", formulation_out.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on v4 formulation output");
    assert!(
        trivy_formulation.status.success(),
        "trivy sbom failed on v4 formulation output: {}",
        String::from_utf8_lossy(&trivy_formulation.stderr)
    );

    // Components mode
    let components_out = tmp.path().join("sbom-v4-components.cdx.json");
    let comp_output = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--platform",
            "linux-x64",
            "--output",
            components_out.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom --mode components on v4 lockfile");
    assert!(
        comp_output.status.success(),
        "sbom components mode failed on v4 lockfile: {}",
        String::from_utf8_lossy(&comp_output.stderr)
    );

    let comp_bom: Value =
        serde_json::from_str(&fs::read_to_string(&components_out).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&comp_bom);
    let comp_purls = collect_purls(comp_bom["components"].as_array().unwrap());
    assert!(comp_purls.contains("pkg:npm/%40sigstore/bundle@3.1.0"));
    assert!(comp_purls.contains(common::prettier_purl()));

    let trivy_components = Command::new("trivy")
        .args(["sbom", "--quiet", components_out.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on v4 components output");
    assert!(
        trivy_components.status.success(),
        "trivy sbom failed on v4 components output: {}",
        String::from_utf8_lossy(&trivy_components.stderr)
    );
}

#[test]
fn sbom_succeeds_on_v5_lockfile_with_package_pins_and_sidecars() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();

    // Start from the repo's harness lockfile & sidecars, upgrade header to lockfile_version = 5,
    // and add v5 top-level package-pins / package-pin-conflicts tables plus provenance.
    copy_harness_mise_lock_as_root(&project_dir);
    let raw = fs::read_to_string(project_dir.join("mise.lock")).unwrap();
    let v5_lock = format!(
        "{}\n[package-pins.\"npm:@sigstore/bundle\"]\nrepository = \"github.com/sigstore/sigstore-js\"\n\n[package-pin-conflicts]\n\"npm:example\" = [\"github.com/org/repo-a\", \"github.com/org/repo-b\"]\n\n[[tools.\"npm:@sigstore/bundle\"]]\nversion = \"3.1.0\"\nbackend = \"npm:@sigstore/bundle\"\nspecifiers = [\"3.1.0\"]\nprovenance = {{ repository = \"github.com/sigstore/sigstore-js\" }}\n",
        raw.replacen("lockfile_version = 3", "lockfile_version = 5", 1)
    );
    fs::write(project_dir.join("mise.lock"), v5_lock).unwrap();

    let formulation_out = tmp.path().join("sbom-v5-formulation.cdx.json");
    let output = bin()
        .args([
            "sbom",
            "--platform",
            "linux-x64",
            "--output",
            formulation_out.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom on v5 lockfile");
    assert!(
        output.status.success(),
        "sbom formulation mode failed on v5 lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&formulation_out).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    let formula_components = bom["formulation"][0]["components"]
        .as_array()
        .expect("formulation[0].components should be populated");
    let bundle = formula_components
        .iter()
        .find(|c| c.get("purl").and_then(Value::as_str) == Some("pkg:npm/%40sigstore/bundle@3.1.0"))
        .expect("v5 npm:@sigstore/bundle component should be present");
    assert!(
        bundle["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mise:provenance:repository"
                && p["value"] == "github.com/sigstore/sigstore-js"),
        "expected mise:provenance:repository property on @sigstore/bundle"
    );

    let trivy_formulation = Command::new("trivy")
        .args(["sbom", "--quiet", formulation_out.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on v5 formulation output");
    assert!(
        trivy_formulation.status.success(),
        "trivy sbom failed on v5 formulation output: {}",
        String::from_utf8_lossy(&trivy_formulation.stderr)
    );
}

#[test]
fn sbom_succeeds_on_v6_lockfile_with_skills_and_sidecars() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();

    // Start from the repo's harness lockfile & sidecars, upgrade header to lockfile_version = 6,
    // and add v6 [[skills.<name>]] entries plus v4+ provenance.
    copy_harness_mise_lock_as_root(&project_dir);
    let raw = fs::read_to_string(project_dir.join("mise.lock")).unwrap();
    let v6_lock = format!(
        "{}\n[[skills.agent-skills]]\nsource = \"github:example/agent-skills\"\npath = \"skills/review\"\nref = \"main\"\ncommit = \"0123456789abcdef0123456789abcdef01234567\"\nchecksum = \"blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n\n[[skills.\"release-notes\"]]\nsource = \"github:example/release-skills\"\npath = \"skills/notes\"\nversion = \"1.2.0\"\ntag = \"v1.2.0\"\ncommit = \"89abcdef0123456789abcdef0123456789abcdef\"\nchecksum = \"blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\n\n[[tools.\"npm:@sigstore/bundle\"]]\nversion = \"3.1.0\"\nbackend = \"npm:@sigstore/bundle\"\nspecifiers = [\"3.1.0\"]\nprovenance = {{ repository = \"github.com/sigstore/sigstore-js\" }}\n",
        raw.replacen("lockfile_version = 3", "lockfile_version = 6", 1)
    );
    fs::write(project_dir.join("mise.lock"), v6_lock).unwrap();

    // Formulation mode
    let formulation_out = tmp.path().join("sbom-v6-formulation.cdx.json");
    let output = bin()
        .args([
            "sbom",
            "--platform",
            "linux-x64",
            "--output",
            formulation_out.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom on v6 lockfile");
    assert!(
        output.status.success(),
        "sbom formulation mode failed on v6 lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&formulation_out).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    let formula_components = bom["formulation"][0]["components"]
        .as_array()
        .expect("formulation[0].components should be populated");
    let bundle = formula_components
        .iter()
        .find(|c| c.get("purl").and_then(Value::as_str) == Some("pkg:npm/%40sigstore/bundle@3.1.0"))
        .expect("v6 npm:@sigstore/bundle component should be present");
    assert!(
        bundle["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mise:provenance:repository"
                && p["value"] == "github.com/sigstore/sigstore-js"),
        "expected mise:provenance:repository property on @sigstore/bundle"
    );
    assert!(
        !formula_components.iter().any(|c| {
            let name = c.get("name").and_then(Value::as_str);
            name == Some("agent-skills") || name == Some("release-notes")
        }),
        "[[skills.*]] entries must not be emitted in formulation components"
    );

    let trivy_formulation = Command::new("trivy")
        .args(["sbom", "--quiet", formulation_out.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on v6 formulation output");
    assert!(
        trivy_formulation.status.success(),
        "trivy sbom failed on v6 formulation output: {}",
        String::from_utf8_lossy(&trivy_formulation.stderr)
    );

    // Components mode
    let components_out = tmp.path().join("sbom-v6-components.cdx.json");
    let comp_output = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--platform",
            "linux-x64",
            "--output",
            components_out.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom --mode components on v6 lockfile");
    assert!(
        comp_output.status.success(),
        "sbom components mode failed on v6 lockfile: {}",
        String::from_utf8_lossy(&comp_output.stderr)
    );

    let comp_bom: Value =
        serde_json::from_str(&fs::read_to_string(&components_out).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&comp_bom);
    let top_components = comp_bom["components"].as_array().unwrap();
    let comp_purls = collect_purls(top_components);
    assert!(comp_purls.contains("pkg:npm/%40sigstore/bundle@3.1.0"));
    assert!(comp_purls.contains(common::prettier_purl()));
    assert!(
        !top_components.iter().any(|c| {
            let name = c.get("name").and_then(Value::as_str);
            name == Some("agent-skills") || name == Some("release-notes")
        }),
        "[[skills.*]] entries must not be emitted in components mode"
    );

    let trivy_components = Command::new("trivy")
        .args(["sbom", "--quiet", components_out.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on v6 components output");
    assert!(
        trivy_components.status.success(),
        "trivy sbom failed on v6 components output: {}",
        String::from_utf8_lossy(&trivy_components.stderr)
    );
}

#[test]
fn sbom_discovers_this_repository_layered_config_mise_and_root_layout() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let output_path = tmp.path().join("repo-sbom.cdx.json");

    let output = bin()
        .args([
            "sbom",
            "--platform",
            "linux-x64",
            "--output",
            output_path.to_str().unwrap(),
            repo_root().to_str().unwrap(),
        ])
        .output()
        .expect("run sbom on repository root");

    assert!(
        output.status.success(),
        "sbom on repository root failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("warning: omitting unconfigured tool"),
        "expected zero unconfigured tool warnings on repository itself:\n{stderr}"
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    let top_purls = collect_purls(bom["components"].as_array().unwrap());
    assert!(
        top_purls.iter().any(|p| p.starts_with("pkg:cargo/clap@")),
        "expected Cargo dependencies in top-level components[]"
    );
    assert!(
        !top_purls.iter().any(|p| p.starts_with("pkg:npm/prettier@")),
        ".config/mise/locks/ must not leak into top-level components[]"
    );

    let formula_components = bom["formulation"][0]["components"]
        .as_array()
        .expect("formulation[0].components should be populated");
    let formula_purls = collect_purls(formula_components);

    // Tool from root `mise.toml` + `mise.lock`.
    assert!(
        formula_purls.contains(common::rust_purl()),
        "expected rust from root mise.lock in formulation[]"
    );
    let rust = formula_components
        .iter()
        .find(|c| c.get("purl").and_then(Value::as_str) == Some(common::rust_purl()))
        .expect("rust component");
    assert!(rust.get("group").is_none());
    assert_eq!(rust["name"], "rust");
    assert_eq!(rust["scope"], "excluded");

    // Tools from `.config/mise/conf.d/harness.toml` + `.config/mise/mise.lock`.
    let rumdl = formula_components
        .iter()
        .find(|c| {
            c.get("purl")
                .and_then(Value::as_str)
                .is_some_and(|p| p.starts_with("pkg:github/rvben/rumdl@"))
        })
        .expect("rumdl component");
    assert_eq!(rumdl["group"], "rvben");
    assert_eq!(rumdl["name"], "rumdl");
    assert_eq!(rumdl["scope"], "excluded");

    let plugin = formula_components
        .iter()
        .find(|c| {
            c.get("purl")
                .and_then(Value::as_str)
                .is_some_and(|p| p.starts_with("pkg:github/wj44/trivy-plugin-mise@"))
        })
        .expect("trivy-plugin-mise component");
    assert_eq!(plugin["group"], "WJ44");
    assert_eq!(plugin["name"], "trivy-plugin-mise");
    assert_eq!(plugin["scope"], "excluded");
    assert!(
        formula_purls
            .iter()
            .any(|p| p.starts_with(common::lefthook_purl_prefix())),
        "expected lefthook from .config/mise/mise.lock in formulation[]"
    );
    assert!(
        formula_purls.contains(common::prettier_purl()),
        "expected prettier from .config/mise/mise.lock in formulation[]"
    );
    assert!(
        formula_purls.contains(common::commitlint_purl()),
        "expected @commitlint/cli from .config/mise/mise.lock in formulation[]"
    );
    // Transitive sidecar dependencies from `.config/mise/locks/`.
    assert!(
        formula_components.len() > 20,
        "expected transitive .config/mise/locks/ dependencies in formulation[], got {}",
        formula_components.len()
    );

    let trivy_out = Command::new("trivy")
        .args(["sbom", "--quiet", output_path.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on layered repository output");
    assert!(
        trivy_out.status.success(),
        "trivy sbom failed on layered repository output: {}",
        String::from_utf8_lossy(&trivy_out.stderr)
    );
}

#[test]
fn sbom_filters_stale_lockfile_tools_and_excludes_their_sidecars_with_stderr_warnings() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();

    // Copy harness lockfile + sidecars (contains prettier, commitlint, lefthook, etc.)
    copy_harness_mise_lock_as_root(&project_dir);
    // Declare ONLY `npm:prettier` and `lefthook` in `mise.toml` so `npm:@commitlint/cli` and others are stale.
    fs::write(
        project_dir.join("mise.toml"),
        format!(
            "[tools]\n\"npm:prettier\" = \"{}\"\nlefthook = \"{}\"\n",
            common::prettier_version(),
            common::lefthook_version()
        ),
    )
    .unwrap();

    let output_path = tmp.path().join("filtered.cdx.json");
    let output = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--output",
            output_path.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom with stale lock entries");

    assert!(
        output.status.success(),
        "sbom failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .contains("warning: omitting unconfigured tool `npm:@commitlint/cli` from `mise.lock`"),
        "expected stderr warning for omitted npm:@commitlint/cli:\n{stderr}"
    );
    assert!(
        stderr.contains("warning: omitting unconfigured tool `shfmt` from `mise.lock`"),
        "expected stderr warning for omitted shfmt:\n{stderr}"
    );

    let bom: Value = serde_json::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&bom);
    let purls = collect_purls(bom["components"].as_array().unwrap());

    assert!(purls.contains(common::prettier_purl()));
    assert!(
        purls
            .iter()
            .any(|p| p.starts_with(common::lefthook_purl_prefix()))
    );
    assert!(
        !purls.contains(common::commitlint_purl()),
        "stale @commitlint/cli must be omitted from SBOM"
    );
    assert!(
        !purls
            .iter()
            .any(|p| p.starts_with("pkg:npm/%40commitlint/")),
        "transitive sidecar dependencies of stale @commitlint/cli must be omitted from SBOM"
    );
    assert!(
        !purls.iter().any(|p| p.starts_with("pkg:github/mvdan/sh@")),
        "stale shfmt must be omitted from SBOM"
    );
}

#[test]
fn sbom_include_local_and_repeatable_custom_mise_config_and_lock_flags() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(project_dir.join(".config/mise")).unwrap();
    fs::create_dir_all(project_dir.join("custom")).unwrap();

    // Standard layered configs + local override.
    fs::write(
        project_dir.join(".config/mise/config.toml"),
        "[tools]\nshfmt = \"3.14.1\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join(".config/mise/mise.lock"),
        "lockfile_version = 3\n\n[[tools.shfmt]]\nversion = \"3.14.1\"\nbackend = \"aqua:mvdan/sh\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("mise.local.toml"),
        "[tools]\nripgrep = \"16.0.0\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("mise.local.lock"),
        "lockfile_version = 3\n\n[[tools.ripgrep]]\nversion = \"16.0.0\"\nbackend = \"aqua:BurntSushi/ripgrep\"\n",
    )
    .unwrap();

    // Default (without --include-local): includes shfmt, excludes ripgrep.
    let default_out = bin()
        .args(["sbom", "--mode", "components"])
        .arg(&project_dir)
        .output()
        .expect("run sbom without --include-local");
    assert!(default_out.status.success());
    let default_bom: Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&default_bom);
    let default_purls = collect_purls(default_bom["components"].as_array().unwrap());
    assert!(default_purls.contains("pkg:github/mvdan/sh@3.14.1"));
    assert!(!default_purls.contains("pkg:github/burntsushi/ripgrep@16.0.0"));

    // With --include-local: includes both shfmt and local ripgrep.
    let local_out = bin()
        .args(["sbom", "--mode", "components", "--include-local"])
        .arg(&project_dir)
        .output()
        .expect("run sbom with --include-local");
    assert!(local_out.status.success());
    let local_bom: Value = serde_json::from_slice(&local_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&local_bom);
    let local_purls = collect_purls(local_bom["components"].as_array().unwrap());
    assert!(local_purls.contains("pkg:github/mvdan/sh@3.14.1"));
    assert!(local_purls.contains("pkg:github/burntsushi/ripgrep@16.0.0"));

    // Repeatable --mise-config and --mise-lock override standard discovery.
    fs::write(
        project_dir.join("custom/base.toml"),
        "[tools]\ntombi = \"1.11.3\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("custom/extra.toml"),
        "[tools]\nyq = \"4.54.3\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("custom/base.lock"),
        "lockfile_version = 3\n\n[[tools.tombi]]\nversion = \"1.11.3\"\nbackend = \"aqua:tombi-toml/tombi\"\n\n[[tools.stale]]\nversion = \"1.0.0\"\nbackend = \"core:stale\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("custom/extra.lock"),
        "lockfile_version = 3\n\n[[tools.yq]]\nversion = \"4.54.3\"\nbackend = \"aqua:mikefarah/yq\"\n",
    )
    .unwrap();

    let custom_out = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--mise-config",
            "custom/base.toml",
            "--mise-config",
            "custom/extra.toml",
            "--mise-lock",
            "custom/base.lock",
            "--mise-lock",
            "custom/extra.lock",
        ])
        .arg(&project_dir)
        .output()
        .expect("run sbom with custom repeatable flags");
    assert!(
        custom_out.status.success(),
        "custom sbom failed: {}",
        String::from_utf8_lossy(&custom_out.stderr)
    );
    let custom_stderr = String::from_utf8_lossy(&custom_out.stderr);
    assert!(
        custom_stderr
            .contains("warning: omitting unconfigured tool `stale` from `custom/base.lock`"),
        "expected stale warning from custom/base.lock:\n{custom_stderr}"
    );
    let custom_bom: Value = serde_json::from_slice(&custom_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&custom_bom);
    let custom_purls = collect_purls(custom_bom["components"].as_array().unwrap());
    assert!(custom_purls.contains("pkg:github/tombi-toml/tombi@1.11.3"));
    assert!(custom_purls.contains("pkg:github/mikefarah/yq@4.54.3"));
    assert!(!custom_purls.contains("pkg:github/mvdan/sh@3.14.1"));
    assert!(!custom_purls.contains("pkg:generic/stale@1.0.0"));

    // Missing explicit --mise-config fails with a clear error.
    let missing_out = bin()
        .args(["sbom", "--mise-config", "does-not-exist.toml"])
        .arg(&project_dir)
        .output()
        .expect("run sbom with missing explicit config");
    assert!(!missing_out.status.success());
    assert!(
        String::from_utf8_lossy(&missing_out.stderr).contains("does-not-exist.toml"),
        "expected missing path in stderr"
    );
}

#[test]
fn sbom_handles_bare_cwd_relative_and_external_mise_lock_with_sidecars() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    let external_dir = tmp.path().join("external");
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(&external_dir).unwrap();

    // Case 1: Bare cwd-relative `--mise-lock custom.lock` targeting another project_dir,
    // with sidecar living next to `custom.lock` in `external_dir/locks/...`.
    copy_dir_all(
        &repo_root().join(".config/mise/locks/npm-prettier"),
        &external_dir.join("locks/npm-prettier"),
    );
    fs::write(
        external_dir.join("custom.lock"),
        format!(
            r#"lockfile_version = 3

[[tools."npm:prettier"]]
version = "{v}"
aube = {{ path = "locks/npm-prettier/{v}" }}
backend = "npm:prettier"
"#,
            v = common::prettier_version()
        ),
    )
    .unwrap();

    let cwd_rel_out = bin()
        .current_dir(&external_dir)
        .args([
            "sbom",
            "--mode",
            "components",
            "--mise-lock",
            "custom.lock",
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom with bare cwd-relative --mise-lock");
    assert!(
        cwd_rel_out.status.success(),
        "expected bare cwd-relative --mise-lock to succeed, stderr:\n{}",
        String::from_utf8_lossy(&cwd_rel_out.stderr)
    );
    let cwd_bom: Value = serde_json::from_slice(&cwd_rel_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&cwd_bom);
    let cwd_purls = collect_purls(cwd_bom["components"].as_array().unwrap());
    assert!(cwd_purls.contains(common::prettier_purl()));

    // Case 2: External `--mise-lock /outside/project-sidecar.lock` whose sidecar path falls back
    // to `<project_dir>/.mise/locks/npm-prettier/<version>`.
    copy_dir_all(
        &repo_root().join(".config/mise/locks/npm-prettier"),
        &project_dir.join(".mise/locks/npm-prettier"),
    );
    let external_lock = external_dir.join("project-sidecar.lock");
    fs::write(
        &external_lock,
        format!(
            r#"lockfile_version = 3

[[tools."npm:prettier"]]
version = "{v}"
aube = {{ path = ".mise/locks/npm-prettier/{v}" }}
backend = "npm:prettier"
"#,
            v = common::prettier_version()
        ),
    )
    .unwrap();

    let ext_out = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--mise-lock",
            external_lock.to_str().unwrap(),
            project_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run sbom with external --mise-lock referencing project_root sidecar");
    assert!(
        ext_out.status.success(),
        "expected external --mise-lock with project_root sidecar to succeed, stderr:\n{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let ext_bom: Value = serde_json::from_slice(&ext_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&ext_bom);
    let ext_purls = collect_purls(ext_bom["components"].as_array().unwrap());
    assert!(ext_purls.contains(common::prettier_purl()));
}

#[test]
fn sbom_empty_repository_emits_valid_cyclonedx_1_7_in_both_modes() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp empty repo");

    // Default formulation mode on a completely empty directory.
    let form_out = bin()
        .args(["sbom"])
        .arg(tmp.path())
        .output()
        .expect("run sbom formulation mode on empty repo");
    assert!(
        form_out.status.success(),
        "sbom formulation mode failed on empty repo: {}",
        String::from_utf8_lossy(&form_out.stderr)
    );
    let form_bom: Value = serde_json::from_slice(&form_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&form_bom);
    assert_eq!(
        form_bom["$schema"],
        "http://cyclonedx.org/schema/bom-1.7.schema.json"
    );
    assert_eq!(form_bom["specVersion"], "1.7");
    assert!(form_bom["components"].as_array().unwrap().is_empty());
    assert!(form_bom.get("formulation").is_none());

    // Standalone components mode on a completely empty directory.
    let comp_out = bin()
        .args(["sbom", "--mode", "components"])
        .arg(tmp.path())
        .output()
        .expect("run sbom components mode on empty repo");
    assert!(
        comp_out.status.success(),
        "sbom components mode failed on empty repo: {}",
        String::from_utf8_lossy(&comp_out.stderr)
    );
    let comp_bom: Value = serde_json::from_slice(&comp_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&comp_bom);
    assert_eq!(
        comp_bom["$schema"],
        "http://cyclonedx.org/schema/bom-1.7.schema.json"
    );
    assert_eq!(comp_bom["specVersion"], "1.7");
    assert!(comp_bom["components"].as_array().unwrap().is_empty());
    assert!(comp_bom.get("formulation").is_none());
}

#[test]
fn sbom_components_mode_platform_filtering_emits_valid_cyclonedx_1_7() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();
    copy_harness_mise_lock_as_root(&project_dir);

    for platform in ["linux-x64", "macos-arm64", "windows-x64", "freebsd-x64"] {
        let out = bin()
            .args(["sbom", "--mode", "components", "--platform", platform])
            .arg(&project_dir)
            .output()
            .expect("run sbom --mode components --platform");
        assert!(
            out.status.success(),
            "sbom --mode components --platform {platform} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bom: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_valid_cyclonedx_1_7(&bom);
        assert_eq!(bom["specVersion"], "1.7");

        let lefthook = bom["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| {
                c.get("purl")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.starts_with("pkg:github/evilmartians/lefthook@"))
            })
            .expect("lefthook should remain present across platforms");

        if platform == "freebsd-x64" {
            assert!(
                lefthook.get("hashes").is_none(),
                "unmatched platform should omit platform hashes cleanly"
            );
        } else {
            assert!(
                lefthook["hashes"].as_array().is_some_and(|h| !h.is_empty()),
                "matched platform {platform} should include platform hashes"
            );
        }
    }
}

#[test]
fn cyclonedx_1_7_schema_validator_rejects_invalid_bom_structures() {
    let minimal_valid = json!({
        "$schema": "http://cyclonedx.org/schema/bom-1.7.schema.json",
        "bomFormat": "CycloneDX",
        "specVersion": "1.7",
        "serialNumber": "urn:uuid:3e671687-395b-41f5-a30f-a58921a69b79",
        "version": 1,
        "metadata": {
            "timestamp": "2026-12-01T00:00:00Z",
            "component": {
                "bom-ref": "app-root",
                "type": "application",
                "name": "example-app"
            }
        },
        "components": [],
        "dependencies": [
            { "ref": "app-root", "dependsOn": [] }
        ]
    });
    assert!(
        validate_cyclonedx_1_7(&minimal_valid).is_ok(),
        "minimal CycloneDX 1.7 BOM should validate"
    );

    let invalid_cases: [(&str, Value); 8] = [
        (
            "missing required specVersion",
            json!({ "bomFormat": "CycloneDX" }),
        ),
        (
            "wrong bomFormat enum",
            json!({ "bomFormat": "SPDX", "specVersion": "1.7" }),
        ),
        (
            "unexpected top-level property",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "unexpectedField": true
            }),
        ),
        (
            "malformed serialNumber",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "serialNumber": "not-a-uuid-urn"
            }),
        ),
        (
            "invalid component type enum",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "components": [
                    { "type": "invalid-type", "name": "foo" }
                ]
            }),
        ),
        (
            "invalid hash algorithm enum",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "components": [
                    {
                        "type": "library",
                        "name": "foo",
                        "hashes": [{ "alg": "NOT-A-HASH", "content": "deadbeef" }]
                    }
                ]
            }),
        ),
        (
            "invalid formulation workflow taskTypes enum",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "formulation": [
                    {
                        "bom-ref": "mise-toolchain",
                        "workflows": [
                            {
                                "bom-ref": "workflow:mise-toolchain",
                                "uid": "mise-toolchain",
                                "taskTypes": ["not-a-task-type"]
                            }
                        ]
                    }
                ]
            }),
        ),
        (
            "invalid metadata timestamp format",
            json!({
                "bomFormat": "CycloneDX",
                "specVersion": "1.7",
                "metadata": {
                    "timestamp": "not-an-rfc3339-timestamp"
                }
            }),
        ),
    ];

    for (label, invalid_bom) in invalid_cases {
        let result = validate_cyclonedx_1_7(&invalid_bom);
        assert!(
            result.is_err(),
            "expected invalid BOM case `{label}` to fail CycloneDX 1.7 schema validation"
        );
    }
}

#[test]
fn sbom_enriches_metadata_from_git_and_manifest_in_formulation_and_components_modes() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let git_repo = tmp.path().join("git-only-project");
    fs::create_dir_all(&git_repo).unwrap();
    copy_harness_mise_lock_as_root(&git_repo);

    // Initialize a git repository with no language manifest, an origin remote, and an annotated/lightweight tag.
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&git_repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&[
        "remote",
        "add",
        "origin",
        "git@github.com:acme/sample-harness.git",
    ]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "chore: initial fixture"]);
    run_git(&["tag", "v2.3.4"]);

    // Run formulation mode with `.` as PATH to ensure `.` is replaced by derived metadata.
    let formulation_out = bin()
        .current_dir(&git_repo)
        .args(["sbom", "."])
        .output()
        .expect("run sbom . in git repo");
    assert!(
        formulation_out.status.success(),
        "sbom failed: {}",
        String::from_utf8_lossy(&formulation_out.stderr)
    );

    let form_bom: Value = serde_json::from_slice(&formulation_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&form_bom);
    assert_eq!(form_bom["metadata"]["component"]["name"], "sample-harness");
    assert_eq!(form_bom["metadata"]["component"]["version"], "2.3.4");
    assert_eq!(
        form_bom["metadata"]["component"]["purl"],
        "pkg:github/acme/sample-harness@2.3.4"
    );
    assert_eq!(
        form_bom["metadata"]["component"]["externalReferences"],
        serde_json::json!([
            { "type": "vcs", "url": "https://github.com/acme/sample-harness" }
        ])
    );
    assert_eq!(
        form_bom["metadata"]["lifecycles"],
        serde_json::json!([{ "phase": "pre-build" }])
    );
    let form_tools = form_bom["metadata"]["tools"]["components"]
        .as_array()
        .expect("metadata.tools.components should be an array");
    assert!(form_tools.iter().any(|t| t["name"] == "trivy"));
    assert!(
        form_tools.iter().any(|t| {
            t["name"] == env!("CARGO_PKG_NAME") && t["version"] == env!("CARGO_PKG_VERSION")
        }),
        "expected trivy-plugin-mise in formulation metadata.tools.components"
    );

    // Run components mode on the same git-only repo.
    let comp_out = bin()
        .args(["sbom", "--mode", "components"])
        .arg(&git_repo)
        .output()
        .expect("run sbom --mode components on git repo");
    assert!(comp_out.status.success());

    let comp_bom: Value = serde_json::from_slice(&comp_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&comp_bom);
    assert_eq!(
        comp_bom["metadata"]["component"]["bom-ref"],
        "mise-toolchain"
    );
    assert_eq!(comp_bom["metadata"]["component"]["name"], "sample-harness");
    assert_eq!(comp_bom["metadata"]["component"]["version"], "2.3.4");
    assert_eq!(
        comp_bom["metadata"]["component"]["purl"],
        "pkg:github/acme/sample-harness@2.3.4"
    );
    assert_eq!(
        comp_bom["metadata"]["lifecycles"],
        serde_json::json!([{ "phase": "pre-build" }])
    );
    let comp_tools = comp_bom["metadata"]["tools"]["components"]
        .as_array()
        .expect("components mode metadata.tools.components should be an array");
    assert!(comp_tools.iter().any(|t| {
        t["name"] == env!("CARGO_PKG_NAME") && t["version"] == env!("CARGO_PKG_VERSION")
    }));
}

#[test]
fn sbom_supports_cli_and_env_overrides_for_metadata_component() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("project");
    fs::create_dir_all(&project_dir).unwrap();
    fs::copy(
        repo_root().join("Cargo.toml"),
        project_dir.join("Cargo.toml"),
    )
    .unwrap();
    fs::copy(
        repo_root().join("Cargo.lock"),
        project_dir.join("Cargo.lock"),
    )
    .unwrap();
    copy_dir_all(&repo_root().join("src"), &project_dir.join("src"));
    copy_harness_mise_lock_as_root(&project_dir);

    // Environment variable overrides apply in formulation mode.
    let env_path = tmp.path().join("env-sbom.cdx.json");
    let env_out = bin()
        .args(["sbom", "--output", env_path.to_str().unwrap()])
        .arg(&project_dir)
        .env("TRIVY_PLUGIN_MISE_COMPONENT_NAME", "env-product")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_VERSION", "9.8.7")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_SUPPLIER", "Env Supplier LLC")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_AUTHORS", "Alice, Bob")
        .output()
        .expect("run sbom with env overrides");
    assert!(
        env_out.status.success(),
        "sbom with env overrides failed: {}",
        String::from_utf8_lossy(&env_out.stderr)
    );

    let env_bom: Value = serde_json::from_str(&fs::read_to_string(&env_path).unwrap()).unwrap();
    assert_valid_cyclonedx_1_7(&env_bom);
    assert_eq!(env_bom["metadata"]["component"]["name"], "env-product");
    assert_eq!(env_bom["metadata"]["component"]["version"], "9.8.7");
    assert_eq!(
        env_bom["metadata"]["component"]["supplier"],
        serde_json::json!({ "name": "Env Supplier LLC" })
    );
    assert_eq!(
        env_bom["metadata"]["component"]["authors"],
        serde_json::json!([{ "name": "Alice" }, { "name": "Bob" }])
    );
    assert_eq!(
        env_bom["metadata"]["component"]["externalReferences"],
        serde_json::json!([
            { "type": "vcs", "url": "https://github.com/WJ44/trivy-plugin-mise" }
        ])
    );

    // Verify `trivy sbom` still accepts the enriched BOM.
    let trivy_check = Command::new("trivy")
        .args(["sbom", "--quiet", env_path.to_str().unwrap()])
        .output()
        .expect("run trivy sbom on env-overridden BOM");
    assert!(
        trivy_check.status.success(),
        "trivy sbom failed on env-overridden BOM: {}",
        String::from_utf8_lossy(&trivy_check.stderr)
    );

    // CLI flags take precedence over environment variables (also verify in components mode).
    let cli_out = bin()
        .args([
            "sbom",
            "--mode",
            "components",
            "--component-name",
            "cli-product",
            "--component-version",
            "3.2.1",
            "--component-supplier",
            "CLI Org",
            "--component-author",
            "Carol",
            "--component-author",
            "Dave",
        ])
        .arg(&project_dir)
        .env("TRIVY_PLUGIN_MISE_COMPONENT_NAME", "env-product")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_VERSION", "9.8.7")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_SUPPLIER", "Env Supplier LLC")
        .env("TRIVY_PLUGIN_MISE_COMPONENT_AUTHORS", "Alice, Bob")
        .output()
        .expect("run sbom with CLI overrides");
    assert!(
        cli_out.status.success(),
        "sbom with CLI overrides failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );

    let cli_bom: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&cli_bom);
    assert_eq!(
        cli_bom["metadata"]["component"]["bom-ref"],
        "mise-toolchain"
    );
    assert_eq!(cli_bom["metadata"]["component"]["name"], "cli-product");
    assert_eq!(cli_bom["metadata"]["component"]["version"], "3.2.1");
    assert_eq!(
        cli_bom["metadata"]["component"]["supplier"],
        serde_json::json!({ "name": "CLI Org" })
    );
    assert_eq!(
        cli_bom["metadata"]["component"]["authors"],
        serde_json::json!([{ "name": "Carol" }, { "name": "Dave" }])
    );
}

#[test]
fn sbom_opaque_only_tools_emit_unknown_composition_and_valid_graph_roots() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("opaque-project");
    fs::create_dir_all(&project_dir).unwrap();

    fs::write(
        project_dir.join("mise.toml"),
        "[tools]\nshfmt = \"3.14.1\"\nyq = \"4.54.3\"\n",
    )
    .unwrap();
    fs::write(
        project_dir.join("mise.lock"),
        "lockfile_version = 3\n\n[[tools.shfmt]]\nversion = \"3.14.1\"\nbackend = \"aqua:mvdan/sh\"\n\n[[tools.yq]]\nversion = \"4.54.3\"\nbackend = \"aqua:mikefarah/yq\"\n",
    )
    .unwrap();

    // Formulation mode: no formula bom-ref in dependencies[], workflow links outputs & resourceReferences,
    // and compositions[] declares unknown for both opaque binaries without emitting a complete entry.
    let form_out = bin()
        .args(["sbom"])
        .arg(&project_dir)
        .output()
        .expect("run sbom on opaque-only repo");
    assert!(
        form_out.status.success(),
        "sbom failed: {}",
        String::from_utf8_lossy(&form_out.stderr)
    );
    let form_bom: Value = serde_json::from_slice(&form_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&form_bom);
    let repo_ref = form_bom["metadata"]["component"]["bom-ref"]
        .as_str()
        .unwrap();
    assert_eq!(
        form_bom["dependencies"],
        serde_json::json!([{ "ref": repo_ref, "dependsOn": [] }])
    );
    assert_eq!(
        form_bom["formulation"][0]["workflows"][0]["resourceReferences"],
        serde_json::json!([
            { "ref": "pkg:github/mikefarah/yq@4.54.3" },
            { "ref": "pkg:github/mvdan/sh@3.14.1" }
        ])
    );
    assert_eq!(
        form_bom["formulation"][0]["workflows"][0]["outputs"],
        serde_json::json!([{
            "type": "artifact",
            "resource": { "ref": repo_ref }
        }])
    );
    assert_eq!(
        form_bom["compositions"],
        serde_json::json!([{
            "aggregate": "unknown",
            "assemblies": [
                "pkg:github/mikefarah/yq@4.54.3",
                "pkg:github/mvdan/sh@3.14.1"
            ],
            "dependencies": [
                "pkg:github/mikefarah/yq@4.54.3",
                "pkg:github/mvdan/sh@3.14.1"
            ]
        }])
    );

    // Components mode: metadata.component `mise-toolchain` lists both tools in dependsOn,
    // opaque binaries are omitted as dependency subjects, and compositions[] declares unknown.
    let comp_out = bin()
        .args(["sbom", "--mode", "components"])
        .arg(&project_dir)
        .output()
        .expect("run sbom --mode components on opaque-only repo");
    assert!(comp_out.status.success());
    let comp_bom: Value = serde_json::from_slice(&comp_out.stdout).unwrap();
    assert_valid_cyclonedx_1_7(&comp_bom);
    assert_eq!(
        comp_bom["dependencies"],
        serde_json::json!([{
            "ref": "mise-toolchain",
            "dependsOn": [
                "pkg:github/mikefarah/yq@4.54.3",
                "pkg:github/mvdan/sh@3.14.1"
            ]
        }])
    );
    assert_eq!(
        comp_bom["compositions"],
        serde_json::json!([{
            "aggregate": "unknown",
            "assemblies": [
                "pkg:github/mikefarah/yq@4.54.3",
                "pkg:github/mvdan/sh@3.14.1"
            ],
            "dependencies": [
                "pkg:github/mikefarah/yq@4.54.3",
                "pkg:github/mvdan/sh@3.14.1"
            ]
        }])
    );
}

#[test]
fn sbom_emits_new_purls_vcs_attestation_and_redacted_urls_valid_cyclonedx_1_7() {
    let _guard = lock_trivy();
    let tmp = TempDir::new().expect("create temp dir");
    let project_dir = tmp.path().join("parity-project");
    fs::create_dir_all(&project_dir).unwrap();

    fs::write(
        project_dir.join("mise.toml"),
        r#"[tools]
"gem:rubocop" = "1.75.0"
"dotnet:dotnet-ef" = "9.0.0"
"gitlab:inkscape/inkscape" = "1.4.0"
"go:github.com/foo/bar/cmd/baz" = "1.2.3"
"github:example/slsatool" = "1.0.0"
node = "26.13.1"
"#,
    )
    .unwrap();

    fs::write(
        project_dir.join("mise.lock"),
        r#"lockfile_version = 4

[[tools."gem:rubocop"]]
version = "1.75.0"
backend = "gem:rubocop"

[[tools."dotnet:dotnet-ef"]]
version = "9.0.0"
backend = "dotnet:dotnet-ef"

[[tools."gitlab:inkscape/inkscape"]]
version = "1.4.0"
backend = "gitlab:inkscape/inkscape"

[[tools."go:github.com/foo/bar/cmd/baz"]]
version = "1.2.3"
backend = "go:github.com/foo/bar/cmd/baz"

[[tools."github:example/slsatool"]]
version = "1.0.0"
backend = "github:example/slsatool"

[tools."github:example/slsatool"."platforms.linux-x64"]
checksum = "sha256:3333333333333333333333333333333333333333333333333333333333333333"
url = "https://user:secret@dl.example.com/slsatool.tar.gz?version=1.0&token=ghp_abc&X-Amz-Signature=sig123"
provenance = { slsa = { url = "https://bot:pat@att.example.com/multiple.intoto.jsonl?X-Amz-Credential=cred&fmt=jsonl" } }

[[tools.node]]
version = "26.13.1"
backend = "core:node"

[tools.node."platforms.linux-x64"]
checksum = "sha256:4444444444444444444444444444444444444444444444444444444444444444"
url = "https://user:pass@nodejs.org/dist/v26.13.1/node.tar.gz?access_token=tok&mirror=eu"
"#,
    )
    .unwrap();

    // Verify both formulation and components modes validate against CycloneDX 1.7 schema.
    for (mode, out_name) in [
        ("formulation", "formulation.cdx.json"),
        ("components", "components.cdx.json"),
    ] {
        let output_path = tmp.path().join(out_name);
        let output = bin()
            .args([
                "sbom",
                "--mode",
                mode,
                "--platform",
                "linux-x64",
                "--output",
                output_path.to_str().unwrap(),
                project_dir.to_str().unwrap(),
            ])
            .output()
            .expect("run sbom on parity project");
        assert!(
            output.status.success(),
            "sbom --mode {mode} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let bom: Value = serde_json::from_str(&fs::read_to_string(&output_path).unwrap()).unwrap();
        assert_valid_cyclonedx_1_7(&bom);

        let components = if mode == "formulation" {
            bom["formulation"][0]["components"].as_array().unwrap()
        } else {
            bom["components"].as_array().unwrap()
        };
        let purls = collect_purls(components);

        assert!(purls.contains("pkg:gem/rubocop@1.75.0"));
        assert!(purls.contains("pkg:nuget/dotnet-ef@9.0.0"));
        assert!(purls.contains(
            "pkg:generic/inkscape@1.4.0?vcs_url=https%3A%2F%2Fgitlab.com%2Finkscape%2Finkscape"
        ));
        assert!(purls.contains("pkg:golang/github.com/foo/bar@1.2.3#cmd/baz"));
        assert!(purls.contains(
            "pkg:generic/node@26.13.1?download_url=https%3A%2F%2Fnodejs.org%2Fdist%2Fv26.13.1%2Fnode.tar.gz%3Fmirror%3Deu"
        ));

        let serialized = fs::read_to_string(&output_path).unwrap();
        for leaked in [
            "user:secret",
            "user:pass",
            "bot:pat",
            "ghp_abc",
            "sig123",
            "X-Amz-Credential=cred",
            "access_token=tok",
        ] {
            assert!(
                !serialized.contains(leaked),
                "credential `{leaked}` leaked into {mode} SBOM output"
            );
        }

        let slsatool = components
            .iter()
            .find(|c| c["purl"] == "pkg:github/example/slsatool@1.0.0")
            .expect("slsatool component");
        let slsa_ext = slsatool["externalReferences"].as_array().unwrap();
        assert!(slsa_ext.iter().any(|r| {
            r["type"] == "distribution"
                && r["url"] == "https://dl.example.com/slsatool.tar.gz?version=1.0"
        }));
        assert!(slsa_ext.iter().any(|r| {
            r["type"] == "attestation"
                && r["url"] == "https://att.example.com/multiple.intoto.jsonl?fmt=jsonl"
        }));
        assert!(
            slsa_ext.iter().any(|r| {
                r["type"] == "vcs" && r["url"] == "https://github.com/example/slsatool"
            })
        );
        assert!(
            slsatool["properties"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "mise:platform:linux-x64:url"
                    && p["value"] == "https://dl.example.com/slsatool.tar.gz?version=1.0")
        );

        let inkscape = components
            .iter()
            .find(|c| c["name"] == "inkscape")
            .expect("inkscape component");
        assert!(
            inkscape["externalReferences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["type"] == "vcs" && r["url"] == "https://gitlab.com/inkscape/inkscape")
        );

        let trivy_out = Command::new("trivy")
            .args(["sbom", "--quiet", output_path.to_str().unwrap()])
            .output()
            .expect("run trivy sbom on parity SBOM");
        assert!(
            trivy_out.status.success(),
            "trivy sbom failed on {mode} parity SBOM: {}",
            String::from_utf8_lossy(&trivy_out.stderr)
        );
    }
}
