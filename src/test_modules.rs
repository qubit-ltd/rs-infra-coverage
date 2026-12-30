// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

//! Source locations compiled exclusively for tests.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use syn::Attribute;
use syn::Expr;
use syn::Item;
use syn::Lit;
use syn::Meta;
use syn::Token;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;

/// One-based line and byte column in LLVM source coordinates.
type Position = (u64, u64);

/// Index of test-only files and source ranges, built from Cargo target roots.
#[derive(Default)]
pub(super) struct TestModules {
    /// Files reached through at least one production module declaration.
    production: HashSet<PathBuf>,
    /// Files reached through a test-only declaration or file-level attribute.
    test: HashSet<PathBuf>,
    /// Test-only spans in otherwise production files.
    ranges: HashMap<PathBuf, Vec<Range<Position>>>,
}

impl TestModules {
    /// Visits Rust modules under each Cargo target root.
    /// # Parameters
    /// - `roots`: Source files and whether their Cargo targets are test-only.
    pub(super) fn load(roots: &[(PathBuf, bool)]) -> Self {
        let mut sources = Self::default();
        for (root, test_only) in roots {
            if let Some(directory) = root.parent() {
                sources.visit_file(root, directory, *test_only, &mut HashSet::new());
            }
        }
        sources
    }

    /// Whether this path is only reachable through test-only declarations.
    /// # Parameters
    /// - `path`: Canonical source path from the report.
    pub(super) fn is_test_file(&self, path: &Path) -> bool {
        self.test.contains(path) && !self.production.contains(path)
    }

    /// Returns the test-only spans of a production file.
    /// # Parameters
    /// - `path`: Canonical source path from the report.
    pub(super) fn ranges(&self, path: &Path) -> &[Range<Position>] {
        self.ranges.get(path).map_or(&[], Vec::as_slice)
    }

    /// Reads a module once per target, module directory, and test context.
    /// # Parameters
    /// - `path`: Source file to parse.
    /// - `module_dir`: Directory for implicit child module paths.
    /// - `test_only`: Whether a parent declaration already requires tests.
    /// - `visited`: Previously traversed module contexts.
    fn visit_file(
        &mut self,
        path: &Path,
        module_dir: &Path,
        test_only: bool,
        visited: &mut HashSet<(PathBuf, PathBuf, bool)>,
    ) {
        let Ok(path) = path.canonicalize() else {
            return;
        };
        let Ok(contents) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(file) = syn::parse_file(&contents) else {
            return;
        };
        let test_only = test_only || requires_test(&file.attrs);
        if !visited.insert((path.clone(), module_dir.to_path_buf(), test_only)) {
            return;
        }
        if test_only {
            self.test.insert(path.clone());
        } else {
            self.production.insert(path.clone());
        }
        let path_dir = path.parent().unwrap_or(module_dir);
        self.visit_items(
            &file.items,
            (&path, &contents),
            module_dir,
            path_dir,
            test_only,
            visited,
        );
    }

    /// Resolves Rust module declarations recursively.
    /// # Parameters
    /// - `items`: Items at this module level.
    /// - `source`: Canonical path and text for inline items.
    /// - `module_dir`: Directory for implicit child modules.
    /// - `path_dir`: Directory for explicit path attributes.
    /// - `test_only`: Whether the enclosing module requires tests.
    /// - `visited`: Previously traversed module contexts.
    fn visit_items(
        &mut self,
        items: &[Item],
        source: (&Path, &str),
        module_dir: &Path,
        path_dir: &Path,
        test_only: bool,
        visited: &mut HashSet<(PathBuf, PathBuf, bool)>,
    ) {
        for item in items {
            let Item::Mod(module) = item else {
                if let Item::Fn(function) = item
                    && !test_only
                    && (requires_test(&function.attrs)
                        || function.attrs.iter().any(|attr| attr.path().is_ident("test")))
                {
                    self.add_range(source, item);
                }
                continue;
            };
            let child_test_only = test_only || requires_test(&module.attrs);
            let name = module.ident.to_string();
            let name = name.strip_prefix("r#").unwrap_or(&name);
            let explicit_path = module.attrs.iter().find_map(module_path);
            if let Some((_, children)) = &module.content {
                if child_test_only && !test_only {
                    self.add_range(source, item);
                }
                let child_dir = explicit_path.map_or_else(|| module_dir.join(name), |path| path_dir.join(path));
                self.visit_items(children, source, &child_dir, &child_dir, child_test_only, visited);
            } else if let Some(path) = explicit_path {
                let path = path_dir.join(path);
                if let Some(directory) = path.parent() {
                    self.visit_file(&path, directory, child_test_only, visited);
                }
            } else {
                let child_dir = module_dir.join(name);
                let flat = module_dir.join(format!("{name}.rs"));
                let path = if flat.is_file() { flat } else { child_dir.join("mod.rs") };
                self.visit_file(&path, &child_dir, child_test_only, visited);
            }
        }
    }

    /// Records the exact span of an inline test item, including columns.
    /// # Parameters
    /// - `source`: Canonical path and text containing the item.
    /// - `item`: Item requiring a test build.
    fn add_range(&mut self, source: (&Path, &str), item: &Item) {
        let (file, contents) = source;
        let span = item.span();
        let position = |location: proc_macro2::LineColumn| {
            let line = contents
                .lines()
                .nth(location.line.saturating_sub(1))
                .unwrap_or_default();
            let column = line
                .char_indices()
                .nth(location.column)
                .map_or(line.len(), |(byte, _)| byte);
            (location.line as u64, column as u64 + 1)
        };
        self.ranges
            .entry(file.to_path_buf())
            .or_default()
            .push(position(span.start())..position(span.end()));
    }
}

/// Reads a literal Rust module path override.
/// # Parameters
/// - `attribute`: Attribute to interpret as a path override.
fn module_path(attribute: &Attribute) -> Option<String> {
    if let Meta::NameValue(value) = &attribute.meta
        && value.path.is_ident("path")
        && let Expr::Lit(expression) = &value.value
        && let Lit::Str(path) = &expression.lit
    {
        return Some(path.value());
    }
    None
}

/// Whether a cfg attribute is definitely false in a production build.
/// # Parameters
/// - `attributes`: Attributes attached to the file or item.
fn requires_test(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("cfg"))
        .filter_map(|attribute| attribute.parse_args::<Meta>().ok())
        .any(|condition| without_test(&condition) == Some(false))
}

/// Evaluates a cfg condition with test disabled and other options unknown.
/// # Parameters
/// - `condition`: Rust cfg expression from the source.
fn without_test(condition: &Meta) -> Option<bool> {
    match condition {
        Meta::Path(path) if path.is_ident("test") => Some(false),
        Meta::List(list) => {
            let children = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()?;
            let mut values = children.iter().map(without_test);
            if list.path.is_ident("all") {
                values
                    .try_fold(Some(true), |result, value| {
                        (value != Some(false)).then_some(result.and(value))
                    })
                    .unwrap_or(Some(false))
            } else if list.path.is_ident("any") {
                values
                    .try_fold(Some(false), |result, value| {
                        (value != Some(true)).then_some(result.and(value))
                    })
                    .unwrap_or(Some(true))
            } else if list.path.is_ident("not") && children.len() == 1 {
                values.next().flatten().map(|value| !value)
            } else {
                None
            }
        }
        _ => None,
    }
}
