//! Precision-targeting logic for Context7 enrichment.
//!
//! Determines whether a dependency should be a Context7 library hint, and if
//! so, how large a token budget its documentation gets.
//!
//! Decision tree:
//!   1. Usage gate: if the dep appears 0 times in file imports -> skip.
//!   2. Mainstream skip-list: if the LLM already knows the dep well -> skip.
//!   3. Usage multiplier: heavier usage in the file -> more budget.
//!
//! #843 dropped the quality gate (Context7's benchmark score and snippet
//! count): those came from the v1 resolve call, which no longer exists, and
//! `/v3/search` answers carry no library-level quality field. Its per-section
//! LLM rerank against the axis question does the job instead: a library with
//! nothing relevant answers 404 or a short list, which the budget no longer
//! has to anticipate.

// ── Component 1: Mainstream Skip-List ────────────────────────────────────────

// Bundled skip-list of libraries the LLM knows well from training data.
/// Returns true if `dep_name` is in the built-in mainstream skip-list for `language`.
pub fn is_mainstream(dep_name: &str, language: &str) -> bool {
    let normalized = dep_name.to_lowercase().replace('-', "_");
    let list: &[&str] = match language {
        "rust" => &[
            "serde",
            "serde_json",
            "tokio",
            "anyhow",
            "thiserror",
            "clap",
            "reqwest",
            "tracing",
            "tracing_subscriber",
            "log",
            "rand",
            "chrono",
            "regex",
            "hyper",
            "axum",
            "actix_web",
            "rocket",
            "diesel",
            "futures",
            "bytes",
            "syn",
            "quote",
            "proc_macro2",
            "rayon",
            "crossbeam",
            "parking_lot",
            "once_cell",
            "lazy_static",
        ],
        "typescript" | "javascript" => &[
            "react",
            "react_dom",
            "next",
            "vue",
            "angular",
            "express",
            "lodash",
            "axios",
            "zod",
            "typescript",
            "webpack",
            "vite",
            "eslint",
            "prettier",
            "jest",
            "mocha",
            "chai",
            "jquery",
            "moment",
            "dayjs",
            "uuid",
        ],
        "python" => &[
            "django",
            "flask",
            "fastapi",
            "requests",
            "numpy",
            "pandas",
            "pydantic",
            "sqlalchemy",
            "pytest",
            "scipy",
            "matplotlib",
            "pillow",
            "boto3",
            "celery",
            "redis",
            "httpx",
            "uvicorn",
            "gunicorn",
            "click",
            "typer",
            "rich",
        ],
        _ => return false,
    };
    list.contains(&normalized.as_str())
}

// ── Component 5: Usage Relevance Gate ────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageLevel {
    None,
    Low,
    Meaningful,
    Heavy,
}

pub fn usage_relevance(dep_name: &str, language: &str, imports: &[String]) -> UsageLevel {
    let count = imports
        .iter()
        .filter(|imp| {
            crate::context_enrichment::normalize_import_to_dep_names(imp)
                .iter()
                .any(|n| crate::context_enrichment::is_imported_as(dep_name, language, n))
        })
        .count();
    match count {
        0 => UsageLevel::None,
        1 => UsageLevel::Low,
        2..=3 => UsageLevel::Meaningful,
        _ => UsageLevel::Heavy,
    }
}

impl UsageLevel {
    pub fn budget_multiplier(self) -> f64 {
        match self {
            Self::None => 0.0,
            Self::Low => 0.3,
            Self::Meaningful => 1.0,
            Self::Heavy => 1.0,
        }
    }
}

// ── EnrichmentPolicy ─────────────────────────────────────────────────────────

/// Budget for a dep that passed layers 1 and 2, before the usage
/// multiplier: what v1's quality scaling granted the best-rated docs.
const BASE_BUDGET: f64 = 1000.0;

pub struct EnrichmentPolicy;

impl EnrichmentPolicy {
    /// Tokens of documentation this dep may add to one search's budget; 0
    /// leaves it out of the library hints.
    pub fn token_budget_for(&self, dep_name: &str, language: &str, imports: &[String]) -> usize {
        let usage = usage_relevance(dep_name, language, imports);
        if matches!(usage, UsageLevel::None) {
            return 0;
        }
        if is_mainstream(dep_name, language) {
            return 0;
        }
        (BASE_BUDGET * usage.budget_multiplier()) as usize
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // Skip-list tests
    #[test]
    fn mainstream_rust_deps_are_skipped() {
        assert!(is_mainstream("serde", "rust"));
        assert!(is_mainstream("tokio", "rust"));
        assert!(is_mainstream("anyhow", "rust"));
    }

    #[test]
    fn niche_rust_deps_are_not_skipped() {
        assert!(!is_mainstream("fastembed", "rust"));
        assert!(!is_mainstream("sqlite_vec", "rust"));
        assert!(!is_mainstream("tantivy", "rust"));
    }

    #[test]
    fn mainstream_js_deps_are_skipped() {
        assert!(is_mainstream("react", "typescript"));
        assert!(is_mainstream("express", "javascript"));
        assert!(is_mainstream("next", "typescript"));
    }

    #[test]
    fn mainstream_python_deps_are_skipped() {
        assert!(is_mainstream("django", "python"));
        assert!(is_mainstream("fastapi", "python"));
        assert!(is_mainstream("requests", "python"));
    }

    #[test]
    fn unknown_language_is_never_mainstream() {
        assert!(!is_mainstream("serde", "unknown"));
    }

    // Usage relevance tests
    #[test]
    fn single_import_is_low_usage() {
        let imports = vec!["Deserialize: use serde::Deserialize;".into()];
        assert_eq!(usage_relevance("serde", "rust", &imports), UsageLevel::Low);
    }

    #[test]
    fn multiple_imports_is_meaningful() {
        let imports = vec![
            "Deserialize: use serde::Deserialize;".into(),
            "Serialize: use serde::Serialize;".into(),
            "Value: use serde_json::Value;".into(),
        ];
        assert_eq!(
            usage_relevance("serde", "rust", &imports),
            UsageLevel::Meaningful
        );
    }

    #[test]
    fn many_imports_is_heavy() {
        let imports: Vec<String> = (0..5)
            .map(|i| format!("sym{i}: use tokio::sync::sym{i};"))
            .collect();
        assert_eq!(
            usage_relevance("tokio", "rust", &imports),
            UsageLevel::Heavy
        );
    }

    #[test]
    fn no_matching_imports_is_none() {
        let imports = vec!["useState: import { useState } from 'react'".into()];
        assert_eq!(
            usage_relevance("express", "javascript", &imports),
            UsageLevel::None
        );
    }

    // EnrichmentPolicy integration tests
    #[test]
    fn policy_skips_mainstream_dep() {
        let policy = EnrichmentPolicy;
        let imports = vec!["Deserialize: use serde::Deserialize;".into()];
        assert_eq!(policy.token_budget_for("serde", "rust", &imports), 0);
    }

    #[test]
    fn policy_enriches_niche_dep() {
        let policy = EnrichmentPolicy;
        let imports = vec![
            "TextEmbedding: use fastembed::TextEmbedding;".into(),
            "EmbeddingModel: use fastembed::EmbeddingModel;".into(),
        ];
        let budget = policy.token_budget_for("fastembed", "rust", &imports);
        assert!(budget > 0, "niche dep should get a budget, got {budget}");
    }

    #[test]
    fn policy_skips_no_usage() {
        let policy = EnrichmentPolicy;
        assert_eq!(policy.token_budget_for("bar", "rust", &[]), 0);
    }
}
