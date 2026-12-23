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

use netanvil_types::{HttpRequestSpec, RequestContext, RequestGenerator};

use crate::error::{PluginError, Result};

/// Configuration produced by a plugin at setup time.
///
/// Describes the request generation pattern declaratively.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratorConfig {
    /// URL patterns with optional weight for weighted random selection.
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
    /// Cumulative weights for weighted selection.
    cumulative_weights: Vec<f64>,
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

        let mut cumulative = Vec::with_capacity(config.url_patterns.len());
        let mut total = 0.0;
        for p in &config.url_patterns {
            total += p.weight;
            cumulative.push(total);
        }

        Ok(Self {
            config,
            method,
            counter: 0,
            cumulative_weights: cumulative,
            total_weight: total,
        })
    }

    /// Select a URL pattern index based on counter (deterministic round-robin
    /// weighted selection using modular arithmetic).
    fn select_pattern(&self) -> usize {
        if self.config.url_patterns.len() == 1 {
            return 0;
        }
        // Simple round-robin for equal weights, weighted for unequal
        let position = (self.counter as f64 % self.total_weight) + 0.5;
        self.cumulative_weights
            .iter()
            .position(|&w| position <= w)
            .unwrap_or(0)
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
}

// `config_from_lua()` is provided by `netanvil-plugin-luajit` and `netanvil-plugin-lua54`
// crates, which can parse hybrid configuration scripts using their respective Lua runtimes.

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
    }
}
