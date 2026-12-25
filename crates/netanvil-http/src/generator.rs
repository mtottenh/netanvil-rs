//! Built-in HTTP request generator.

use bytes::Bytes;
use netanvil_types::target::Targets;
use netanvil_types::{GenerateError, HttpRequestSpec, RequestContext, RequestGenerator};

/// Simple request generator that round-robins through configured URLs.
///
/// The URLs are normalized up front, for example to encode a non-ASCII host, so
/// that the client does not have to.
pub struct SimpleGenerator {
    targets: Vec<String>,
    method: http::Method,
    body: Option<Bytes>,
    index: usize,
    native: Option<Visits>,
}

/// PROTOTYPE: the visit of visit.lua without Lua.
struct Visits {
    think: f64,
    random: u64,
    visits: Vec<Visit>,
}

#[derive(Default)]
struct Visit {
    id: u64,
    step: u32,
    token: String,
}

type Next = netanvil_types::SessionNext<HttpRequestSpec>;

impl Visits {
    fn pause(&mut self) -> std::time::Duration {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        let random = (self.random >> 11) as f64 / (1u64 << 53) as f64;
        std::time::Duration::from_secs_f64(self.think * (0.5 + random))
    }
}

impl SimpleGenerator {
    pub fn new(targets: Vec<String>, method: http::Method) -> Self {
        assert!(!targets.is_empty(), "at least one target URL required");
        Self {
            targets: normalize(targets),
            method,
            body: None,
            index: 0,
            native: std::env::var("NATIVE_SESSIONS").ok().map(|think| Visits {
                think: think.parse().unwrap(),
                random: 0x9E37_79B9_7F4A_7C15,
                visits: Vec::new(),
            }),
        }
    }

    /// Send this body with every request.
    pub fn with_body(mut self, body: Option<Bytes>) -> Self {
        self.body = body;
        self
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
            body: self.body.clone(),
            ..Default::default()
        })
    }

    fn has_sessions(&self) -> bool {
        self.native.is_some()
    }

    fn session_start(&mut self, slot: u32, id: u64) -> Result<Next, GenerateError> {
        let base = &self.targets[id as usize % self.targets.len()];
        let base = base.trim_end_matches('/').to_owned();
        let native = self.native.as_mut().unwrap();
        let slot = slot as usize;
        if native.visits.len() <= slot {
            native.visits.resize_with(slot + 1, Visit::default);
        }
        native.visits[slot] = Visit {
            id,
            ..Default::default()
        };
        Ok(Next::Request(
            HttpRequestSpec {
                method: http::Method::POST,
                url: format!("{base}/login"),
                body: Some(format!("user=user{id}&password=secret").into()),
                ..Default::default()
            },
            std::time::Duration::ZERO,
        ))
    }

    fn session_respond(
        &mut self,
        slot: u32,
        result: &netanvil_types::ExecutionResult,
    ) -> Result<Next, GenerateError> {
        let native = self.native.as_mut().unwrap();
        let pause = native.pause();
        let visit = &mut native.visits[slot as usize];
        // Each session stays with one of the targets.
        let base = &self.targets[visit.id as usize % self.targets.len()];
        let base = base.trim_end_matches('/').to_owned();
        if result.status != Some(200) {
            return Ok(Next::Done(std::time::Duration::ZERO));
        }
        if visit.step == 0 {
            let headers = result.response_headers.iter().flatten();
            let token = headers.into_iter().find(|(name, _)| name == "x-token").unwrap();
            visit.token = format!("Bearer {}", token.1);
        }
        visit.step += 1;
        let headers = vec![("Authorization".into(), visit.token.clone())];
        Ok(match visit.step {
            step @ 1..=5 => Next::Request(
                HttpRequestSpec {
                    method: http::Method::GET,
                    url: format!("{base}/products?page={step}&user=user{}", visit.id),
                    headers,
                    ..Default::default()
                },
                pause,
            ),
            6 => Next::Request(
                HttpRequestSpec {
                    method: http::Method::POST,
                    url: format!("{base}/cart?user=user{}", visit.id),
                    headers,
                    body: Some("product=17".into()),
                    ..Default::default()
                },
                pause,
            ),
            _ => Next::Done(std::time::Duration::ZERO),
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

/// Factory for generators that round-robin `method` requests over `targets`,
/// each with this body if there is one.
///
/// # Panics
///
/// The returned factory panics if `targets` is empty.
pub fn generator_factory(
    targets: Vec<String>,
    method: http::Method,
    body: Option<Bytes>,
) -> HttpGeneratorFactory {
    Box::new(move |_core_id| {
        let generator = SimpleGenerator::new(targets.clone(), method.clone());
        Box::new(generator.with_body(body.clone()))
    })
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
