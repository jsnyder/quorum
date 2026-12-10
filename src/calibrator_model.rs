//! Learned model for composite calibrator scoring.
//!
//! Lookup tables (word log-odds, family FP rates, language FP rates) and
//! feature weights computed by `quorum calibrate` from the feedback corpus.
//! At review time the calibrator loads this model and computes a composite
//! score that combines precedent weight, word-level signals, family-level
//! FP rates, and language-level FP rates.

use crate::calibrator_files::StateFileError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;

static RULE_PREFIX_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[a-z0-9_-]+:\s*").unwrap());
static BACKTICK_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"`[^`]+`").unwrap());
static NUMBER_RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\b\d+\b").unwrap());
static WHITESPACE_RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+").unwrap());
pub static WORD_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[a-z_]+").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelMeta {
    pub computed_at: String,
    pub feedback_count: usize,
    pub global_fp_rate: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_weights: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreWeights {
    pub score: f64,
    pub word_lor: f64,
    pub family_fp_inv: f64,
    pub language_fp_inv: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogisticModel {
    pub computed_at: String,
    pub n_samples: usize,
    pub n_fp: usize,
    pub selected_features: Vec<String>,
    pub coefficients: Vec<f64>,
    pub intercept: f64,
    pub feature_means: Vec<f64>,
    pub feature_stddevs: Vec<f64>,
    pub suppress_threshold: f64,
    pub boost_threshold: f64,
    pub ap_score: f64,
    pub fp_recall_at_99_tp_recall: f64,
    pub baseline_ap: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibratorModel {
    pub meta: ModelMeta,
    pub weights: ScoreWeights,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub logistic_model: Option<LogisticModel>,
    pub word_lor: HashMap<String, f64>,
    pub family_fp_rate: HashMap<String, f64>,
    pub language_fp_rate: HashMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_fp_rate_map: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_fp_rate: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_fp_rate: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_fp_rate: Option<HashMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_finding_counts: Option<HashMap<String, usize>>,
    /// #748: feedback-trained P(real). When present it decides "disputed"
    /// and the logistic above is only computed for the trace (shadow).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_score: Option<crate::real_score::RealScoreModel>,
}

impl CalibratorModel {
    /// Serialize to TOML.
    ///
    /// # Errors
    ///
    /// [`StateFileError::Serialize`] when a value has no TOML form. Never an
    /// empty string (#757).
    pub fn to_toml(&self) -> Result<String, StateFileError> {
        crate::calibrator_files::to_toml_string("calibrator model", self)
    }

    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// Load the model at `path`. A missing file is `Ok(None)` (not
    /// calibrated); a read error, a file that does not parse, or a value
    /// that `validate` rejects is an error, never "no model" (#757, #813).
    ///
    /// # Errors
    ///
    /// [`StateFileError::Read`], [`StateFileError::Parse`] or
    /// [`StateFileError::Invalid`], naming `path`.
    pub fn load_from(path: &std::path::Path) -> Result<Option<Self>, StateFileError> {
        let Some(model) = crate::calibrator_files::load_toml::<Self>(path)? else {
            return Ok(None);
        };
        model.validate().map_err(|reason| StateFileError::Invalid {
            path: path.to_path_buf(),
            reason,
        })?;
        Ok(Some(model))
    }

    /// Check the values that decide "disputed" are usable (#813): the
    /// `real_score` threshold (and a stacker's) is finite and in [0, 1], and
    /// every intercept and weight is finite. A threshold of 2.0 or NaN would
    /// otherwise dispute every non-security finding without a word.
    ///
    /// # Errors
    ///
    /// The first offending field, by its TOML path, and its value.
    pub fn validate(&self) -> Result<(), String> {
        fn unit(field: &str, v: f64) -> Result<(), String> {
            if v.is_finite() && (0.0..=1.0).contains(&v) {
                Ok(())
            } else {
                Err(format!("{field} = {v} is not a number in [0, 1]"))
            }
        }
        fn finite(field: &str, v: f64) -> Result<(), String> {
            if v.is_finite() {
                Ok(())
            } else {
                Err(format!("{field} = {v} is not a finite number"))
            }
        }
        let Some(rs) = &self.real_score else {
            return Ok(());
        };
        unit("real_score.threshold", rs.threshold)?;
        finite("real_score.intercept", rs.intercept)?;
        for (key, w) in &rs.weights {
            finite(&format!("real_score.weights.\"{key}\""), *w)?;
        }
        if let Some(d) = &rs.decision {
            unit("real_score.decision.threshold", d.threshold)?;
            finite("real_score.decision.intercept", d.intercept)?;
            finite("real_score.decision.w_real", d.w_real)?;
            finite("real_score.decision.w_dec_real", d.w_dec_real)?;
            finite("real_score.decision.w_dec_act", d.w_dec_act)?;
        }
        Ok(())
    }

    /// Normalize a finding title into a pattern family.
    ///
    /// Strips rule-id prefixes, replaces backtick-quoted identifiers with ``,
    /// replaces numbers with N, and collapses whitespace.
    pub fn title_family(title: &str) -> String {
        let mut t = title.to_lowercase();
        if let Some(m) = RULE_PREFIX_RE.find(&t) {
            t = t[m.end()..].to_string();
        }
        t = BACKTICK_RE.replace_all(&t, "``").to_string();
        t = NUMBER_RE.replace_all(&t, "N").to_string();
        t = WHITESPACE_RE.replace_all(&t, " ").to_string();
        t.trim().to_string()
    }

    /// Compute the average word log-odds ratio for a title.
    ///
    /// Tokenizes by extracting `[a-z_]+` runs, looks up each word in the
    /// vocabulary, and returns the mean. Unknown words contribute 0.0.
    pub fn word_lor_score(&self, title: &str) -> f64 {
        let lower = title.to_lowercase();
        let words: Vec<&str> = WORD_RE.find_iter(&lower).map(|m| m.as_str()).collect();
        if words.is_empty() {
            return 0.0;
        }
        let sum: f64 = words
            .iter()
            .map(|w| self.word_lor.get(*w).copied().unwrap_or(0.0))
            .sum();
        sum / words.len() as f64
    }

    /// Compute the composite score for a finding.
    ///
    /// Known families (present in `family_fp_rate`) use the family-specific
    /// FP rate; novel families fall back to `global_fp_rate`.
    pub fn composite_score(&self, precedent_score: f64, title: &str, file_ext_lang: &str) -> f64 {
        let family = Self::title_family(title);
        let family_fp = self
            .family_fp_rate
            .get(&family)
            .copied()
            .unwrap_or(self.meta.global_fp_rate);
        let lang_fp = self
            .language_fp_rate
            .get(file_ext_lang)
            .copied()
            .unwrap_or(self.meta.global_fp_rate);

        self.weights.score * precedent_score
            + self.weights.word_lor * self.word_lor_score(title)
            + self.weights.family_fp_inv * (1.0 - family_fp)
            + self.weights.language_fp_inv * (1.0 - lang_fp)
    }

    /// Map a file path to a language string for `language_fp_rate` lookup.
    ///
    /// Covers the same languages quorum supports for AST analysis. Extensions
    /// outside this set map to `"other"`, which may fall back to
    /// `global_fp_rate` if `other` has fewer than `LANG_MIN_SUPPORT` entries.
    pub fn file_ext_language(path: &str) -> &'static str {
        match std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
        {
            Some("rs") => "rust",
            Some("py") => "python",
            Some("ts" | "tsx") => "typescript",
            Some("js" | "jsx") => "javascript",
            Some("yaml" | "yml") => "yaml",
            Some("sh" | "bash" | "zsh") => "bash",
            Some("tf" | "tfvars") => "terraform",
            _ => "other",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_model() -> CalibratorModel {
        CalibratorModel {
            real_score: None,
            meta: ModelMeta {
                computed_at: "2026-05-12T00:00:00Z".to_string(),
                feedback_count: 100,
                global_fp_rate: 0.27,
                learned_weights: None,
            },
            weights: ScoreWeights {
                score: 0.5,
                word_lor: 1.5,
                family_fp_inv: 1.0,
                language_fp_inv: 0.5,
            },
            logistic_model: None,
            word_lor: HashMap::from([
                ("hardcoded".into(), -1.88),
                ("secret".into(), -1.50),
                ("loop".into(), 1.47),
                ("function".into(), 0.20),
                ("complexity".into(), -0.80),
            ]),
            family_fp_rate: HashMap::from([(
                "function `` has cyclomatic complexity N".into(),
                0.30,
            )]),
            language_fp_rate: HashMap::from([("rust".into(), 0.328), ("python".into(), 0.208)]),
            category_fp_rate_map: None,
            severity_fp_rate: None,
            model_fp_rate: None,
            file_fp_rate: None,
            file_finding_counts: None,
        }
    }

    #[test]
    fn round_trip_model() {
        let model = make_model();
        let toml_str = model.to_toml().unwrap();
        let parsed = CalibratorModel::from_toml(&toml_str).unwrap();
        assert_eq!(parsed.word_lor.len(), 5);
        assert!((parsed.word_lor["hardcoded"] - (-1.88)).abs() < 1e-9);
        assert!((parsed.weights.word_lor - 1.5).abs() < 1e-9);
        assert!((parsed.meta.global_fp_rate - 0.27).abs() < 1e-9);
        assert_eq!(parsed.family_fp_rate.len(), 1);
        assert_eq!(parsed.language_fp_rate.len(), 2);
    }

    #[test]
    fn title_family_normalization() {
        assert_eq!(
            CalibratorModel::title_family("bare-except-pass: Function `process_data` has 42 lines"),
            "function `` has N lines"
        );
        assert_eq!(
            CalibratorModel::title_family("Hardcoded secret in `API_KEY`"),
            "hardcoded secret in ``"
        );
        assert_eq!(
            CalibratorModel::title_family("Simple title no prefix"),
            "simple title no prefix"
        );
        assert_eq!(
            CalibratorModel::title_family("rule-42: value is 100 or 200"),
            "value is N or N"
        );
    }

    #[test]
    fn title_family_empty_and_edge_cases() {
        assert_eq!(CalibratorModel::title_family(""), "");
        assert_eq!(CalibratorModel::title_family("   "), "");
        assert_eq!(CalibratorModel::title_family("`only_backtick`"), "``");
    }

    #[test]
    fn word_lor_scoring_known_words() {
        let model = make_model();
        // "hardcoded secret" -> avg(-1.88, -1.50) = -1.69
        let score = model.word_lor_score("hardcoded secret in `KEY`");
        // tokens: hardcoded, secret, in, key (in and key are unknown -> 0.0)
        // avg = (-1.88 + -1.50 + 0 + 0) / 4 = -0.845
        assert!((score - (-0.845)).abs() < 0.01);
    }

    #[test]
    fn word_lor_scoring_unknown_words() {
        let model = make_model();
        let score = model.word_lor_score("unknown stuff here");
        assert!((score - 0.0).abs() < 0.01);
    }

    #[test]
    fn word_lor_scoring_empty_title() {
        let model = make_model();
        assert!((model.word_lor_score("") - 0.0).abs() < 1e-9);
        assert!((model.word_lor_score("123 456") - 0.0).abs() < 1e-9);
    }

    #[test]
    fn composite_score_known_family() {
        let model = make_model();
        let score =
            model.composite_score(0.8, "function `foo` has cyclomatic complexity 42", "rust");
        // title_family -> "function `` has cyclomatic complexity N"
        // family_fp = 0.30 (known)
        // lang_fp = 0.328 (rust)
        // word_lor tokens: function, foo, has, cyclomatic, complexity
        //   function=0.20, foo=0, has=0, cyclomatic=0, complexity=-0.80
        //   avg = (0.20 + 0 + 0 + 0 + -0.80) / 5 = -0.12
        // composite = 0.5*0.8 + 1.5*(-0.12) + 1.0*(1-0.30) + 0.5*(1-0.328)
        //           = 0.40 + (-0.18) + 0.70 + 0.336 = 1.256
        assert!((score - 1.256).abs() < 0.01);
    }

    #[test]
    fn composite_score_novel_family() {
        let model = make_model();
        let score = model.composite_score(0.8, "some totally new finding pattern", "python");
        // title_family -> "some totally new finding pattern" (not in family_fp_rate)
        // family_fp = global_fp_rate = 0.27 (fallback)
        // lang_fp = 0.208 (python)
        // word_lor tokens: some, totally, new, finding, pattern -> all unknown = 0
        // composite = 0.5*0.8 + 1.5*0.0 + 1.0*(1-0.27) + 0.5*(1-0.208)
        //           = 0.40 + 0.0 + 0.73 + 0.396 = 1.526
        assert!((score - 1.526).abs() < 0.01);
    }

    #[test]
    fn composite_score_unknown_language() {
        let model = make_model();
        let score_py = model.composite_score(0.5, "test finding", "python");
        let score_other = model.composite_score(0.5, "test finding", "other");
        // "other" falls back to global_fp_rate (0.27)
        // python uses 0.208
        // Difference: 0.5 * (0.208 - 0.27) = -0.031 (python slightly better)
        assert!((score_py - score_other).abs() < 0.1);
        assert!(score_py > score_other); // python has lower FP rate -> higher score
    }

    #[test]
    fn file_ext_language_mapping() {
        assert_eq!(CalibratorModel::file_ext_language("src/main.rs"), "rust");
        assert_eq!(
            CalibratorModel::file_ext_language("app/page.tsx"),
            "typescript"
        );
        assert_eq!(
            CalibratorModel::file_ext_language("app/page.ts"),
            "typescript"
        );
        assert_eq!(CalibratorModel::file_ext_language("config.yaml"), "yaml");
        assert_eq!(CalibratorModel::file_ext_language("script.sh"), "bash");
        assert_eq!(CalibratorModel::file_ext_language("main.py"), "python");
        assert_eq!(CalibratorModel::file_ext_language("index.js"), "javascript");
        assert_eq!(CalibratorModel::file_ext_language("main.tf"), "terraform");
        assert_eq!(CalibratorModel::file_ext_language("Dockerfile"), "other");
    }

    #[test]
    fn load_from_missing_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("calibrator_model.toml");
        assert!(CalibratorModel::load_from(&absent).unwrap().is_none());
    }

    #[test]
    fn written_model_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_model.toml");
        crate::calibrator_files::write_all_atomic(&[(
            path.clone(),
            make_model().to_toml().unwrap(),
        )])
        .unwrap();
        let loaded = CalibratorModel::load_from(&path).unwrap().unwrap();
        assert_eq!(loaded.word_lor.len(), 5);
    }

    #[test]
    fn load_from_an_unparseable_file_is_a_parse_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_model.toml");
        std::fs::write(&path, "").unwrap(); // empty: missing required fields
        let err = CalibratorModel::load_from(&path).unwrap_err();
        assert!(matches!(err, StateFileError::Parse { .. }), "{err}");
        assert!(err.to_string().contains("calibrator_model.toml"), "{err}");
    }

    #[test]
    fn logistic_model_toml_roundtrip() {
        let lm = LogisticModel {
            computed_at: "2026-05-16T12:00:00Z".to_string(),
            n_samples: 1567,
            n_fp: 279,
            selected_features: vec![
                "log1p_fp_weight".to_string(),
                "category_fp_rate".to_string(),
            ],
            coefficients: vec![0.42, -1.3],
            intercept: -1.2,
            feature_means: vec![0.5, 0.27],
            feature_stddevs: vec![0.3, 0.15],
            suppress_threshold: 0.45,
            boost_threshold: 0.08,
            ap_score: 0.67,
            fp_recall_at_99_tp_recall: 0.35,
            baseline_ap: 0.18,
        };
        let mut model = make_model();
        model.logistic_model = Some(lm);
        let toml_str = model.to_toml().unwrap();
        assert!(toml_str.contains("[logistic_model]"));
        let parsed = CalibratorModel::from_toml(&toml_str).unwrap();
        let parsed_lm = parsed.logistic_model.unwrap();
        assert_eq!(parsed_lm.n_samples, 1567);
        assert_eq!(parsed_lm.n_fp, 279);
        assert_eq!(parsed_lm.selected_features.len(), 2);
        assert!((parsed_lm.suppress_threshold - 0.45).abs() < 1e-9);
        assert!((parsed_lm.boost_threshold - 0.08).abs() < 1e-9);
        assert!((parsed_lm.coefficients[0] - 0.42).abs() < 1e-9);
        assert!((parsed_lm.intercept - (-1.2)).abs() < 1e-9);
    }

    #[test]
    fn logistic_model_absent_parses_as_none() {
        let mut model = make_model();
        model.logistic_model = None;
        let toml_str = model.to_toml().unwrap();
        assert!(!toml_str.contains("[logistic_model]"));
        let parsed = CalibratorModel::from_toml(&toml_str).unwrap();
        assert!(parsed.logistic_model.is_none());
    }

    #[test]
    fn rate_maps_round_trip() {
        // None maps should be absent from TOML output
        let model = make_model();
        let toml_str = model.to_toml().unwrap();
        assert!(!toml_str.contains("category_fp_rate_map"));
        assert!(!toml_str.contains("severity_fp_rate"));
        assert!(!toml_str.contains("model_fp_rate"));
        assert!(!toml_str.contains("file_fp_rate"));
        assert!(!toml_str.contains("file_finding_counts"));

        // Round-trip with None maps
        let parsed = CalibratorModel::from_toml(&toml_str).unwrap();
        assert!(parsed.category_fp_rate_map.is_none());
        assert!(parsed.severity_fp_rate.is_none());
        assert!(parsed.model_fp_rate.is_none());
        assert!(parsed.file_fp_rate.is_none());
        assert!(parsed.file_finding_counts.is_none());

        // Populated maps survive round-trip
        let mut model2 = make_model();
        model2.category_fp_rate_map = Some(HashMap::from([
            ("security".into(), 0.15),
            ("quality".into(), 0.42),
        ]));
        model2.severity_fp_rate =
            Some(HashMap::from([("high".into(), 0.10), ("low".into(), 0.55)]));
        model2.model_fp_rate = Some(HashMap::from([("gpt-5.4".into(), 0.22)]));
        model2.file_fp_rate = Some(HashMap::from([("src/main.rs".into(), 0.33)]));
        model2.file_finding_counts = Some(HashMap::from([("src/main.rs".into(), 7)]));

        let toml_str2 = model2.to_toml().unwrap();
        assert!(toml_str2.contains("category_fp_rate_map"));
        assert!(toml_str2.contains("file_finding_counts"));

        let parsed2 = CalibratorModel::from_toml(&toml_str2).unwrap();
        let cat_map = parsed2.category_fp_rate_map.unwrap();
        assert_eq!(cat_map.len(), 2);
        assert!((cat_map["security"] - 0.15).abs() < 1e-9);
        assert!((cat_map["quality"] - 0.42).abs() < 1e-9);

        let sev_map = parsed2.severity_fp_rate.unwrap();
        assert!((sev_map["high"] - 0.10).abs() < 1e-9);

        let model_map = parsed2.model_fp_rate.unwrap();
        assert!((model_map["gpt-5.4"] - 0.22).abs() < 1e-9);

        let file_map = parsed2.file_fp_rate.unwrap();
        assert!((file_map["src/main.rs"] - 0.33).abs() < 1e-9);

        let count_map = parsed2.file_finding_counts.unwrap();
        assert_eq!(count_map["src/main.rs"], 7);

        // Some(empty map) vs None: empty map IS serialized (not skipped)
        let mut model3 = make_model();
        model3.category_fp_rate_map = Some(HashMap::new());
        let toml_str3 = model3.to_toml().unwrap();
        assert!(toml_str3.contains("category_fp_rate_map"));
        let parsed3 = CalibratorModel::from_toml(&toml_str3).unwrap();
        assert!(parsed3.category_fp_rate_map.is_some());
        assert!(parsed3.category_fp_rate_map.unwrap().is_empty());
    }

    #[test]
    fn old_toml_without_rate_maps_loads() {
        // Simulates a pre-upgrade model.toml that lacks the new fields
        let old_toml = r#"
[meta]
computed_at = "2026-01-01T00:00:00Z"
feedback_count = 50
global_fp_rate = 0.25

[weights]
score = 0.5
word_lor = 1.5
family_fp_inv = 1.0
language_fp_inv = 0.5

[word_lor]
hardcoded = -1.88

[family_fp_rate]

[language_fp_rate]
rust = 0.33
"#;
        let parsed = CalibratorModel::from_toml(old_toml).unwrap();
        assert!(parsed.category_fp_rate_map.is_none());
        assert!(parsed.severity_fp_rate.is_none());
        assert!(parsed.model_fp_rate.is_none());
        assert!(parsed.file_fp_rate.is_none());
        assert!(parsed.file_finding_counts.is_none());
        assert_eq!(parsed.meta.feedback_count, 50);
        assert!((parsed.meta.global_fp_rate - 0.25).abs() < 1e-9);
        assert_eq!(parsed.word_lor.len(), 1);
        assert_eq!(parsed.language_fp_rate.len(), 1);
    }

    /// A minimal model with a `real_score` (and a stacker) whose fields are
    /// the given TOML values, so bad numbers reach the real parse path.
    fn real_score_toml(
        threshold: &str,
        intercept: &str,
        weight: &str,
        stacker_threshold: &str,
    ) -> String {
        format!(
            r#"
[meta]
computed_at = "2026-01-01T00:00:00Z"
feedback_count = 50
global_fp_rate = 0.25

[weights]
score = 0.5
word_lor = 1.5
family_fp_inv = 1.0
language_fp_inv = 0.5

[word_lor]

[family_fp_rate]

[language_fp_rate]

[real_score]
computed_at = "2026-01-01T00:00:00Z"
n_samples = 100
n_false = 20
intercept = {intercept}
threshold = {threshold}

[real_score.weights]
"src=llm" = {weight}

[real_score.decision]
model = "m"
prompt_version = 2
n_samples = 60
w_real = 1.0
w_dec_real = 1.0
w_dec_act = 1.0
intercept = 0.0
threshold = {stacker_threshold}
"#
        )
    }

    fn load_str(toml: &str) -> Result<Option<CalibratorModel>, StateFileError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_model.toml");
        std::fs::write(&path, toml).unwrap();
        CalibratorModel::load_from(&path)
    }

    #[test]
    fn a_valid_real_score_model_loads() {
        for t in ["0.0", "0.3", "1.0"] {
            let m = load_str(&real_score_toml(t, "-0.5", "1.25", t))
                .unwrap()
                .unwrap();
            assert!(m.real_score.is_some());
        }
    }

    /// #813: each value that would dispute every finding (or score NaN) is a
    /// load error naming the file and the field.
    #[test]
    fn out_of_range_or_non_finite_real_score_values_fail_to_load_naming_file_and_field() {
        let cases: &[(&str, &str, &str, &str, &str)] = &[
            ("2.0", "0.0", "1.0", "0.5", "real_score.threshold"),
            ("-0.1", "0.0", "1.0", "0.5", "real_score.threshold"),
            ("nan", "0.0", "1.0", "0.5", "real_score.threshold"),
            ("inf", "0.0", "1.0", "0.5", "real_score.threshold"),
            ("-inf", "0.0", "1.0", "0.5", "real_score.threshold"),
            ("0.5", "nan", "1.0", "0.5", "real_score.intercept"),
            ("0.5", "inf", "1.0", "0.5", "real_score.intercept"),
            ("0.5", "0.0", "nan", "0.5", "real_score.weights.\"src=llm\""),
            (
                "0.5",
                "0.0",
                "-inf",
                "0.5",
                "real_score.weights.\"src=llm\"",
            ),
            ("0.5", "0.0", "1.0", "1.5", "real_score.decision.threshold"),
            ("0.5", "0.0", "1.0", "nan", "real_score.decision.threshold"),
        ];
        for (t, i, w, st, field) in cases {
            let err = load_str(&real_score_toml(t, i, w, st)).unwrap_err();
            assert!(matches!(err, StateFileError::Invalid { .. }), "{err}");
            let msg = err.to_string();
            assert!(msg.contains("calibrator_model.toml"), "{msg}");
            assert!(msg.contains(field), "{field}: {msg}");
        }
        let ok = real_score_toml("0.5", "0.25", "1.0", "0.5");
        for (from, to, field) in [
            ("w_real = 1.0", "w_real = nan", "real_score.decision.w_real"),
            (
                "w_dec_real = 1.0",
                "w_dec_real = inf",
                "real_score.decision.w_dec_real",
            ),
            (
                "w_dec_act = 1.0",
                "w_dec_act = -inf",
                "real_score.decision.w_dec_act",
            ),
            (
                "intercept = 0.0\nthreshold",
                "intercept = nan\nthreshold",
                "real_score.decision.intercept",
            ),
        ] {
            assert!(ok.contains(from), "{from}");
            let msg = load_str(&ok.replacen(from, to, 1)).unwrap_err().to_string();
            assert!(msg.contains(field), "{field}: {msg}");
        }
    }
}
