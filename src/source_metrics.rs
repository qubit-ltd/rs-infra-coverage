// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use super::MetricCounts;

/// Metrics reconstructed from detailed LLVM function records.
#[derive(Default)]
pub(super) struct SourceMetrics {
    /// Functions merged by their complete source extent.
    pub(super) functions: MetricCounts,
    /// Code regions merged by LLVM instantiation group.
    pub(super) regions: MetricCounts,
    /// Branch counts of production functions.
    pub(super) branches: MetricCounts,
    /// Branch counts of excluded test functions.
    pub(super) excluded_branches: MetricCounts,
    /// Whether at least one function was excluded from this file.
    pub(super) excluded: bool,
}
