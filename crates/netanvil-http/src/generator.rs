//! Built-in HTTP request generator.

use netanvil_types::target::Targets;
use netanvil_types::{GenerateError, HttpRequestSpec, RequestContext, RequestGenerator};

/// Simple request generator that round-robins through configured URLs.
///
/// The URLs are normalized up front, for example to encode a non-ASCII host, so
/// that the client does not have to.
pub struct SimpleGenerator {
    targets: Vec<String>,
    method: http::Method,
    index: usize,
}

impl SimpleGenerator {
    pub fn new(targets: Vec<String>, method: http::Method) -> Self {
        assert!(!targets.is_empty(), "at least one target URL required");
        Self {
            targets: normalize(targets),
            method,
            index: 0,
        }
    }

    pub fn get(targets: Vec<String>) -> Self {
        Self::new(targets, http::Method::GET)
    }
}

impl RequestGenerator for SimpleGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        let url = self.targets[self.index % self.targets.len()].clone();
        self.index += 1;
        Ok(HttpRequestSpec {
            method: self.method.clone(),
            url,
            headers: Vec::new(),
            body: None,
        })
    }

    fn update_targets(&mut self, targets: Targets) {
        if !targets.names().is_empty() {
            self.targets = normalize(targets.into_names());
            self.index = 0;
        }
    }
}

/// Rewrites only what is not in that form yet. Anything that is not a URL at
/// all is left alone, so that the client reports it.
fn normalize(mut targets: Vec<String>) -> Vec<String> {
    for target in &mut targets {
        if !target.is_ascii() || target.parse::<http::Uri>().is_err() {
            if let Ok(url) = url::Url::parse(target) {
                *target = url.into();
            }
        }
    }
    targets
}

/// Per-core factory for [`RequestGenerator`]s over HTTP requests.
pub type HttpGeneratorFactory =
    Box<dyn Fn(usize) -> Box<dyn RequestGenerator<Spec = HttpRequestSpec>> + Send + Sync>;

/// Factory for generators that round-robin `method` requests over `targets`.
///
/// # Panics
///
/// The returned factory panics if `targets` is empty.
pub fn generator_factory(targets: Vec<String>, method: http::Method) -> HttpGeneratorFactory {
    Box::new(move |_core_id| Box::new(SimpleGenerator::new(targets.clone(), method.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_encoded_where_necessary() {
        let normalized = |url: &str| normalize(vec![url.into()]).remove(0);
        assert_eq!(normalized("http://a/%2f?q"), "http://a/%2f?q");
        assert_eq!(normalized("http://a/\u{e9}"), "http://a/%C3%A9");
        assert_eq!(normalized("http://a/a b"), "http://a/a%20b");
        assert_eq!(normalized("no url \u{e9}"), "no url \u{e9}");
    }
}
