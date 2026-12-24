//! HTTP request transformers: headers for every request.

use std::cell::RefCell;
use std::rc::Rc;

use http::HeaderMap;
use netanvil_types::{HttpRequestSpec, RequestContext, RequestTransformer};

use crate::executor::parse_headers;

/// Transformer that passes requests through unchanged.
pub struct NoopTransformer;

impl RequestTransformer for NoopTransformer {
    type Spec = HttpRequestSpec;

    fn transform(&self, spec: HttpRequestSpec, _context: &RequestContext) -> HttpRequestSpec {
        spec
    }
}

/// Transformer that adds configured headers to every request, after those that it
/// already has. They become part of [`HttpRequestSpec::shared_headers`].
///
/// Uses `RefCell` for interior mutability so headers can be updated
/// mid-test via `update_metadata(&self, ...)` while the transformer
/// is `Rc`-shared with spawned tasks.
pub struct HeaderTransformer {
    headers: RefCell<Headers>,
}

enum Headers {
    Parsed(Rc<HeaderMap>),
    /// At least one of them is not valid. Left to the client, which reports it
    /// for every request.
    Invalid(Vec<(String, String)>),
}

impl From<Vec<(String, String)>> for Headers {
    fn from(headers: Vec<(String, String)>) -> Self {
        let mut parsed = HeaderMap::new();
        match parse_headers(&headers, &mut parsed) {
            Ok(()) => Self::Parsed(Rc::new(parsed)),
            Err(_) => Self::Invalid(headers),
        }
    }
}

impl HeaderTransformer {
    pub fn new(headers: Vec<(String, String)>) -> Self {
        Self {
            headers: RefCell::new(headers.into()),
        }
    }
}

impl RequestTransformer for HeaderTransformer {
    type Spec = HttpRequestSpec;

    fn transform(&self, mut spec: HttpRequestSpec, _context: &RequestContext) -> HttpRequestSpec {
        match &*self.headers.borrow() {
            Headers::Parsed(headers) => match &mut spec.shared_headers {
                None => spec.shared_headers = Some(headers.clone()),
                Some(others) if !headers.is_empty() => {
                    let others = Rc::make_mut(others);
                    for (name, value) in &**headers {
                        others.append(name, value.clone());
                    }
                }
                Some(_) => {}
            },
            Headers::Invalid(headers) => spec.headers.extend(headers.iter().cloned()),
        }
        spec
    }

    fn update_metadata(&self, headers: Vec<(String, String)>) {
        *self.headers.borrow_mut() = headers.into();
    }
}

/// Per-core factory for [`netanvil_types::RequestTransformer`]s over HTTP requests.
pub type HttpTransformerFactory =
    Box<dyn Fn(usize) -> Box<dyn RequestTransformer<Spec = HttpRequestSpec>> + Send + Sync>;

/// Factory for transformers that add `headers` to every request.
pub fn transformer_factory(headers: Vec<(String, String)>) -> HttpTransformerFactory {
    // Also without headers, because they can be set while the test runs.
    Box::new(move |_core_id| Box::new(HeaderTransformer::new(headers.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn shared_headers_of_the_generator_are_kept() {
        let headers = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            let owned = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
            list.iter().map(owned).collect()
        };
        let Headers::Parsed(generated) = headers(&[("x-a", "2"), ("x-b", "3")]).into() else {
            unreachable!()
        };
        let spec = HttpRequestSpec {
            headers: headers(&[("x-a", "1")]),
            shared_headers: Some(generated.clone()),
            ..Default::default()
        };
        let now = Instant::now();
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
        let transformer = HeaderTransformer::new(headers(&[("x-c", "4")]));
        // Twice, as nothing may be added to what requests share.
        for _ in 0..2 {
            let spec = transformer.transform(spec.clone(), &context);
            let all: Vec<_> = spec.all_headers().collect();
            let expected: [(&str, &[u8]); 4] =
                [("x-a", b"1"), ("x-a", b"2"), ("x-b", b"3"), ("x-c", b"4")];
            assert_eq!(all, expected);
        }
        transformer.update_metadata(vec![]);
        let spec = transformer.transform(spec.clone(), &context);
        assert!(Rc::ptr_eq(&spec.shared_headers.unwrap(), &generated));
    }
}
