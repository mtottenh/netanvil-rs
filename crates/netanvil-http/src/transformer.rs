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

/// Transformer that adds configured headers to every request.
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
            Headers::Parsed(headers) => spec.shared_headers = Some(headers.clone()),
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
