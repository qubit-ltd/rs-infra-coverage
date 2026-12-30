# rs-infra-coverage

[![Rust CI](https://github.com/qubit-ltd/rs-infra-coverage/actions/workflows/ci.yml/badge.svg)](https://github.com/qubit-ltd/rs-infra-coverage/actions/workflows/ci.yml)
[![Coverage](https://img.shields.io/endpoint?url=https://qubit-ltd.github.io/rs-infra-coverage/coverage-badge.json)](https://qubit-ltd.github.io/rs-infra-coverage/coverage/)
[![Crates.io](https://img.shields.io/crates/v/qubit-infra-coverage.svg?color=blue)](https://crates.io/crates/qubit-infra-coverage)
[![Rust](https://img.shields.io/badge/rust-1.94+-blue.svg?logo=rust)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![中文文档](https://img.shields.io/badge/文档-中文版-blue.svg)](README.zh_CN.md)

Collect LLVM coverage data, evaluate project coverage thresholds, and run the
coverage-specific Clippy compatibility check from configuration.

## Installation

```bash
cargo install --git https://github.com/qubit-ltd/rs-infra-coverage.git --tag v0.1.0 qubit-infra-coverage
```

## Quick Start

From a Rust project root:

```bash
cargo run --manifest-path /path/to/rs-infra-coverage/Cargo.toml -- --help
```

The project's `.infra` configuration remains the source of truth; this tool does not copy project configuration into the tool repository.

## Commands

```bash
rs-infra-coverage --project . collect
rs-infra-coverage --project . check --input target/infra/coverage/raw.json
rs-infra-coverage --project . report --input target/infra/coverage/raw.json
rs-infra-coverage --project . clippy --coverage-cfg
```

`collect` supports `scope` (`default-members`, `workspace`, or `package`) and
`exclude_packages`. `check` applies configured `thresholds` after removing
`threshold_exempt_files`. The default configuration path is
`.infra/coverage/coverage.json`. If it is absent, the default coverage settings
are used. Use `--config` to select another path.

`collect` uses the configured build toolchain and its matching LLVM tools.
Install the toolchain's `llvm-tools-preview` component to enable automatic
discovery. Inherited `LLVM_COV` and `LLVM_PROFDATA` paths are used only when
they report the same LLVM release as the selected compiler.

Set `continuous_mode` to `true` to collect coverage from subprocesses that are
killed or crash. It defaults to `false` and requires cargo-llvm-cov 0.9.4 or
newer and a Rust toolchain that supports LLVM continuous profiling. Apple
targets also need [linker flags for counter alignment](https://github.com/taiki-e/cargo-llvm-cov/pull/549).

The Clippy command enables `RUSTFLAGS=--cfg coverage` when `--coverage-cfg`,
`RUN_COVERAGE_CFG_CLIPPY=1`, `coverage_cfg_clippy: true`, or
`clippy.coverage_cfg: true` is configured.

## Coverage policy

The checker resolves Rust modules from the selected Cargo targets. Modules that
require `cfg(test)`, including external module trees and literal `#[path]`
overrides, are excluded. Modules that can also be compiled in a production
target still count. Tests still run and their execution of production code
counts. For mixed source files with instrumented test code, use a detailed LLVM
JSON export. The checker counts distinct production source lines from LLVM
segments and removes test functions and their regions from the totals.

The default gates require **lines >90%, functions >=95%, and regions >85%**.
Equality fails for lines and regions, including custom thresholds. Branch
coverage is optional and uses an inclusive minimum. Checks aggregate covered
and total counts across selected files; unavailable required counts fail.
Omitting `thresholds`, using `{}`, or omitting individual fields keeps their
defaults. Explicit `null` cannot disable line, function, or region checks.

For example, if Cargo declares a package named `my-crate`:

```json
{
  "scope": "workspace",
  "source_dirs": {"my-crate": ["src/core", "src/io"]},
  "threshold_exempt_files": {"my-crate": ["src/core/generated.rs"]},
  "thresholds": {"lines": 90, "functions": 95, "regions": 85}
}
```

`collect`, `check`, and `report` use `cargo metadata --no-deps` to resolve the
selected packages. They require Cargo and the source checkout, including its
manifests. `default-members` follows Cargo's default member selection;
`workspace` selects all members; `package` requires a package at the project
manifest. `exclude_packages` removes named members. Unknown names, mappings for
unselected packages, duplicate exclusions, and an empty selection are errors.

Paths are relative to each named package's manifest directory. Each selected
package without a `source_dirs` entry defaults to `src`. Source arrays must be
non-empty; directories and exemption files must exist and have the correct
kind. Paths must be relative, use forward slashes, contain no `..`, colons or
control characters, and have no duplicates within an array. Duplicate resolved
source roots are also rejected.

Every source root must match at least one report file **before exemptions**.
Exemptions match exact canonical file paths, so exempting `src/lib.rs` in one
package does not exempt the same relative filename in another. An empty result
after filtering fails. `report` validates the same package/path mapping and
root hits as `check`, but does not enforce coverage percentages.

## Capabilities and limitations

Project-specific policy belongs in `.infra`, and orchestration belongs in
`rs-infra-ci`. Compatibility is limited to the commands and configuration
fields documented above.

## Learn More

See the command help and source tests for the supported interface. Switch to [中文文档](README.zh_CN.md).

## Testing

```bash
# Run tests with the default feature set
cargo test

# Run tests with all declared features
cargo test --all-features

# Project CI checks
./ci-check.sh

# Check code coverage
./coverage.sh
```

## License

Copyright (c) 2025 - 2026. Haixing Hu. All rights reserved.

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for the
full license text.

## Contributing

Contributions are welcome. Please follow the Rust API guidelines, keep public
API documentation and tests current, and run `./align-ci.sh` to format code and
`./ci-check.sh` to satisfy CI requirements before submitting a pull request.

## Author

**Haixing Hu** - *Qubit Co. Ltd.*

Repository: [https://github.com/qubit-ltd/rs-infra-coverage](https://github.com/qubit-ltd/rs-infra-coverage)
