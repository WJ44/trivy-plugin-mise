use std::process::ExitCode;

use clap::Parser;
use trivy_plugin_mise::cli::{Cli, Commands};
use trivy_plugin_mise::sbom::{ComponentMetadataOverrides, SbomOptions, generate_sbom, write_sbom};
use trivy_plugin_mise::scan::{ScanOptions, run_scan};

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
}

fn resolve_component_overrides(
    name: Option<String>,
    version: Option<String>,
    supplier: Option<String>,
    authors: Vec<String>,
) -> ComponentMetadataOverrides {
    let normalize_opt = |opt: Option<String>| {
        opt.map(|val| val.trim().to_string())
            .filter(|val| !val.is_empty())
    };
    let cli_authors: Vec<String> = authors
        .into_iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    let resolved_authors = if !cli_authors.is_empty() {
        cli_authors
    } else {
        non_empty_env("TRIVY_PLUGIN_MISE_COMPONENT_AUTHORS")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    ComponentMetadataOverrides {
        name: normalize_opt(name).or_else(|| non_empty_env("TRIVY_PLUGIN_MISE_COMPONENT_NAME")),
        version: normalize_opt(version)
            .or_else(|| non_empty_env("TRIVY_PLUGIN_MISE_COMPONENT_VERSION")),
        supplier: normalize_opt(supplier)
            .or_else(|| non_empty_env("TRIVY_PLUGIN_MISE_COMPONENT_SUPPLIER")),
        authors: resolved_authors,
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.into_command() {
        Commands::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Commands::Sbom {
            mode,
            output,
            platform,
            no_verify_digests,
            include_local,
            mise_config,
            mise_lock,
            component_name,
            component_version,
            component_supplier,
            component_authors,
            path,
            trivy_args,
        } => {
            let options = SbomOptions {
                mode,
                target_platform: platform,
                verify_digests: !no_verify_digests,
                include_local,
                mise_configs: mise_config,
                mise_locks: mise_lock,
                component_metadata: resolve_component_overrides(
                    component_name,
                    component_version,
                    component_supplier,
                    component_authors,
                ),
                trivy_args,
            };
            match generate_sbom(&path, &options).and_then(|bom| write_sbom(&bom, output.as_deref()))
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Scan(args) => {
            let options = ScanOptions::from(args);
            match run_scan(&options) {
                Ok(outcome) if outcome.findings_detected => {
                    let code = u8::try_from(outcome.exit_code).unwrap_or(1);
                    ExitCode::from(code)
                }
                Ok(_) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
