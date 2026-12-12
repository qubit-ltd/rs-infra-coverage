// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

//! Coverage data loading, filtering, collection, and reporting operations.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::env;
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use rustc_demangle::try_demangle;
use serde_json::Value;
use serde_json::from_str;

use crate::Config;
use crate::Thresholds;
use crate::coverage_plan::CoveragePlan;
use crate::file_coverage::FileCoverage;

#[path = "coverage_record.rs"]
mod coverage_record;
#[path = "metric_counts.rs"]
mod metric_counts;
#[path = "test_modules.rs"]
mod source_ranges;

use coverage_record::CoverageRecord;
use metric_counts::MetricCounts;
use source_ranges::test_module_ranges;

/// Loads and validates a coverage configuration file.
///
/// A missing file produces the default configuration. Reading and parsing the
/// file performs filesystem IO and returns contextual errors for invalid JSON
/// or invalid policy values.
///
/// # Parameters
///
/// * `path` - The configuration file to read.
///
/// # Returns
///
/// The parsed configuration, or the default configuration when `path` is
/// missing.
///
/// # Errors
///
/// Returns an error when the file cannot be read, contains invalid JSON, or
/// violates a supported configuration constraint.
pub fn load_config(path: &Path) -> Result<Config> {
    if !path.is_file() {
        return Ok(Config::default());
    }
    let text = fs::read_to_string(path)?;
    let config: Config = from_str(&text).context("invalid coverage configuration")?;
    validate_config(&config)?;
    Ok(config)
}

/// Resolves a relative coverage configuration path against the project root.
///
/// This function does not check whether the file exists. A missing file is
/// handled by [`load_config`], which uses the default coverage settings.
///
/// # Parameters
///
/// * `project` - The project root used to resolve a relative path.
/// * `configured` - The configured path, absolute or project-relative.
///
/// # Returns
///
/// The absolute configured path, or the path joined to `project`.
///
/// # Errors
///
/// This function currently returns no operational errors; the result type is
/// kept consistent with the public command API.
pub fn resolve_config_path(project: &Path, configured: &Path) -> Result<PathBuf> {
    if configured.is_absolute() {
        return Ok(configured.to_path_buf());
    }
    Ok(project.join(configured))
}

/// Collects LLVM coverage data and checks the resulting report.
///
/// This function creates the output parent directory, starts `cargo
/// llvm-cov`, writes the report, and then applies the configured thresholds.
///
/// # Parameters
///
/// * `project` - The project root in which Cargo is executed.
/// * `config_path` - The coverage configuration file.
/// * `output` - Optional report path; defaults to
///   `target/infra/coverage/raw.json`.
///
/// # Parameters
///
/// * `project` - The project root in which Cargo is executed.
/// * `config_path` - The coverage configuration file.
/// * `output` - Optional report path; defaults to
///   `target/infra/coverage/raw.json`.
///
/// # Errors
///
/// Returns an error when configuration loading, directory creation, process
/// startup, Cargo metadata/path validation, collection, report parsing, or
/// threshold checking fails.
pub fn collect(project: &Path, config_path: &Path, output: Option<&Path>) -> Result<()> {
    collect_with_threshold_policy(project, config_path, output, true)
}

/// Collects and reports coverage while optionally enforcing thresholds.
///
/// The report is still parsed and validated when `enforce_thresholds` is false;
/// only a shortfall against the configured percentages is allowed to succeed.
/// The resulting shortfall is printed for callers that summarize migrations.
///
/// # Parameters
///
/// * `project` - The project root in which Cargo is executed.
/// * `config_path` - The coverage configuration file.
/// * `output` - Optional path for the generated LLVM coverage report.
/// * `enforce_thresholds` - Whether coverage shortfalls should fail the call.
///
/// # Errors
///
/// Returns an error for invalid configuration, collection or report failures,
/// and for threshold shortfalls when `enforce_thresholds` is true.
pub fn collect_with_threshold_policy(
    project: &Path,
    config_path: &Path,
    output: Option<&Path>,
    enforce_thresholds: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    let build_toolchain = load_toolchain(project, "build_toolchain")?;
    let default_output = project.join("target/infra/coverage/raw.json");
    let output = output.unwrap_or(&default_output);
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut command = Command::new("cargo");
    command.args(collection_args(&config, project)?);
    command.env("RUSTUP_TOOLCHAIN", &build_toolchain);
    discard_incompatible_llvm_overrides(&mut command, project, &build_toolchain);
    let status = command
        .arg(output)
        .current_dir(project)
        .status()
        .context("failed to start cargo llvm-cov")?;
    if !status.success() {
        bail!("cargo llvm-cov failed");
    }
    check_with_threshold_policy(project, config_path, output, enforce_thresholds)
}

/// Removes inherited LLVM tool paths that cannot read the selected compiler's
/// profile data. Cargo-llvm-cov then locates the matching toolchain components.
/// # Parameters
/// * `command` - The child process that collects coverage.
/// * `project` - The project directory used to resolve the executables.
/// * `toolchain` - The Rust toolchain selected for coverage collection.
fn discard_incompatible_llvm_overrides(command: &mut Command, project: &Path, toolchain: &str) {
    let mut overrides = ["LLVM_COV", "LLVM_PROFDATA"]
        .into_iter()
        .filter_map(|name| env::var_os(name).map(|path| (name, path)))
        .peekable();
    if overrides.peek().is_none() {
        return;
    }

    let rustc = env::var_os("RUSTC")
        .or_else(|| env::var_os("CARGO_BUILD_RUSTC"))
        .unwrap_or_else(|| "rustc".into());
    let expected = reported_llvm_version(
        Command::new(rustc)
            .arg("-vV")
            .env("RUSTUP_TOOLCHAIN", toolchain)
            .current_dir(project),
    );
    for (name, path) in overrides {
        let actual = reported_llvm_version(
            Command::new(path)
                .arg("--version")
                .env("RUSTUP_TOOLCHAIN", toolchain)
                .current_dir(project),
        );
        if expected.is_none() || actual != expected {
            command.env_remove(name);
            eprintln!(
                "warning: ignoring {name} override (LLVM {}, expected {})",
                actual.as_deref().unwrap_or("unknown"),
                expected.as_deref().unwrap_or("unknown"),
            );
        }
    }
}

/// Reads the numeric LLVM release from a compiler or LLVM tool version probe.
/// # Parameters
/// * `command` - A configured version probe.
/// # Returns
/// The LLVM release when the command succeeds and reports one.
fn reported_llvm_version(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).lines().find_map(|line| {
        let version = line.trim_start().strip_prefix("LLVM version")?;
        let version = version.trim_start_matches(':').trim_start();
        let version = version
            .split(|character: char| !character.is_ascii_digit() && character != '.')
            .next()?;
        (!version.is_empty()).then(|| version.to_owned())
    })
}

/// Runs Clippy with the configured optional coverage cfg flag.
///
/// This function starts `cargo clippy` in `project`. When enabled by the
/// argument, configuration, or environment, it sets `RUSTFLAGS` for that
/// child process only.
///
/// # Parameters
///
/// * `project` - The project root in which Clippy is executed.
/// * `config_path` - The coverage configuration file.
/// * `coverage_cfg` - Explicitly enables `--cfg coverage` when true.
///
/// # Errors
///
/// Returns an error when configuration loading, process startup, or Clippy
/// execution fails.
pub fn clippy(project: &Path, config_path: &Path, coverage_cfg: bool) -> Result<()> {
    let config = load_config(config_path)?;
    let clippy_toolchain = load_toolchain(project, "clippy_toolchain")?;
    let use_coverage_cfg = coverage_cfg
        || config.clippy.coverage_cfg
        || config.coverage_cfg_clippy
        || env::var("RUN_COVERAGE_CFG_CLIPPY").as_deref() == Ok("1");
    let mut command = Command::new("cargo");
    command.args(["clippy", "--all-targets", "--all-features", "--", "-D", "warnings"]);
    command.env("RUSTUP_TOOLCHAIN", clippy_toolchain);
    if use_coverage_cfg {
        command.env("RUSTFLAGS", "--cfg coverage");
    }
    let status = command
        .current_dir(project)
        .status()
        .context("failed to start cargo clippy")?;
    if !status.success() {
        bail!("cargo clippy failed");
    }
    Ok(())
}

/// Loads the configured Cargo toolchain from the shared defaults file.
///
/// # Parameters
///
/// * `project` - The project root containing `.infra/tools/defaults.toml`.
/// * `field` - The toolchain key to read from the defaults file.
///
/// # Errors
///
/// Returns an error when the file is missing, unreadable, malformed, or does
/// not contain a non-empty string for `field`.
fn load_toolchain(project: &Path, field: &str) -> Result<String> {
    let path = project.join(".infra/tools/defaults.toml");
    match fs::symlink_metadata(&path) {
        Ok(_) => ensure_regular_file(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("missing {field} in {}", path.display());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect tool defaults path {}", path.display()));
        }
    }
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read shared tool defaults {}", path.display()))?;
    let defaults: toml::Value =
        toml::from_str(&contents).with_context(|| format!("invalid tool defaults TOML {}", path.display()))?;
    let toolchain = defaults
        .get(field)
        .and_then(toml::Value::as_str)
        .with_context(|| format!("missing or non-string {field} in {}", path.display()))?;
    ensure!(!toolchain.trim().is_empty(), "empty {field} in {}", path.display());
    Ok(toolchain.to_owned())
}

/// Ensures a present defaults path resolves to a regular file.
///
/// # Parameters
///
/// * `path` - Shared defaults file to inspect.
///
/// # Errors
///
/// Returns an error when metadata cannot be read or the path is not a file.
fn ensure_regular_file(path: &Path) -> Result<()> {
    let metadata =
        fs::metadata(path).with_context(|| format!("failed to inspect tool defaults path {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "tool defaults path is not a regular file: {}",
        path.display()
    );
    Ok(())
}

/// Builds the stable argument list for `cargo llvm-cov`.
///
/// The returned arguments omit the output path, which is appended by
/// [`collect`].
///
/// # Errors
///
/// Returns an error when Cargo metadata, package selection, or configured
/// filesystem paths cannot be validated.
///
/// # Parameters
///
/// * `config` - The validated coverage configuration.
/// * `project` - The project root containing the Cargo manifest.
///
/// # Returns
///
/// The Cargo subcommand and stable options required to collect coverage.
fn collection_args(config: &Config, project: &Path) -> Result<Vec<String>> {
    let plan = CoveragePlan::load(project, config)?;
    let mut args = vec!["llvm-cov".into()];
    args.extend(plan.cargo_args);
    if config.continuous_mode {
        args.push("--continuous-mode".into());
    }
    args.extend(["--all-features".into(), "--json".into(), "--output-path".into()]);
    Ok(args)
}

/// Checks the selected files against configured coverage thresholds.
///
/// The input report is read from disk; files outside configured source roots
/// or listed as exemptions are ignored. Selected metric hit counts are summed
/// before comparison, so larger source files contribute proportionally more.
///
/// # Errors
///
/// Returns an error when configuration or report parsing fails, no files are
/// selected, Cargo metadata or configured paths are invalid, a source root has
/// no report files, or a threshold comparison fails. Lines and regions require
/// strictly greater coverage; functions and branches allow equality.
///
/// # Parameters
///
/// * `project` - The project root used to interpret source directories.
/// * `config_path` - The coverage configuration file to load.
/// * `input` - The LLVM coverage JSON report to read.
pub fn check(project: &Path, config_path: &Path, input: &Path) -> Result<()> {
    check_with_threshold_policy(project, config_path, input, true)
}

/// Parses and reports coverage, allowing a caller to ignore percentage gaps.
///
/// Invalid configuration, missing source files, and malformed reports remain
/// errors regardless of `enforce_thresholds`.
///
/// # Parameters
///
/// * `project` - The project root used to resolve package source roots.
/// * `config_path` - The coverage configuration file.
/// * `input` - The LLVM coverage JSON report.
/// * `enforce_thresholds` - Whether threshold shortfalls should fail the call.
///
/// # Errors
///
/// Returns an error when configuration or report parsing fails, no files are
/// selected, or enforced thresholds are not met.
fn check_with_threshold_policy(
    project: &Path,
    config_path: &Path,
    input: &Path,
    enforce_thresholds: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    let selected = select_files(project, &config, read_files(input)?)?;
    if selected.is_empty() {
        bail!("coverage report contains no files selected by the configured source roots");
    }
    report_files(project, &selected);
    let failures = threshold_failures(&config.thresholds, &selected);
    if !failures.is_empty() {
        report_thresholds(&config.thresholds, &selected, false);
        if enforce_thresholds {
            bail!("coverage thresholds failed: {}", failures.join(", "));
        }
        println!("Coverage thresholds failed (ignored): {}", failures.join(", "));
        return Ok(());
    }
    report_thresholds(&config.thresholds, &selected, true);
    Ok(())
}

/// Reports selected coverage files without applying thresholds.
///
/// The input report is read from disk and filtered using the configured source
/// roots and exemptions before being printed to standard output.
///
/// # Errors
///
/// Returns an error when configuration or report parsing fails, or when no
/// files are selected, Cargo metadata or configured paths are invalid, or any
/// source root has no report files. The source checkout must be available.
///
/// # Parameters
///
/// * `project` - The project root used to interpret source directories.
/// * `config_path` - The coverage configuration file to load.
/// * `input` - The LLVM coverage JSON report to read.
pub fn report(project: &Path, config_path: &Path, input: &Path) -> Result<()> {
    let config = load_config(config_path)?;
    let selected = select_files(project, &config, read_files(input)?)?;
    if selected.is_empty() {
        bail!("coverage report contains no files selected by the configured source roots");
    }
    report_files(project, &selected);
    Ok(())
}

/// Validates all configured scope, threshold, and path constraints.
///
/// # Errors
///
/// Returns an error identifying the first unsupported scope, invalid threshold,
/// empty package name, or unsafe path encountered.
///
/// # Parameters
///
/// * `config` - The configuration values to validate before execution.
fn validate_config(config: &Config) -> Result<()> {
    if config.exclude_packages.iter().any(|name| name.is_empty()) {
        bail!("exclude_packages must contain non-empty strings");
    }
    if let Some(scope) = config.scope.as_deref()
        && !matches!(scope, "default-members" | "workspace" | "package")
    {
        bail!("scope must be one of default-members, workspace, or package");
    }
    for (name, threshold) in [
        ("lines", config.thresholds.lines),
        ("functions", config.thresholds.functions),
        ("regions", config.thresholds.regions),
    ] {
        if threshold.is_none() {
            bail!("{name} coverage threshold cannot be disabled");
        }
    }
    if has_duplicates(&config.exclude_packages) {
        bail!("exclude_packages must not contain duplicates");
    }
    if config.source_dirs.values().any(Vec::is_empty) {
        bail!("each source_dirs array must be non-empty");
    }
    for threshold in [
        config.thresholds.lines,
        config.thresholds.functions,
        config.thresholds.regions,
        config.thresholds.branches,
    ]
    .into_iter()
    .flatten()
    {
        if !(0.0..=100.0).contains(&threshold) {
            bail!("coverage thresholds must be between 0 and 100");
        }
    }
    for (package, paths) in config.source_dirs.iter().chain(config.threshold_exempt_files.iter()) {
        if has_duplicates(paths) {
            bail!("coverage paths for package '{package}' must not contain duplicates");
        }
        if package.is_empty() || paths.iter().any(|path| !valid_relative_path(path)) {
            bail!("coverage paths must be non-empty relative paths without '..'");
        }
    }
    Ok(())
}

/// Returns whether a configuration list repeats a value, without modifying it.
///
/// # Parameters
///
/// * `values` - The ordered string values to inspect.
///
/// # Returns
///
/// `true` when a value appears more than once.
fn has_duplicates(values: &[String]) -> bool {
    values
        .iter()
        .enumerate()
        .any(|(index, value)| values[..index].contains(value))
}

/// Reports whether a path is a safe, non-empty relative path.
///
/// # Parameters
///
/// * `path` - The configuration path to validate.
///
/// # Returns
///
/// `true` when `path` is relative, non-empty, free of parent traversal, and
/// contains no control characters.
fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && !path.split('/').any(|part| part == "..")
        && !path.chars().any(|ch| ch.is_control())
}

/// Selects one metric's counts from a coverage record.
type MetricCountsGetter = fn(&CoverageRecord) -> Option<MetricCounts>;
/// Selects one metric's displayed percentage from a coverage record.
type MetricPercentGetter = fn(&CoverageRecord) -> Option<f64>;

/// Reads covered and total counts from one LLVM metric object.
/// Returns `None` when either count is absent or is not an unsigned integer.
///
/// # Parameters
///
/// * `value` - LLVM metric object containing covered and total counts.
fn metric_counts(value: Option<&Value>) -> Option<MetricCounts> {
    let value = value?;
    Some(MetricCounts {
        covered: value.get("covered")?.as_u64()?,
        count: value.get("count")?.as_u64()?,
    })
}

/// Reads file summaries and hit counts from an LLVM coverage JSON report.
///
/// # Errors
///
/// Returns an error when the file cannot be read, the JSON is malformed, the
/// `data` array is absent, or a file record has no filename.
///
/// # Parameters
///
/// * `path` - The LLVM coverage JSON report to read.
fn read_files(path: &Path) -> Result<Vec<CoverageRecord>> {
    let value: Value = from_str(&fs::read_to_string(path)?)?;
    let records = value
        .get("data")
        .and_then(Value::as_array)
        .context("coverage JSON must contain a data array")?;
    let functions_by_file = source_function_counts(records);
    let mut files = Vec::new();
    for record in records {
        for file in record.get("files").and_then(Value::as_array).into_iter().flatten() {
            let filename = file
                .get("filename")
                .and_then(Value::as_str)
                .context("coverage file has no filename")?
                .to_owned();
            let summary = file.get("summary");
            let lines = summary.and_then(|summary| summary.get("lines"));
            let summary_functions = summary.and_then(|summary| summary.get("functions"));
            let functions = match &functions_by_file {
                Some(functions) => functions.get(&filename).copied(),
                None => metric_counts(summary_functions),
            };
            let regions = summary.and_then(|summary| summary.get("regions"));
            let branches = summary.and_then(|summary| summary.get("branches"));
            let functions_percent = functions
                .filter(|counts| counts.count > 0)
                .map(|counts| counts.covered as f64 / counts.count as f64 * 100.0)
                .or_else(|| {
                    functions_by_file
                        .is_none()
                        .then(|| percent(summary_functions))
                        .flatten()
                });
            files.push(CoverageRecord {
                coverage: FileCoverage {
                    filename,
                    lines_percent: percent(lines),
                    functions_percent,
                    regions_percent: percent(regions),
                    branches_percent: percent(branches),
                },
                lines: metric_counts(lines),
                functions,
                regions: metric_counts(regions),
                branches: metric_counts(branches),
            });
        }
    }
    Ok(files)
}

/// Returns source-level function counts after ignoring test-only modules.
///
/// LLVM can report the same Rust function multiple times when Cargo builds
/// separate crate instances for unit and integration-test targets. Grouping
/// those instances by source location avoids counting one source function
/// more than once. Functions in modules named `tests` or ending in `_tests`
/// are excluded, matching the repository coverage configuration's exclusion
/// of test code.
///
/// # Parameters
///
/// * `records` - LLVM coverage records whose function instances are grouped.
///
/// # Returns
///
/// Per-file function counts, or `None` when the report omits function records.
fn source_function_counts(records: &[Value]) -> Option<BTreeMap<String, MetricCounts>> {
    let has_function_records = records.iter().any(|record| record.get("functions").is_some());
    if !has_function_records {
        return None;
    }

    let mut locations = BTreeMap::<(String, (u64, u64, u64, u64)), bool>::new();
    let mut test_ranges = HashMap::<String, Vec<(usize, usize)>>::new();
    for function in records
        .iter()
        .flat_map(|record| record.get("functions").and_then(Value::as_array).into_iter().flatten())
    {
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(filename) = function
            .get("filenames")
            .and_then(Value::as_array)
            .and_then(|filenames| filenames.first())
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(region) = function
            .get("regions")
            .and_then(Value::as_array)
            .and_then(|regions| regions.first())
            .and_then(Value::as_array)
        else {
            continue;
        };
        let Some(position) = source_position(region) else {
            continue;
        };
        if is_test_only_function(name) {
            let ranges = test_ranges
                .entry(filename.to_owned())
                .or_insert_with(|| test_module_ranges(Path::new(filename)));
            let start_line = position.0 as usize;
            if ranges.iter().any(|(start, end)| (*start..=*end).contains(&start_line)) {
                continue;
            }
            // Test-target monomorphizations of production functions carry a
            // test module in their symbol path, while their source location
            // remains outside every cfg(test) module. Keep those hits.
        }
        let covered = function.get("count").and_then(Value::as_u64).unwrap_or(0) > 0;
        locations
            .entry((filename.to_owned(), position))
            .and_modify(|already_covered| *already_covered |= covered)
            .or_insert(covered);
    }

    let mut files = BTreeMap::<String, MetricCounts>::new();
    for ((filename, _), covered) in locations {
        let counts = files.entry(filename).or_insert(MetricCounts { covered: 0, count: 0 });
        counts.count += 1;
        counts.covered += u64::from(covered);
    }
    Some(files)
}

/// Extracts a function's source extent from the first LLVM region.
///
/// # Parameters
///
/// * `region` - LLVM region coordinates for the function.
///
/// # Returns
///
/// The start and end line and column, or `None` for malformed coordinates.
fn source_position(region: &[Value]) -> Option<(u64, u64, u64, u64)> {
    Some((
        region.first()?.as_u64()?,
        region.get(1)?.as_u64()?,
        region.get(2)?.as_u64()?,
        region.get(3)?.as_u64()?,
    ))
}

/// Identifies functions whose Rust module path marks them as test code.
///
/// # Parameters
///
/// * `name` - An LLVM function symbol, mangled or already human-readable.
fn is_test_only_function(name: &str) -> bool {
    let Ok(name) = try_demangle(name) else {
        return false;
    };
    name.to_string().split("::").any(|segment| {
        let segment = segment.split_once('[').map_or(segment, |(path, _)| path);
        segment == "tests" || segment.ends_with("_tests")
    })
}

/// Extracts a percentage value from an LLVM metric object.
///
/// # Parameters
///
/// * `value` - An optional JSON metric object containing a numeric `percent`
///   field.
///
/// # Returns
///
/// The reported percentage, or `None` when the object or field is absent or
/// non-numeric.
fn percent(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| value.get("percent")).and_then(Value::as_f64)
}

/// Resolves report paths and validates that every configured root was measured.
///
/// Runs Cargo metadata and checks configured package paths through the plan.
/// Root matching precedes exemptions, so exempt files still prove their source
/// root was measured. Returns an error for an invalid plan or an unmatched
/// root.
///
/// # Parameters
///
/// * `project` - Project root used to resolve configured source roots.
/// * `config` - Coverage policy whose roots are checked.
/// * `files` - Coverage records parsed from LLVM output.
fn select_files(project: &Path, config: &Config, files: Vec<CoverageRecord>) -> Result<Vec<CoverageRecord>> {
    let plan = CoveragePlan::load(project, config)?;
    let paths: Vec<_> = files
        .iter()
        .map(|file| plan.report_path(&file.coverage.filename))
        .collect();
    for root in &plan.roots {
        if !paths.iter().any(|path| path.starts_with(root) && path != root) {
            bail!("source root '{}' matched no coverage files", root.display());
        }
    }
    Ok(files
        .into_iter()
        .zip(paths)
        .filter(|(_, path)| {
            plan.roots.iter().any(|root| path.starts_with(root) && path != root) && !plan.exemptions.contains(path)
        })
        .map(|(file, _)| file)
        .collect())
}

/// Computes threshold failures from the selected file metrics.
///
/// Each configured metric is computed from the combined covered and total
/// counts across selected files. A configured metric with no counts is
/// reported as a failure.
///
/// # Parameters
///
/// * `thresholds` - The minimum percentages to enforce.
/// * `files` - The files selected for threshold evaluation.
///
/// # Returns
///
/// A list of human-readable failures, empty when every configured threshold
/// is satisfied.
fn threshold_failures(thresholds: &Thresholds, files: &[CoverageRecord]) -> Vec<String> {
    let metrics: [(&str, Option<f64>, MetricCountsGetter, MetricPercentGetter); 4] = [
        (
            "lines",
            thresholds.lines,
            |file| file.lines,
            |file| file.coverage.lines_percent,
        ),
        (
            "functions",
            thresholds.functions,
            |file| file.functions,
            |file| file.coverage.functions_percent,
        ),
        (
            "regions",
            thresholds.regions,
            |file| file.regions,
            |file| file.coverage.regions_percent,
        ),
        (
            "branches",
            thresholds.branches,
            |file| file.branches,
            |file| file.coverage.branches_percent,
        ),
    ];
    let mut failures = Vec::new();
    for (name, threshold, counts, percentage) in metrics {
        let missing_counts = files
            .iter()
            .any(|file| percentage(file).is_some() && counts(file).is_none());
        let (covered, count) = files
            .iter()
            .filter_map(counts)
            .fold((0_u64, 0_u64), |(covered, count), metric| {
                (covered + metric.covered, count + metric.count)
            });
        let percent = if count > 0 {
            Some(covered as f64 / count as f64 * 100.0)
        } else {
            None
        };
        if let Some(threshold) = threshold {
            if missing_counts {
                failures.push(format!("{name} counts unavailable"));
            } else if let Some(percent) = percent.filter(|percent| {
                if matches!(name, "lines" | "regions") {
                    *percent <= threshold
                } else {
                    *percent < threshold
                }
            }) {
                let operator = if matches!(name, "lines" | "regions") { "<=" } else { "<" };
                failures.push(format!("{name} {operator} {threshold:.2} ({percent:.2}%)"));
            } else if percent.is_none() {
                failures.push(format!("{name} counts unavailable"));
            }
        }
    }
    failures
}

/// Prints the selected file count and metric summaries to standard output.
///
/// # Parameters
///
/// * `project` - The project root used to shorten displayed source paths.
/// * `files` - The selected coverage files whose metrics should be printed.
fn report_files(project: &Path, files: &[CoverageRecord]) {
    print!("{}", coverage_summary(project, files));
}

/// Builds the source-file coverage table shown by collection and check
/// commands.
///
/// # Parameters
///
/// * `project` - The project root used to shorten absolute source paths.
/// * `files` - The selected file records to include in the table.
///
/// # Returns
///
/// A formatted table with a trailing newline.
fn coverage_summary(project: &Path, files: &[CoverageRecord]) -> String {
    let mut output = String::from("Coverage summary:\n");

    writeln!(
        output,
        "  {:<56} {:>20} {:>20} {:>20} {:>20}",
        "Source", "Functions", "Lines", "Regions", "Branches"
    )
    .expect("writing to a String cannot fail");
    writeln!(
        output,
        "  {:<56} {:>20} {:>20} {:>20} {:>20}",
        "------", "---------", "-----", "-------", "--------"
    )
    .expect("writing to a String cannot fail");
    for file in files {
        writeln!(
            output,
            "  {:<56} {:>20} {:>20} {:>20} {:>20}",
            shorten_path(&display_source_path(project, &file.coverage.filename), 56),
            display_metric(file.functions, file.coverage.functions_percent),
            display_metric(file.lines, file.coverage.lines_percent),
            display_metric(file.regions, file.coverage.regions_percent),
            display_metric(file.branches, file.coverage.branches_percent),
        )
        .expect("writing to a String cannot fail");
    }
    output.push('\n');
    output
}

/// Converts an absolute report filename into a path relative to the project
/// root for compact, stable coverage output.
///
/// # Parameters
///
/// * `project` - The project root to strip from the report filename.
/// * `filename` - The report's source filename, which may be absolute.
///
/// # Returns
///
/// A lossy UTF-8 representation of the project-relative path when possible,
/// otherwise the original path representation.
fn display_source_path(project: &Path, filename: &str) -> String {
    Path::new(filename)
        .strip_prefix(project)
        .unwrap_or_else(|_| Path::new(filename))
        .to_string_lossy()
        .into_owned()
}

/// Formats one coverage metric with its percentage and hit counts.
///
/// # Parameters
///
/// * `counts` - Covered and total item counts, when available.
/// * `percentage` - The percentage reported by LLVM, when available.
///
/// # Returns
///
/// A percentage and count string when both inputs exist, otherwise `n/a`.
fn display_metric(counts: Option<MetricCounts>, percentage: Option<f64>) -> String {
    match (counts, percentage) {
        (Some(counts), Some(percentage)) => {
            format!("{percentage:.2}% ({}/{})", counts.covered, counts.count)
        }
        _ => "n/a".into(),
    }
}

/// Shortens long source paths while retaining their most useful suffix.
///
/// # Parameters
///
/// * `path` - The path to display.
/// * `max_length` - Maximum number of Unicode scalar values in the result.
///
/// # Returns
///
/// The original path when it fits, or a suffix prefixed with `...`.
fn shorten_path(path: &str, max_length: usize) -> String {
    if path.chars().count() <= max_length {
        return path.to_owned();
    }
    let suffix: String = path.chars().rev().take(max_length.saturating_sub(3)).collect();
    format!("...{}", suffix.chars().rev().collect::<String>())
}

/// Prints the crate-wide threshold result and actual aggregate percentages.
///
/// # Parameters
///
/// * `thresholds` - The configured minimum percentages.
/// * `files` - The selected records used to aggregate hit counts.
/// * `passed` - Whether the threshold evaluation succeeded.
fn report_thresholds(thresholds: &Thresholds, files: &[CoverageRecord], passed: bool) {
    let status = if passed { "satisfied" } else { "failed" };
    println!("Coverage thresholds {status}:");
    let metrics: [(&str, Option<f64>, MetricCountsGetter); 4] = [
        ("functions", thresholds.functions, |file| file.functions),
        ("lines", thresholds.lines, |file| file.lines),
        ("regions", thresholds.regions, |file| file.regions),
        ("branches", thresholds.branches, |file| file.branches),
    ];
    for (name, threshold, counts) in metrics {
        if let Some(threshold) = threshold {
            let (covered, count) = files
                .iter()
                .filter_map(counts)
                .fold((0_u64, 0_u64), |(covered, count), metric| {
                    (covered + metric.covered, count + metric.count)
                });
            let operator = if matches!(name, "lines" | "regions") { ">" } else { ">=" };
            if count == 0 {
                println!("  {name}: {operator} {threshold:.2}% (actual n/a)");
            } else {
                println!(
                    "  {name}: {operator} {threshold:.2}% (actual {:.2}%, {covered}/{count})",
                    covered as f64 / count as f64 * 100.0
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;
    use tempfile::tempdir;

    use super::Config;
    use super::CoverageRecord;
    use super::MetricCounts;
    use super::check;
    use super::check_with_threshold_policy;
    use super::collection_args;
    use super::coverage_summary;
    use super::load_config;
    use super::read_files;
    use super::resolve_config_path;
    use super::validate_config;
    use crate::file_coverage::FileCoverage;

    /// Confirms only percentage shortfalls are allowed by the collection
    /// policy.
    #[test]
    fn test_ignored_thresholds_keep_report_validation() {
        let project = tempdir().expect("temporary project");
        fs::create_dir_all(project.path().join("src")).expect("source directory");
        fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"coverage-policy\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        fs::write(project.path().join("src/lib.rs"), "").expect("source file");
        let report = project.path().join("report.json");
        fs::write(
            &report,
            json!({"data":[{"files":[{"filename":"src/lib.rs","summary":{
                "lines":{"covered":80,"count":100,"percent":80.0},
                "functions":{"covered":80,"count":100,"percent":80.0},
                "regions":{"covered":80,"count":100,"percent":80.0}
            }}]}]})
            .to_string(),
        )
        .expect("coverage report");
        let config = project.path().join("missing-config.json");
        assert!(check_with_threshold_policy(project.path(), &config, &report, true).is_err());
        check_with_threshold_policy(project.path(), &config, &report, false)
            .expect("percentage shortfall should be reported without failing");
        fs::write(&report, "not JSON").expect("invalid coverage report");
        assert!(check_with_threshold_policy(project.path(), &config, &report, false).is_err());
    }

    #[test]
    fn test_coverage_summary_prints_file_metrics_with_counts_and_missing_values() {
        let files = [CoverageRecord {
            coverage: FileCoverage {
                filename: "src/lib.rs".into(),
                lines_percent: Some(90.0),
                functions_percent: Some(95.0),
                regions_percent: Some(85.0),
                branches_percent: None,
            },
            lines: Some(MetricCounts { covered: 9, count: 10 }),
            functions: Some(MetricCounts { covered: 19, count: 20 }),
            regions: Some(MetricCounts { covered: 17, count: 20 }),
            branches: None,
        }];

        let summary = coverage_summary(Path::new("/project"), &files);

        assert!(summary.contains("Source"));
        assert!(summary.contains("src/lib.rs"));
        assert!(summary.contains("95.00% (19/20)"));
        assert!(summary.contains("90.00% (9/10)"));
        assert!(summary.contains("85.00% (17/20)"));
        assert!(summary.contains("n/a"));
    }

    #[test]
    fn test_coverage_summary_displays_absolute_paths_relative_to_project() {
        let files = [CoverageRecord {
            coverage: FileCoverage {
                filename: "/project/src/argument/argument_error.rs".into(),
                lines_percent: Some(100.0),
                functions_percent: Some(100.0),
                regions_percent: Some(100.0),
                branches_percent: None,
            },
            lines: Some(MetricCounts { covered: 1, count: 1 }),
            functions: Some(MetricCounts { covered: 1, count: 1 }),
            regions: Some(MetricCounts { covered: 1, count: 1 }),
            branches: None,
        }];

        let summary = coverage_summary(Path::new("/project"), &files);

        assert!(summary.contains("src/argument/argument_error.rs"));
        assert!(!summary.contains(".../project/src/argument/argument_error.rs"));
    }

    #[test]
    fn test_rejects_invalid_source_path() {
        let config = Config {
            source_dirs: [("pkg".into(), vec!["../src".into()])].into_iter().collect(),
            ..Config::default()
        };
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_applies_thresholds_to_weighted_coverage_counts() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path();
        fs::create_dir_all(project.join("src")).expect("source root");
        fs::write(project.join("src/lib.rs"), "").expect("library target");
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        let config = project.join("coverage.json");
        let input = project.join("report.json");
        fs::write(&config, r#"{"thresholds":{"lines":92}}"#).unwrap();
        fs::write(
            &input,
            r#"{"data":[{"files":[
                {"filename":"src/small.rs","summary":{"lines":{"covered":1,"count":1,"percent":100.0}}},
                {"filename":"src/large.rs","summary":{"lines":{"covered":8,"count":9,"percent":88.8888888889}}}
            ]}]}"#,
        )
        .unwrap();

        let error = check(project, &config, &input).unwrap_err().to_string();
        assert!(error.contains("lines <= 92.00 (90.00%)"));
    }

    #[test]
    fn test_rejects_partial_metric_counts_during_threshold_checks() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path();
        fs::create_dir_all(project.join("src")).expect("source root");
        fs::write(project.join("src/lib.rs"), "").expect("library target");
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        let config = project.join("coverage.json");
        let input = project.join("report.json");
        fs::write(&config, r#"{"thresholds":{"lines":0}}"#).unwrap();
        fs::write(
            &input,
            r#"{"data":[{"files":[
                {"filename":"src/counts.rs","summary":{"lines":{"covered":1,"count":1,"percent":100.0}}},
                {"filename":"src/percent-only.rs","summary":{"lines":{"percent":100.0}}}
            ]}]}"#,
        )
        .unwrap();

        let error = check(project, &config, &input).expect_err("partial counts must fail");
        assert!(error.to_string().contains("lines counts unavailable"), "{error:#}");
    }

    #[test]
    fn test_reads_llvm_file_summary() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("coverage.json");
        fs::write(
            &input,
            r#"{"data":[{"files":[{"filename":"src/lib.rs","summary":{"lines":{"percent":91.0}}}]}]}"#,
        )
        .unwrap();
        assert_eq!(read_files(&input).unwrap()[0].coverage.lines_percent, Some(91.0));
    }

    /// Confirms test-only functions are excluded and crate instances are
    /// merged.
    #[test]
    fn test_reads_source_function_coverage_without_test_modules_or_duplicate_instances() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("lib.rs");
        let mut lines = vec!["pub fn production() {}".to_owned()];
        lines.extend((2..19).map(|line| format!("// source line {line}")));
        lines.push("#[cfg(test)]".to_owned());
        lines.push("mod data_api_tests {".to_owned());
        lines.push("    fn test_helper() {}".to_owned());
        lines.push("}".to_owned());
        fs::write(&source, lines.join("\n")).unwrap();
        let source = source.to_string_lossy();
        let input = directory.path().join("coverage.json");
        let product = "_RNvMs_NtCsjslA8V0NLzA_13qubit_command14command_runnerNtB4_13CommandRunner14bounded_outputB6_";
        let test = "_RNvNtNtCs7A5CI68aJzu_13qubit_command7command14data_api_testss_48test_data_accessors_report_unconfigured_defaults";
        fs::write(
            &input,
            json!({
                "data": [{
                    "files": [{
                        "filename": source,
                        "summary": {
                            "lines": {"covered": 9, "count": 10, "percent": 90.0},
                            "functions": {"covered": 95, "count": 100, "percent": 95.0},
                            "regions": {"covered": 17, "count": 20, "percent": 85.0}
                        }
                    }],
                    "functions": [
                        {"name": product, "count": 0, "filenames": [source], "regions": [[1, 1, 2, 1, 0, 0, 0, 0]]},
                        {"name": product, "count": 0, "filenames": [source], "regions": [[1, 1, 2, 1, 0, 0, 0, 0]]},
                        {"name": product, "count": 0, "filenames": [source], "regions": [[10, 1, 11, 1, 0, 0, 0, 0]]},
                        {"name": "_RNvYNtNtNtNtCs7A5CI68aJzu_13qubit_command9execution9contracts9fact_sink5tests21DefaultDiagnosticSinkNtB6_8FactSink23publish_stop_diagnosticBc_", "count": 1, "filenames": [source], "regions": [[1, 1, 2, 1, 1, 0, 0, 0]]},
                        {"name": test, "count": 1, "filenames": [source], "regions": [[21, 1, 22, 1, 1, 0, 0, 0]]}
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let file = &read_files(&input).unwrap()[0];

        assert_eq!(file.functions, Some(MetricCounts { covered: 1, count: 2 }));
        assert_eq!(file.coverage.functions_percent, Some(50.0));
        assert_eq!(file.coverage.lines_percent, Some(90.0));
        assert_eq!(file.coverage.regions_percent, Some(85.0));
    }

    #[test]
    fn test_parses_legacy_scope_threshold_and_clippy_settings() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("coverage.json");
        fs::write(
            &input,
            r#"{
                "scope":"package",
                "exclude_packages":["support"],
                "thresholds":{"lines":91,"functions":92,"regions":93,"branches":94},
                "clippy":{"coverage_cfg":true}
            }"#,
        )
        .unwrap();
        let config = load_config(&input).unwrap();
        assert_eq!(config.scope.as_deref(), Some("package"));
        assert_eq!(config.thresholds.lines, Some(91.0));
        assert!(config.clippy.coverage_cfg);
    }

    #[test]
    fn test_parses_top_level_legacy_clippy_setting() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("coverage.json");
        fs::write(&input, r#"{"run_coverage_cfg_clippy":true}"#).unwrap();
        assert!(load_config(&input).unwrap().coverage_cfg_clippy);
    }

    #[test]
    fn test_rejects_invalid_scope_and_threshold() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("coverage.json");
        fs::write(&input, r#"{"scope":"all","thresholds":{"lines":101}}"#).unwrap();
        assert!(load_config(&input).is_err());
    }

    #[test]
    fn test_builds_stable_collection_arguments() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::create_dir_all(directory.path().join("src")).expect("source root");
        fs::write(directory.path().join("src/lib.rs"), "").expect("library target");
        let config = Config {
            scope: Some("package".into()),
            ..Config::default()
        };
        assert_eq!(
            collection_args(&config, directory.path()).unwrap(),
            vec![
                "llvm-cov",
                "--package",
                "demo",
                "--all-features",
                "--json",
                "--output-path"
            ]
        );
    }

    #[test]
    fn test_collection_arguments_enable_continuous_mode_from_config() {
        let directory = tempfile::tempdir().expect("collection fixture");
        let project = directory.path();
        fs::write(project.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("package manifest");
        fs::create_dir(project.join("src")).expect("source root");
        fs::write(project.join("src/lib.rs"), "").expect("library target");
        let input = project.join("coverage.json");
        fs::write(&input, r#"{"scope":"package","continuous_mode":true}"#).expect("coverage configuration");

        let config = load_config(&input).expect("load continuous mode setting");

        assert_eq!(
            collection_args(&config, project).expect("continuous coverage arguments"),
            vec![
                "llvm-cov",
                "--package",
                "demo",
                "--continuous-mode",
                "--all-features",
                "--json",
                "--output-path"
            ]
        );
    }

    #[test]
    fn test_resolves_relative_config_path_against_project_root() {
        let directory = tempfile::tempdir().unwrap();
        let configured = Path::new(".infra/coverage/coverage.json");

        assert_eq!(
            resolve_config_path(directory.path(), configured).unwrap(),
            directory.path().join(configured)
        );
    }
}
