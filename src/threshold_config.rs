//! Threshold configuration for data-driven calibrator tuning.
//!
//! Stores computed suppress/boost thresholds in TOML format at
//! `~/.quorum/calibrator_thresholds.toml`. The calibrator reads this
//! at startup and falls back to legacy behavior when no file exists.

use crate::calibrator_files::StateFileError;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A single path's computed threshold (suppress or boost).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathThreshold {
    /// The target precision used to derive this threshold.
    pub precision_target: f64,
    /// The score cutoff. For suppress: suppress when score < threshold.
    /// For boost: boost when score >= threshold.
    pub threshold: f64,
}

/// Top-level threshold configuration written to/read from TOML.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThresholdConfig {
    /// Suppress path: findings scoring below this threshold are fully suppressed.
    pub suppress: Option<PathThreshold>,
    /// Boost path: findings scoring at or above this threshold get severity boosted.
    pub boost: Option<PathThreshold>,
    /// When true, thresholds are composite-range (approx [-4, 6]) rather than
    /// unit-range [0, 1]. Written by `quorum calibrate` when a composite model
    /// is active.
    #[serde(default)]
    pub composite_model: bool,
}

impl ThresholdConfig {
    /// Serialize to a TOML string.
    ///
    /// # Errors
    ///
    /// [`StateFileError::Serialize`]; never an empty string (#757).
    pub fn to_toml(&self) -> Result<String, StateFileError> {
        crate::calibrator_files::to_toml_string("calibrator thresholds", self)
    }

    /// Deserialize from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns an error if the string is not valid TOML or does not match
    /// the expected schema.
    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// Load from a file path. A missing file is `Ok(None)` (legacy
    /// behaviour, no data-driven thresholds). A read error, a file that does
    /// not parse, or out-of-range values are errors, never "no thresholds"
    /// (#757).
    ///
    /// # Errors
    ///
    /// [`StateFileError::Read`], [`StateFileError::Parse`] or
    /// [`StateFileError::Invalid`], naming `path`.
    pub fn load_from(path: &Path) -> Result<Option<Self>, StateFileError> {
        let Some(content) = crate::calibrator_files::read_optional(path)? else {
            return Ok(None);
        };
        let config = Self::from_toml(&content).map_err(|source| StateFileError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config
            .validate()
            .map_err(|reason| StateFileError::Invalid {
                path: path.to_path_buf(),
                reason,
            })?;
        Ok(Some(config))
    }

    /// Check the thresholds are usable: finite, precision targets in [0, 1],
    /// unit-range thresholds unless `composite_model`, and suppress below
    /// boost.
    ///
    /// # Errors
    ///
    /// A description of the first violated constraint.
    pub fn validate(&self) -> Result<(), String> {
        let check = |name: &str, p: &PathThreshold| {
            if !p.precision_target.is_finite() || !(0.0..=1.0).contains(&p.precision_target) {
                return Err(format!(
                    "{name}.precision_target {} is not in [0, 1]",
                    p.precision_target
                ));
            }
            if !p.threshold.is_finite() {
                return Err(format!("{name}.threshold {} is not finite", p.threshold));
            }
            if !self.composite_model && !(0.0..=1.0).contains(&p.threshold) {
                return Err(format!(
                    "{name}.threshold {} is not in [0, 1] (composite_model = false)",
                    p.threshold
                ));
            }
            Ok(())
        };
        if let Some(p) = &self.suppress {
            check("suppress", p)?;
        }
        if let Some(p) = &self.boost {
            check("boost", p)?;
        }
        if let (Some(s), Some(b)) = (&self.suppress, &self.boost)
            && s.threshold >= b.threshold
        {
            return Err(format!(
                "suppress.threshold {} is not below boost.threshold {}",
                s.threshold, b.threshold
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_full_config() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.95,
                threshold: 0.78,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.85,
                threshold: 0.42,
            }),
            ..Default::default()
        };
        let toml_str = config.to_toml().unwrap();
        let parsed = ThresholdConfig::from_toml(&toml_str).unwrap();
        assert!((parsed.suppress.unwrap().threshold - 0.78).abs() < 1e-9);
        assert!((parsed.boost.unwrap().threshold - 0.42).abs() < 1e-9);
    }

    #[test]
    fn partial_config_only_boost() {
        let toml_str = "[boost]\nprecision_target = 0.85\nthreshold = 0.42\n";
        let parsed = ThresholdConfig::from_toml(toml_str).unwrap();
        assert!(parsed.suppress.is_none());
        assert!(parsed.boost.is_some());
    }

    #[test]
    fn malformed_toml_returns_error() {
        let result = ThresholdConfig::from_toml("not valid [[[toml");
        assert!(result.is_err());
    }

    #[test]
    fn read_from_missing_file_returns_none() {
        let result = ThresholdConfig::load_from(Path::new("/nonexistent/path/thresholds.toml"));
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn load_from_out_of_range_values_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrator_thresholds.toml");
        std::fs::write(
            &path,
            "[suppress]\nprecision_target = 0.95\nthreshold = 1.5\n",
        )
        .unwrap();
        let err = ThresholdConfig::load_from(&path).unwrap_err();
        assert!(matches!(err, StateFileError::Invalid { .. }), "{err}");
        assert!(
            err.to_string().contains("calibrator_thresholds.toml"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_out_of_range_threshold() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.95,
                threshold: 1.5, // out of range
            }),
            boost: None,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_suppress_gte_boost() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.95,
                threshold: 0.8,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.85,
                threshold: 0.5, // suppress >= boost
            }),
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_valid_config() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.95,
                threshold: 0.3,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.85,
                threshold: 0.7,
            }),
            composite_model: false,
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_accepts_composite_thresholds_outside_unit() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.85,
                threshold: -1.5,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.90,
                threshold: 1.8,
            }),
            composite_model: true,
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_composite_suppress_gte_boost() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.85,
                threshold: 2.0,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.90,
                threshold: 1.0,
            }),
            composite_model: true,
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_non_finite_composite() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.85,
                threshold: f64::NAN,
            }),
            boost: None,
            composite_model: true,
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn round_trip_composite_flag() {
        let config = ThresholdConfig {
            suppress: Some(PathThreshold {
                precision_target: 0.85,
                threshold: -0.5,
            }),
            boost: Some(PathThreshold {
                precision_target: 0.90,
                threshold: 2.0,
            }),
            composite_model: true,
        };
        let toml_str = config.to_toml().unwrap();
        let parsed = ThresholdConfig::from_toml(&toml_str).unwrap();
        assert!(parsed.composite_model);
        assert!((parsed.suppress.unwrap().threshold - (-0.5)).abs() < 1e-9);
    }

    #[test]
    fn composite_model_defaults_to_false() {
        let toml_str = "[boost]\nprecision_target = 0.85\nthreshold = 0.42\n";
        let parsed = ThresholdConfig::from_toml(toml_str).unwrap();
        assert!(!parsed.composite_model);
    }
}
