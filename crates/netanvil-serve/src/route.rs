//! What a service answers to.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::Html;
use axum::routing::{get, on, MethodFilter, MethodRouter};
use axum::{Extension, Json, Router};
use tokio::sync::Semaphore;
use tower::Layer;
use utoipa::openapi::path::{Operation, PathItem};
use utoipa::openapi::{
    ContentBuilder, Info, OpenApi, Paths, Ref, RefOr, Response, ResponseBuilder,
};
use utoipa::{PartialSchema, ToSchema};

use crate::answer::{ApiResponse, Refused};
use crate::audit::is_change;
use crate::bodies::Places;
use crate::guard::{absent, admit, require, sandbox, Guard, Purpose, DOCS_SCRIPT};
use crate::Permission;

/// A handler together with its documentation, which also says its method and path.
/// [`route!`](crate::route) makes one.
pub struct Documented<H> {
    documentation: OpenApi,
    handler: H,
}

impl<H> Documented<H> {
    #[doc(hidden)] // Nothing ensures that these two belong together.
    pub fn new(documentation: OpenApi, handler: H) -> Self {
        Self {
            documentation,
            handler,
        }
    }
}

/// A handler for [`Routes::add`]. Method, path and documentation come from its
/// `#[utoipa::path]`. The crate that uses this has to depend on utoipa.
#[macro_export]
macro_rules! route {
    ($handler:ident $(::<$($of:ty),+>)?) => {{
        #[derive(::utoipa::OpenApi)]
        #[openapi(paths($handler))]
        struct Documentation;
        let documentation = <Documentation as ::utoipa::OpenApi>::openapi();
        $crate::Documented::new(documentation, $handler $(::<$($of),+>)?)
    }};
}

/// What a service answers to, and which permission a client needs for it. `S` is
/// the state of the handlers.
///
/// A route can only be added with a permission:
///
/// ```
/// use netanvil_serve::{route, Permission, Routes};
///
/// #[utoipa::path(get, path = "/see", responses((status = 200)))]
/// async fn see() -> &'static str {
///     "a test"
/// }
///
/// Routes::<()>::default().add(Permission::ReadTests, route!(see));
/// ```
///
/// Without the permission, the same does not compile:
///
/// ```compile_fail,E0061
/// use netanvil_serve::{route, Permission, Routes};
///
/// #[utoipa::path(get, path = "/see", responses((status = 200)))]
/// async fn see() -> &'static str {
///     "a test"
/// }
///
/// Routes::<()>::default().add(route!(see));
/// ```
///
/// Nor does it without the documentation:
///
/// ```compile_fail,E0425
/// use netanvil_serve::{route, Permission, Routes};
///
/// async fn see() -> &'static str {
///     "a test"
/// }
///
/// Routes::<()>::default().add(Permission::ReadTests, route!(see));
/// ```
pub struct Routes<S = ()> {
    added: Vec<Added<S>>,
    documentation: OpenApi,
}

struct Added<S> {
    route: Route,
    handler: MethodRouter<S>,
    size: Size,
}

/// How large its bodies and answers can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Size {
    Small,
    Large,
}

/// One entry of [`Routes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    pub path: String,
    pub permission: Permission,
    /// See [`Routes::add_end`].
    pub ends: bool,
}

const TOO_MANY_CHANGES: &str = "This client has made too many changes within a minute. \
    `Retry-After` says when there is room for others";

const DOCS: &str = "/docs";

impl<S> Default for Routes<S> {
    fn default() -> Self {
        Self {
            added: Vec::new(),
            documentation: OpenApi::new(Info::default(), Paths::new()),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    /// Let clients with this permission use a route. `HEAD` comes with `GET`.
    ///
    /// Panics if there is such a route, if a permission that is only for looking at
    /// something would change something, and after [`Self::docs`].
    ///
    /// Bodies can have up to [`MAX_COMMAND_BYTES`](crate::MAX_COMMAND_BYTES), and what a
    /// client can `GET` is not much longer, however much there is: see [`Self::add_large`].
    pub fn add<H: Handler<T, S>, T: 'static>(
        self,
        permission: Permission,
        route: Documented<H>,
    ) -> Self {
        self.add_route(permission, route, Size::Small, false)
    }

    /// The same for a route whose bodies can have up to
    /// [`MAX_BODY_BYTES`](crate::MAX_BODY_BYTES), or whose answers can be large, as those
    /// with a list of anything are. The handler works on a body in
    /// [`work_on`](crate::work_on) or [`JsonBody`](crate::JsonBody), and makes an answer
    /// with [`LargeAnswers`](crate::LargeAnswers), which see to it that not too much of
    /// this happens at a time.
    pub fn add_large<H: Handler<T, S>, T: 'static>(
        self,
        permission: Permission,
        route: Documented<H>,
    ) -> Self {
        self.add_route(permission, route, Size::Large, false)
    }

    /// The same as [`Self::add`] for a route that ends a test, or the hold of its rate, and does
    /// nothing else. It works for somebody who has made too many other changes, any number of
    /// times. So the handler has to say with [`About::Nothing`](crate::About::Nothing) if that
    /// had ended already.
    pub fn add_end<H: Handler<T, S>, T: 'static>(
        self,
        permission: Permission,
        route: Documented<H>,
    ) -> Self {
        self.add_route(permission, route, Size::Small, true)
    }

    fn add_route<H: Handler<T, S>, T: 'static>(
        mut self,
        permission: Permission,
        route: Documented<H>,
        size: Size,
        ends: bool,
    ) -> Self {
        let Documented {
            mut documentation,
            handler,
        } = route;
        let (path, item) = documentation.paths.paths.iter_mut().next().expect("a path");
        let (path, (method, operation)) = (path.clone(), operation(item));
        assert!(
            method == Method::GET || !permission.only_reads(),
            "{permission:?} is not enough for {method} {path}"
        );
        let needed = format!("Clients need permission to {}.", permission.what_for());
        operation.description = Some(match operation.description.take() {
            Some(text) => format!("{text}\n\n{needed}"),
            None => needed,
        });
        // What the service itself refuses: see `Path` and `Query`, and the limits of bodies.
        let mut refusals = Vec::new();
        if operation.parameters.is_some() {
            refusals.push(("400", "What is wrong with the request"));
        }
        if method != Method::GET {
            refusals.push(("413", "The body is too large"));
        }
        if size == Size::Large {
            refusals.push(("503", "Others are sending or receiving something large"));
        }
        if is_change(permission) && !ends {
            refusals.push(("429", TOO_MANY_CHANGES));
        }
        if !refusals.is_empty() {
            let responses = &mut operation.responses.responses;
            for (status, why) in refusals {
                let refusal = || RefOr::T(refusal(why));
                responses.entry(status.into()).or_insert_with(refusal);
            }
            let mut schemas = vec![(ApiResponse::name().into(), ApiResponse::schema())];
            ApiResponse::schemas(&mut schemas);
            let components = documentation.components.get_or_insert_default();
            components.schemas.extend(schemas);
        }
        let filter = MethodFilter::try_from(method.clone()).expect("a usual method");
        self.documentation.merge(documentation);
        let route = Route {
            method,
            path,
            permission,
            ends,
        };
        self.push(route, on(filter, handler), size)
    }

    /// `GET /health`. It says that somebody answers, and no more.
    pub fn health(self) -> Self {
        self.add(Permission::ReadMetrics, route!(get_health))
    }

    /// `GET /docs`, an HTML page about all routes that were added before. It has to
    /// be the last one. The scripts of the page come from elsewhere, so they cannot
    /// use the service.
    pub fn docs(mut self, permission: Permission, title: &str) -> Self {
        self.documentation.info = Info::new(title, env!("CARGO_PKG_VERSION"));
        self.documentation.info.description = Some(
            "Clients need a certificate, which says what they may do. A request that is \
             refused is answered with `{\"ok\": false, \"error\": \"...\"}` and a status that \
             fits: 400 if the path, the query or the body is wrong, 403 if the client may \
             not do this, 413 if the body is too large, 429 if somebody asks for more than \
             there may be, 503 if \
             there is no room for it at the moment."
                .into(),
        );
        // All who read it at the same time get the same one.
        let html = Bytes::from(page(title, &self.documentation));
        let show = move || std::future::ready(Html(html.clone()));
        let page = get(show).layer(from_fn(sandbox));
        let route = Route {
            method: Method::GET,
            path: DOCS.into(),
            permission,
            ends: false,
        };
        self.push(route, page, Size::Small)
    }

    fn push(mut self, route: Route, handler: MethodRouter<S>, size: Size) -> Self {
        let Route { method, path, .. } = &route;
        let mut routes = self.added.iter().map(|added| &added.route);
        let last = routes.clone().next_back();
        assert!(
            routes.all(|r| r.method != *method || r.path != *path),
            "{method} {path} exists"
        );
        assert!(
            last.is_none_or(|r| r.path != DOCS),
            "{method} {path} would not be in {DOCS}, which has to be the last one"
        );
        self.added.push(Added {
            route,
            handler,
            size,
        });
        self
    }

    /// Everything that was added.
    pub fn list(&self) -> Vec<Route> {
        self.added.iter().map(|added| added.route.clone()).collect()
    }

    /// What `GET /docs` shows, in the form of OpenAPI.
    pub fn documentation(&self) -> &OpenApi {
        &self.documentation
    }

    /// Without everything that needs another permission.
    pub(crate) fn only(mut self, permission: Permission) -> Self {
        self.added
            .retain(|added| added.route.permission == permission);
        self
    }

    pub fn with_state(self, state: S) -> Routes {
        let with_state = |added: Added<S>| Added {
            route: added.route,
            handler: added.handler.with_state(state.clone()),
            size: added.size,
        };
        Routes {
            added: self.added.into_iter().map(with_state).collect(),
            documentation: self.documentation,
        }
    }
}

/// Shows the documentation in a browser.
pub(crate) fn page(title: &str, documentation: &OpenApi) -> String {
    let json = serde_json::to_string(documentation).expect("maps with text as keys");
    // Nothing in a text may end the element that it is in.
    let json = json.replace('<', "\\u003c");
    include_str!("docs.html")
        .replace("$title", title)
        .replace("$script", DOCS_SCRIPT)
        .replace("$documentation", &json)
}

/// The only one of a path, and its method.
fn operation(item: &mut PathItem) -> (Method, &mut Operation) {
    let all = [
        (Method::GET, &mut item.get),
        (Method::PUT, &mut item.put),
        (Method::POST, &mut item.post),
        (Method::DELETE, &mut item.delete),
        (Method::PATCH, &mut item.patch),
    ];
    let mut documented = all
        .into_iter()
        .filter_map(|(method, operation)| Some((method, operation.as_mut()?)));
    let first = documented.next().expect("a usual method");
    assert!(documented.next().is_none(), "one method for each handler");
    first
}

/// An answer of [`Refused`].
fn refusal(description: &str) -> Response {
    let body = ContentBuilder::new().schema(Some(Ref::from_schema_name(ApiResponse::name())));
    ResponseBuilder::new()
        .description(description)
        .content("application/json", body.build())
        .build()
}

/// Always `ok`. Probes have no certificate: there is a port of its own for them.
#[utoipa::path(get, path = "/health", responses((status = 200, body = ApiResponse)))]
async fn get_health() -> Json<ApiResponse> {
    Json(ApiResponse::success())
}

impl Routes {
    pub(crate) fn into_router(self, guard: Arc<Guard>) -> Router {
        let mut router = Router::new();
        for Added {
            route,
            handler,
            size,
        } in self.added
        {
            let purpose = Purpose {
                needed: route.permission,
                ends: route.ends,
            };
            let purpose = (guard.clone(), purpose);
            let mut handler = handler.route_layer(from_fn_with_state(purpose, require));
            if size == Size::Large {
                // Whoever is slow to receive an answer only holds up their own next one.
                let places = match route.method {
                    Method::GET => Semaphore::MAX_PERMITS,
                    _ => guard.limits.large_bodies,
                };
                let places = Places::new(places, guard.limits.stuck);
                handler = handler.route_layer(Extension(places));
            }
            router = router.route(&route.path, handler);
        }
        let absent = |status, error: &'static str| {
            let guard = guard.clone();
            move |request| absent(guard.clone(), request, Refused::new(status, error))
        };
        let router = router
            .method_not_allowed_fallback(absent(
                StatusCode::METHOD_NOT_ALLOWED,
                "this path does not have this method",
            ))
            .fallback(absent(StatusCode::NOT_FOUND, "not found"))
            // The guard has its own limit.
            .layer(DefaultBodyLimit::disable());
        // Around the whole router, which has the last word about some headers. Its own
        // method `layer` would only be around each route.
        let admit = from_fn_with_state(guard, admit);
        Router::new().fallback_service(admit.layer(router))
    }
}
