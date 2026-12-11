//! #748: P(real) for a finding from categorical fields that `feedback.jsonl`
//! records and a review also knows: source, category, file extension, rule,
//! model, test path. Trained by `quorum calibrate`; decides "disputed".
//!
//! Provenance is deliberately not a feature: `post_fix` exists only on true
//! positives, so it leaks the label (it inflated an early bakeoff to 0.85).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::feedback::{FeedbackEntry, Verdict};

/// Rows needed before a model is trained at all.
pub const MIN_SAMPLES: usize = 200;
/// Share of real findings the threshold keeps, on the training rows.
pub const KEEP_REAL: f64 = 0.95;

/// What the score sees about one finding.
#[derive(Debug, Clone, Default)]
pub struct Input {
    pub title: String,
    pub category: String,
    pub file_path: String,
    pub rule_id: Option<String>,
    pub model: Option<String>,
    /// Reviewer agent for external rows; never set at review time.
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RealScoreModel {
    pub computed_at: String,
    pub n_samples: usize,
    pub n_false: usize,
    pub intercept: f64,
    /// Raw-scale weight per feature key; absent keys weigh 0.
    pub weights: BTreeMap<String, f64>,
    /// Disputed when P(real) is below this.
    pub threshold: f64,
    /// `[real_score.decision]`, the decision-model stacker that releases
    /// before the 2026-12-10 removal could fit (#748). Read only so a model
    /// file that carries one still loads and the review can say it is
    /// ignored ([`RETIRED_STACKER_NOTE`]); never written, so the next
    /// `quorum calibrate` drops it from the file.
    #[serde(default, rename = "decision", skip_serializing)]
    pub retired_decision: Option<serde::de::IgnoredAny>,
}

/// Printed once per review whose model file still has `[real_score.decision]`,
/// unless the calibrator is disabled.
pub const RETIRED_STACKER_NOTE: &str = "note: calibrator_model.toml has a decision stacker \
     ([real_score.decision]); the decision stacker was removed in this version and is ignored, \
     findings are scored by P(real) alone. Run `quorum calibrate` to drop it from the model file.";

/// What the score sees about a live finding.
pub fn input_from_finding(f: &crate::finding::Finding, file_path: &str) -> Input {
    Input {
        title: f.title.clone(),
        category: f.category.as_str().to_string(),
        file_path: file_path.to_string(),
        rule_id: f.rule_id.clone(),
        model: match &f.source {
            crate::finding::Source::Llm(m) => Some(m.clone()),
            _ => None,
        },
        agent: None,
    }
}

pub fn input_from_entry(e: &FeedbackEntry) -> Input {
    // Only `found_by` names who raised the finding. An External row's agent
    // is the judge, not the source (codex/CodeRabbit on #749).
    let agent = e.found_by.clone();
    Input {
        title: e.finding_title.clone(),
        category: e.finding_category.clone(),
        file_path: e.file_path.clone(),
        rule_id: e.rule_id.clone(),
        model: e.model.clone(),
        agent,
    }
}

/// `rust/ignored-io-result` -> `ignored-io-result` (`canonical_rule_id`, the
/// key `stats --by-rule` uses too, #852); else a kebab-case title
/// prefix ("unwrap-on-duration-since: ..."), the shape bundled rules render.
/// Most stored rule rows predate `rule_id` (#523), so the title is the only
/// consistent key between training rows and live findings.
fn rule_key(i: &Input) -> Option<String> {
    if let Some(r) = i.rule_id.as_deref().filter(|r| !r.is_empty()) {
        return Some(crate::finding::canonical_rule_id(r).to_string());
    }
    // A model produced it: a hyphenated title ("use-after-free in parser")
    // is prose, not a rule id. An external agent's verdict does not block
    // this: the agent is the judge, not necessarily the finding's source.
    if i.model.as_deref().is_some_and(|m| !m.is_empty()) {
        return None;
    }
    let head = i.title.trim().split([':', ' ']).next()?;
    let ok = head.len() >= 3
        && head.contains('-')
        && head
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !head.starts_with('-')
        && !head.ends_with('-');
    ok.then(|| head.to_string())
}

fn is_test_path(p: &str) -> bool {
    let p = p.to_ascii_lowercase();
    p.contains("_test.")
        || p.contains(".test.")
        || p.split('/').any(|seg| {
            ["test", "tests", "spec", "fixture", "fixtures"]
                .iter()
                .any(|d| seg == *d || seg.starts_with(&format!("{d}_")))
        })
}

pub fn features(i: &Input) -> Vec<String> {
    let rule = rule_key(i);
    let model = i.model.as_deref().filter(|m| !m.is_empty());
    let src = match (&rule, model, i.agent.as_deref()) {
        (Some(_), _, _) => "rule".to_string(),
        (None, Some(_), _) => "llm".to_string(),
        (None, None, Some(a)) => format!("ext:{a}"),
        _ => "unknown".to_string(),
    };
    let ext = std::path::Path::new(&i.file_path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    let mut f = vec![
        format!("src={src}"),
        // Folded like a live Finding's category, so "style" or "error
        // handling" in feedback trains the key live scoring looks up.
        format!(
            "cat={}",
            crate::category::Category::stated(&i.category).map_or("unknown", |c| c.as_str())
        ),
        format!("ext={ext}"),
        format!("srcxext={src}{ext}"),
    ];
    if let Some(r) = rule {
        f.push(format!("rule={r}"));
    }
    if let Some(m) = model {
        f.push(format!("model={m}"));
    }
    if is_test_path(&i.file_path) {
        f.push("test".into());
    }
    f
}

impl RealScoreModel {
    pub fn score(&self, i: &Input) -> f64 {
        let z = self.intercept
            + features(i)
                .iter()
                .filter_map(|k| self.weights.get(k))
                .sum::<f64>();
        crate::logistic::sigmoid(z)
    }
}

/// Real = tp or wontfix, false = fp; partial and context_misleading are not
/// labels. None below [`MIN_SAMPLES`] rows or without both classes.
pub fn train(entries: &[FeedbackEntry], now: &str) -> Option<RealScoreModel> {
    let rows: Vec<(Vec<String>, bool)> = entries
        .iter()
        .filter_map(|e| {
            let y = match e.verdict {
                Verdict::Tp | Verdict::Wontfix => true,
                // An out-of-scope fp is a real defect tracked elsewhere.
                Verdict::Fp
                    if matches!(e.fp_kind, Some(crate::feedback::FpKind::OutOfScope { .. })) =>
                {
                    return None;
                }
                Verdict::Fp => false,
                _ => return None,
            };
            Some((features(&input_from_entry(e)), y))
        })
        .collect();
    let n_false = rows.iter().filter(|(_, y)| !y).count();
    if rows.len() < MIN_SAMPLES || n_false == 0 || n_false == rows.len() {
        return None;
    }
    // Vocabulary: keys seen at least twice; a one-off key can only memorise.
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (f, _) in &rows {
        for k in f {
            *counts.entry(k).or_default() += 1;
        }
    }
    let vocab: Vec<&str> = counts
        .into_iter()
        .filter(|&(_, c)| c >= 2)
        .map(|(k, _)| k)
        .collect();
    let index: BTreeMap<&str, usize> = vocab.iter().enumerate().map(|(j, k)| (*k, j)).collect();
    let x: Vec<Vec<f64>> = rows
        .iter()
        .map(|(f, _)| {
            let mut v = vec![0.0; vocab.len()];
            for k in f {
                if let Some(&j) = index.get(k.as_str()) {
                    v[j] = 1.0;
                }
            }
            v
        })
        .collect();
    let y: Vec<bool> = rows.iter().map(|(_, y)| *y).collect();
    // sklearn's C=0.5 from the bakeoff: sum-loss + ||w||^2/(2C) == mean-loss
    // + (lambda/2)||w||^2 with lambda = 1/(C n).
    let fit = crate::logistic::fit(&x, &y, 2.0 / rows.len() as f64, 500);

    // Fold the standardisation into raw weights so scoring is a plain sum.
    let mut intercept = fit.intercept;
    let mut weights = BTreeMap::new();
    for (j, k) in vocab.iter().enumerate() {
        let w = fit.coefficients[j] / (fit.feature_stddevs[j] + 1e-8);
        intercept -= w * fit.feature_means[j];
        if w != 0.0 {
            weights.insert(k.to_string(), w);
        }
    }
    let mut model = RealScoreModel {
        retired_decision: None,
        computed_at: now.to_string(),
        n_samples: rows.len(),
        n_false,
        intercept,
        weights,
        threshold: 0.0,
    };
    // Threshold: the score below which only (1 - KEEP_REAL) of real rows fall.
    let mut real: Vec<f64> = entries
        .iter()
        .filter(|e| matches!(e.verdict, Verdict::Tp | Verdict::Wontfix))
        .map(|e| model.score(&input_from_entry(e)))
        .collect();
    real.sort_by(|a, b| a.total_cmp(b));
    let cut = ((1.0 - KEEP_REAL) * real.len() as f64).floor() as usize;
    model.threshold = real[cut.min(real.len() - 1)];
    Some(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: &str, cat: &str, file: &str, verdict: Verdict) -> FeedbackEntry {
        serde_json::from_value(serde_json::json!({
            "file_path": file, "finding_title": title, "finding_category": cat,
            "verdict": verdict, "reason": "r", "model": null,
            "timestamp": "2026-11-01T00:00:00Z", "provenance": "human",
        }))
        .unwrap()
    }

    #[test]
    fn rule_comes_from_rule_id_or_title_prefix() {
        let mut i = Input {
            title: "unwrap-on-duration-since: may panic".into(),
            ..Default::default()
        };
        assert!(features(&i).contains(&"rule=unwrap-on-duration-since".into()));
        assert!(features(&i).contains(&"src=rule".into()));
        i.rule_id = Some("rust/ignored-io-result".into());
        assert!(features(&i).contains(&"rule=ignored-io-result".into()));
        // A plain English title is not a rule, and an LLM row is "llm".
        let i = Input {
            title: "Off-by-one in window".into(),
            model: Some("gpt-6.1-terra".into()),
            ..Default::default()
        };
        let f = features(&i);
        assert!(f.iter().all(|k| !k.starts_with("rule=")), "{f:?}");
        assert!(f.contains(&"src=llm".into()) && f.contains(&"model=gpt-6.1-terra".into()));
    }

    #[test]
    fn hyphenated_llm_titles_are_not_rules_but_agent_verdicts_keep_the_rule() {
        let llm = Input {
            title: "use-after-free in parser".into(),
            model: Some("gpt-6.1-terra".into()),
            ..Default::default()
        };
        let f = features(&llm);
        assert!(f.iter().all(|k| !k.starts_with("rule=")), "{f:?}");
        assert!(f.contains(&"src=llm".into()), "{f:?}");
        // An external agent's verdict on a rule finding: the judge is not the
        // finding's source (CodeRabbit on #749).
        let ext = Input {
            title: "ignored-io-result: flagged".into(),
            agent: Some("pal".into()),
            ..Default::default()
        };
        let f = features(&ext);
        assert!(
            f.contains(&"rule=ignored-io-result".into()) && f.contains(&"src=rule".into()),
            "{f:?}"
        );
    }

    #[test]
    fn external_judge_is_not_the_source_but_found_by_is() {
        let mut e = entry("Unchecked index", "correctness", "src/b.rs", Verdict::Tp);
        e.provenance = crate::feedback::Provenance::External {
            agent: "pal".into(),
            model: None,
            confidence: None,
        };
        let f = features(&input_from_entry(&e));
        assert!(f.contains(&"src=unknown".into()), "{f:?}");
        e.provenance = crate::feedback::Provenance::Human;
        e.found_by = Some("coderabbit".into());
        assert!(features(&input_from_entry(&e)).contains(&"src=ext:coderabbit".into()));
    }

    #[test]
    fn categories_fold_like_live_findings() {
        let cat = |c: &str| {
            features(&Input {
                title: "x".into(),
                category: c.into(),
                ..Default::default()
            })
            .into_iter()
            .find(|k| k.starts_with("cat="))
            .unwrap()
        };
        assert_eq!(cat("Error Handling"), "cat=error-handling");
        assert_eq!(cat("style"), "cat=maintainability");
        assert_eq!(cat("bug"), "cat=correctness");
        assert_eq!(cat(""), "cat=unknown");
    }

    #[test]
    fn out_of_scope_fp_is_not_a_false_label() {
        let mut rows: Vec<_> = (0..MIN_SAMPLES)
            .map(|k| {
                entry(
                    "t",
                    "c",
                    "a.rs",
                    if k % 2 == 0 { Verdict::Tp } else { Verdict::Fp },
                )
            })
            .collect();
        let mut oos = entry("t", "c", "a.rs", Verdict::Fp);
        oos.fp_kind = Some(crate::feedback::FpKind::OutOfScope { tracked_in: None });
        rows.push(oos);
        assert_eq!(train(&rows, "now").unwrap().n_samples, MIN_SAMPLES);
    }

    #[test]
    fn test_paths_and_extensions_are_features() {
        let i = Input {
            title: "x".into(),
            file_path: "tests/feedback_pull.rs".into(),
            ..Default::default()
        };
        let f = features(&i);
        assert!(
            f.contains(&"test".into()) && f.contains(&"ext=.rs".into()),
            "{f:?}"
        );
        let i = Input {
            title: "x".into(),
            file_path: "src/main.rs".into(),
            ..Default::default()
        };
        assert!(!features(&i).contains(&"test".into()));
        // `test_` counts only at the start of a path segment.
        for (p, want) in [
            ("src/latest_version.rs", false),
            ("src/test_parser.py", true),
            ("pkg/foo_test.go", true),
        ] {
            assert_eq!(is_test_path(p), want, "{p}");
        }
    }

    #[test]
    fn learns_a_noisy_rule_and_disputes_it() {
        let mut rows = Vec::new();
        for k in 0..150 {
            // A rule that is almost always wrong, and LLM findings that are usually
            // right. The rule's real rows stay under 5% of all real rows, so the
            // 95% keep target can afford to dispute it.
            let v = if k % 30 == 0 {
                Verdict::Tp
            } else {
                Verdict::Fp
            };
            rows.push(entry(
                "noisy-rule: flagged",
                "maintainability",
                "src/a.py",
                v,
            ));
            let v = if k % 10 == 0 {
                Verdict::Fp
            } else {
                Verdict::Tp
            };
            let mut e = entry("Unchecked index", "correctness", "src/b.rs", v);
            e.model = Some("gpt-6.1-terra".into());
            rows.push(e);
        }
        let m = train(&rows, "2026-12-09T00:00:00Z").expect("enough rows");
        assert_eq!((m.n_samples, m.n_false), (300, 145 + 15));
        let noisy = m.score(&input_from_entry(&rows[0]));
        let good = m.score(&input_from_entry(&rows[1]));
        assert!(
            noisy < m.threshold && m.threshold <= good,
            "{noisy} {} {good}",
            m.threshold
        );
        // The threshold keeps at least KEEP_REAL of the real training rows.
        let real: Vec<_> = rows.iter().filter(|e| e.verdict != Verdict::Fp).collect();
        let kept = real
            .iter()
            .filter(|e| m.score(&input_from_entry(e)) >= m.threshold)
            .count();
        assert!(
            kept as f64 >= KEEP_REAL * real.len() as f64,
            "{kept}/{}",
            real.len()
        );
    }

    #[test]
    fn too_few_rows_or_one_class_trains_nothing() {
        let few: Vec<_> = (0..MIN_SAMPLES - 1)
            .map(|k| {
                entry(
                    "t",
                    "c",
                    "a.rs",
                    if k % 2 == 0 { Verdict::Tp } else { Verdict::Fp },
                )
            })
            .collect();
        assert!(train(&few, "now").is_none());
        let one: Vec<_> = (0..MIN_SAMPLES)
            .map(|_| entry("t", "c", "a.rs", Verdict::Tp))
            .collect();
        assert!(train(&one, "now").is_none());
    }

    #[test]
    fn partial_and_context_misleading_are_not_labels() {
        let mut rows: Vec<_> = (0..MIN_SAMPLES)
            .map(|k| {
                entry(
                    "t",
                    "c",
                    "a.rs",
                    if k % 2 == 0 { Verdict::Tp } else { Verdict::Fp },
                )
            })
            .collect();
        rows.push(entry("t", "c", "a.rs", Verdict::Partial));
        assert_eq!(train(&rows, "now").unwrap().n_samples, MIN_SAMPLES);
    }

    #[test]
    fn model_round_trips_through_toml() {
        let m = RealScoreModel {
            retired_decision: None,
            computed_at: "now".into(),
            n_samples: 1,
            n_false: 0,
            intercept: 0.5,
            weights: [("src=llm".to_string(), 1.25)].into(),
            threshold: 0.3,
        };
        let back: RealScoreModel = toml::from_str(&toml::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
    }

    /// The stacker was removed (#748, 2026-12-10). A model file that still
    /// has one, in any of the shapes releases wrote (prompt v1 and v2), loads
    /// with the same P(real), is marked so the review can say so, and is
    /// written back without it.
    #[test]
    fn a_retired_stacker_section_loads_and_is_not_written_back() {
        let base = "computed_at = \"now\"\nn_samples = 1\nn_false = 0\nintercept = 0.5\n\
                    threshold = 0.3\n[weights]\n\"src=llm\" = 1.25\n";
        let plain: RealScoreModel = toml::from_str(base).unwrap();
        assert!(plain.retired_decision.is_none());
        for stacker in [
            "model = \"luna\"\nprompt_version = 2\nn_samples = 400\nw_real = 0.1\n\
             w_dec_real = 0.9\nw_dec_act = 0.3\nintercept = 0.0\nthreshold = 0.4\n",
            "model = \"luna\"\nn_samples = 400\nw_real = 0.1\nw_decision = 0.9\n\
             intercept = 0.0\nthreshold = 0.4\n",
        ] {
            let text = format!("{base}[decision]\n{stacker}");
            let m: RealScoreModel = toml::from_str(&text).unwrap();
            assert!(m.retired_decision.is_some(), "not marked: {text}");
            let input = Input {
                model: Some("m".into()),
                ..Input::default()
            };
            assert!((m.score(&input) - plain.score(&input)).abs() < 1e-12);
            assert!((m.threshold - plain.threshold).abs() < 1e-12);
            let written = toml::to_string(&m).unwrap();
            assert!(!written.contains("decision"), "written back: {written}");
        }
    }
}
