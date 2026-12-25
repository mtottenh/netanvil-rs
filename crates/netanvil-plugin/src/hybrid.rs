//! Hybrid plugin approach: script for configuration, native Rust for hot path.
//!
//! The plugin is called once at setup to produce a `GeneratorConfig` that
//! describes URL patterns, header distributions, and body templates. The hot
//! path then executes in pure Rust using this configuration — no per-request
//! plugin overhead.
//!
//! This approach trades flexibility (can't run arbitrary logic per-request)
//! for performance (native Rust speed on the hot path).

use serde::{Deserialize, Serialize};

use netanvil_types::target::TargetChanges;
use netanvil_types::{HttpRequestSpec, RequestContext, RequestGenerator};

use crate::error::{PluginError, Result};
use crate::types::has_http_scheme;

/// Configuration produced by a plugin at setup time.
///
/// Describes the request generation pattern declaratively.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratorConfig {
    /// URL patterns, each used in proportion to its weight.
    /// Patterns support `{seq}`, `{core_id}`, `{request_id}` placeholders.
    pub url_patterns: Vec<WeightedPattern>,
    /// HTTP method to use.
    pub method: String,
    /// Static headers to add to every request.
    pub headers: Vec<(String, String)>,
    /// Body template with placeholders. None for no body.
    pub body_template: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeightedPattern {
    pub pattern: String,
    pub weight: f64,
}

/// A native Rust generator driven by a plugin-produced configuration.
///
/// After the plugin produces `GeneratorConfig`, this generator executes
/// at native speed with zero plugin overhead per request.
pub struct HybridGenerator {
    config: GeneratorConfig,
    method: http::Method,
    counter: u64,
    /// How far each pattern is behind its share of the requests so far. The
    /// sum is always zero.
    lag: Vec<f64>,
    total_weight: f64,
}

impl HybridGenerator {
    pub fn new(config: GeneratorConfig) -> Result<Self> {
        let method =
            config.method.to_uppercase().parse().map_err(|_| {
                PluginError::Init(format!("invalid HTTP method '{}'", config.method))
            })?;
        if config.url_patterns.is_empty() {
            return Err(PluginError::Init("url_patterns must not be empty".into()));
        }
        if let Some(p) = config
            .url_patterns
            .iter()
            .find(|p| !(p.weight.is_finite() && p.weight > 0.0))
        {
            return Err(PluginError::Init(format!(
                "weight of '{}' must be greater than zero, got {}",
                p.pattern, p.weight
            )));
        }

        if let Some(p) = config
            .url_patterns
            .iter()
            .find(|p| !has_http_scheme(&p.pattern))
        {
            return Err(PluginError::Init(format!(
                "URL pattern '{}' has to begin with http:// or https://",
                p.pattern
            )));
        }

        let total_weight: f64 = config.url_patterns.iter().map(|p| p.weight).sum();
        if !total_weight.is_finite() {
            return Err(PluginError::Init("the weights are too large".into()));
        }

        Ok(Self {
            lag: vec![0.0; config.url_patterns.len()],
            config,
            method,
            counter: 0,
            total_weight,
        })
    }

    /// Select the pattern that is furthest behind its share. The order is
    /// fixed, every prefix of it has the right proportions, and equal weights
    /// take turns.
    fn select_pattern(&mut self) -> usize {
        let mut selected = 0;
        for (i, pattern) in self.config.url_patterns.iter().enumerate() {
            self.lag[i] += pattern.weight;
            if self.lag[i] > self.lag[selected] {
                selected = i;
            }
        }
        self.lag[selected] -= self.total_weight;
        selected
    }

    /// Expand placeholders in a pattern string.
    fn expand(&self, pattern: &str, ctx: &RequestContext) -> String {
        pattern
            .replace("{seq}", &self.counter.to_string())
            .replace("{core_id}", &ctx.core_id.to_string())
            .replace("{request_id}", &ctx.request_id.to_string())
    }
}

impl RequestGenerator for HybridGenerator {
    type Spec = HttpRequestSpec;

    fn generate(
        &mut self,
        context: &RequestContext,
    ) -> std::result::Result<HttpRequestSpec, netanvil_types::GenerateError> {
        let idx = self.select_pattern();
        let pattern = &self.config.url_patterns[idx].pattern;
        let url = self.expand(pattern, context);

        let body = self
            .config
            .body_template
            .as_ref()
            .map(|t| self.expand(t, context).into_bytes().into());

        self.counter += 1;

        Ok(HttpRequestSpec {
            method: self.method.clone(),
            url,
            headers: self.config.headers.clone(),
            body,
            ..Default::default()
        })
    }

    fn target_changes(&self) -> TargetChanges {
        TargetChanges::Refused(
            "new targets would have no effect: the URLs of a hybrid plugin are those that its \
             configure() has returned",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusable_configs_are_rejected() {
        let config = |method: &str, weights: &[f64]| GeneratorConfig {
            url_patterns: weights
                .iter()
                .map(|&weight| WeightedPattern {
                    pattern: "http://a/{seq}".into(),
                    weight,
                })
                .collect(),
            method: method.into(),
            headers: vec![],
            body_template: None,
        };
        assert!(HybridGenerator::new(config("get", &[1.0, 2.0])).is_ok());
        assert!(HybridGenerator::new(config("G T", &[1.0])).is_err());
        assert!(HybridGenerator::new(config("GET", &[])).is_err());
        assert!(HybridGenerator::new(config("GET", &[1.0, 0.0])).is_err());
        assert!(HybridGenerator::new(config("GET", &[f64::NAN])).is_err());
        assert!(HybridGenerator::new(config("GET", &[f64::MAX, f64::MAX])).is_err());
        let mut relative = config("GET", &[1.0]);
        relative.url_patterns[0].pattern = "/items/{seq}".into();
        let error = HybridGenerator::new(relative).err().unwrap().to_string();
        assert!(error.contains("has to begin with http://"), "{error}");
    }

    /// The patterns a generator uses for its first `n` requests.
    fn selection(weights: &[f64], n: usize) -> Vec<usize> {
        let config = GeneratorConfig {
            url_patterns: weights
                .iter()
                .enumerate()
                .map(|(i, &weight)| WeightedPattern {
                    pattern: format!("http://a/{i}"),
                    weight,
                })
                .collect(),
            method: "GET".into(),
            headers: vec![],
            body_template: None,
        };
        let mut generator = HybridGenerator::new(config).unwrap();
        let now = std::time::Instant::now();
        let context = RequestContext {
            request_id: 0,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        (0..n)
            .map(|_| {
                let url = generator.generate(&context).unwrap().url;
                url.strip_prefix("http://a/").unwrap().parse().unwrap()
            })
            .collect()
    }

    #[test]
    fn requests_follow_the_weights() {
        assert_eq!(selection(&[1.0, 1.0, 1.0], 6), [0, 1, 2, 0, 1, 2]);
        assert_eq!(selection(&[3.0, 1.0], 8), [0, 0, 1, 0, 0, 0, 1, 0]);

        // The scale of the weights does not matter.
        for scale in [1e-9, 0.1, 1.0, 1e9] {
            for weights in [
                &[0.5, 0.5][..],
                &[0.7, 0.2, 0.1],
                &[0.25, 0.75],
                &[5.0, 0.01],
            ] {
                let scaled: Vec<f64> = weights.iter().map(|w| w * scale).collect();
                let used = selection(&scaled, 1000);
                let total: f64 = weights.iter().sum();
                for (i, weight) in weights.iter().enumerate() {
                    let count = used.iter().filter(|&&u| u == i).count() as f64;
                    let expected = weight / total * 1000.0;
                    assert!(
                        (count - expected).abs() <= 1.0,
                        "{weights:?} x {scale}: {count} instead of {expected}"
                    );
                }
            }
        }
    }
}
