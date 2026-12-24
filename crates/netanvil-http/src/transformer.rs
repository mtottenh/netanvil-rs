//! HTTP request transformers: headers for every request.

use std::cell::RefCell;

use netanvil_types::{HttpRequestSpec, RequestContext, RequestTransformer};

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
    headers: RefCell<Vec<(String, String)>>,
}

impl HeaderTransformer {
    pub fn new(headers: Vec<(String, String)>) -> Self {
        Self {
            headers: RefCell::new(headers),
        }
    }
}

impl RequestTransformer for HeaderTransformer {
    type Spec = HttpRequestSpec;

    fn transform(&self, mut spec: HttpRequestSpec, _context: &RequestContext) -> HttpRequestSpec {
        spec.headers.extend(self.headers.borrow().iter().cloned());
        spec
    }

    fn update_metadata(&self, headers: Vec<(String, String)>) {
        *self.headers.borrow_mut() = headers;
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
