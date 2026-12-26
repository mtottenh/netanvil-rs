//! What all services have in common in what they accept and answer.

use axum::body::Bytes;
use axum::extract::{self, FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::bodies::{work_on, JsonSize, StillGood};
use crate::guard::{is_json, NOT_JSON};

/// The answer to a request that asks for nothing but success, and to everyone
/// that is refused.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ApiResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ApiResponse {
    pub fn success() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
        }
    }
}

/// The longest error that a client gets. Whoever asks for something wrong can have as many
/// errors as they want at the same time, without reading any.
pub const MAX_ERROR_BYTES: usize = 64 * 1024;

/// An error, without its end if it is too long, as it can repeat a part of the request.
pub fn shortened(error: String) -> String {
    shortened_to(MAX_ERROR_BYTES, error)
}

/// The same for another limit.
pub fn shortened_to(max_bytes: usize, mut error: String) -> String {
    const END: &str = "... (shortened)";
    if error.len() > max_bytes {
        let mut ends = (0..=max_bytes - END.len()).rev();
        let end = ends.find(|end| error.is_char_boundary(*end));
        error.truncate(end.expect("0 is one"));
        error += END;
        error.shrink_to_fit();
    }
    error
}

/// Why a request is not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub status: StatusCode,
    pub error: String,
}

impl Refused {
    pub fn new(status: StatusCode, error: impl Into<String>) -> Self {
        let error = shortened(error.into());
        Self { status, error }
    }

    /// It could never be carried out.
    pub fn invalid(error: impl ToString) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error.to_string())
    }

    pub fn not_found(error: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, error)
    }

    /// It does not fit what the service is doing at the moment.
    pub fn conflict(error: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, error)
    }

    /// The client may not do that.
    pub fn forbidden(error: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, error)
    }

    /// Nobody can do that at the moment.
    pub fn unavailable(error: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, error)
    }

    /// A request that did not come through a service. There is none in practice, but
    /// nobody gets anything by default.
    pub(crate) fn unknown_client() -> Self {
        let why = "nobody has looked at the certificate";
        Self::new(StatusCode::FORBIDDEN, why)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let body = Json(ApiResponse::error(self.error.clone()));
        let mut response = (self.status, body).into_response();
        // For the record.
        response.extensions_mut().insert(self);
        response
    }
}

/// The part of the path that is different each time. Extracts like
/// [`axum::extract::Path`], but refuses in the same form as everything else what is not a
/// `T`, or not even text. It has the same name, because utoipa knows it by that.
pub struct Path<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send> FromRequestParts<S> for Path<T> {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Refused> {
        let path = extract::Path::from_request_parts(parts, state).await;
        let extract::Path(value) = path.map_err(invalid)?;
        Ok(Self(value))
    }
}

/// What follows the `?`. Extracts like [`axum::extract::Query`], see [`Path`].
pub struct Query<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Query<T> {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Refused> {
        let query = extract::Query::from_request_parts(parts, state).await;
        let extract::Query(value) = query.map_err(invalid)?;
        Ok(Self(value))
    }
}

fn invalid(error: impl ToString) -> Refused {
    Refused::invalid(without_values(&error.to_string()))
}

/// The body of a request, which has to be JSON. Extracts like [`Json`], but
/// refuses what is not a `T` in the same form as everything else.
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send + 'static> FromRequest<S> for JsonBody<T> {
    type Rejection = Refused;

    async fn from_request(request: Request, _: &S) -> Result<Self, Refused> {
        Self::read(request, None, |value| Ok(Self(value))).await
    }
}

/// JSON is only explained if it is no longer than this and has no more values. An
/// explanation takes several copies of it, and that of a small object can have a hundred
/// times its size.
const MAX_EXPLAINED: (usize, usize) = (1024 * 1024, 5000);

/// What explains JSON that is not in the expected form, but perhaps in an older one.
pub struct Explain {
    /// Returns nothing about JSON that is not in the older form either. What it returns
    /// must not repeat secrets.
    pub explain: fn(&serde_json::Value) -> Option<String>,
    /// What to say in addition to the error of serde if the JSON is too large for that.
    pub if_large: &'static str,
}

impl Explain {
    fn error(&self, body: &[u8], error: String) -> String {
        let (bytes, values) = MAX_EXPLAINED;
        if body.len() > bytes || JsonSize::of_json(body).values() > values {
            return format!("{error}; {}", self.if_large);
        }
        let json = serde_json::from_slice(body).ok();
        json.and_then(|json| (self.explain)(&json)).unwrap_or(error)
    }
}

impl<T: DeserializeOwned> JsonBody<T> {
    /// Read a body for which there may be a better error than what serde says about JSON
    /// that is not a `T`.
    ///
    /// `then` gets a `T`. For everything that takes long with a large one: like the rest
    /// of this, it holds nobody up, see [`work_on`]. It can also act on it, as the
    /// certificate of the client was checked [again](StillGood) just before.
    pub async fn read<R: Send + 'static>(
        request: Request,
        explain: Option<Explain>,
        then: impl FnOnce(T) -> Result<R, Refused> + Send + 'static,
    ) -> Result<R, Refused> {
        if !is_json(request.headers()) {
            return Err(Refused::invalid(NOT_JSON));
        }
        let read = move |body: Bytes, client: &StillGood| {
            let error = match Json::from_bytes(&body) {
                Ok(Json(value)) => {
                    client.check()?;
                    return then(value);
                }
                Err(e) => without_values(&format!("invalid JSON: {e}")),
            };
            Err(Refused::invalid(match explain {
                Some(explain) => explain.error(&body, error),
                None => error,
            }))
        };
        work_on(request, read).await?
    }
}

/// An error of serde without the texts and numbers that it repeats. It says what it has found in
/// place of what it expected, and that may be a password: errors end up in logs.
/// The name of the field and the position stay.
pub fn without_values(error: &str) -> String {
    const STARTS: [(&str, &str); 3] = [
        ("string \"", "a string"),
        ("integer `", "an integer"),
        ("floating point `", "a floating point number"),
    ];
    let mut kept = String::new();
    let mut rest = error;
    // The first one, since a string can look like another.
    let first = |text: &str| {
        let found = STARTS
            .iter()
            .filter_map(|(start, name)| Some((text.find(start)?, start, name)));
        found.min_by_key(|(at, ..)| *at)
    };
    while let Some((at, start, name)) = first(rest) {
        kept += &rest[..at];
        kept += name;
        let quoted = &rest[at + start.len()..];
        let mark = start.chars().last();
        let mut is_escaped = false;
        let end = quoted.find(|c| {
            let is_end = Some(c) == mark && !is_escaped;
            is_escaped = c == '\\' && !is_escaped;
            is_end
        });
        rest = end.map_or("", |end| &quoted[end + 1..]);
    }
    kept + rest
}

#[cfg(test)]
mod tests {
    use axum::body::Body;

    use super::*;

    #[tokio::test]
    async fn an_explanation_takes_the_place_of_an_error_about_the_json() {
        let read = |kind: &'static str, body: &'static str| async move {
            let request = Request::post("/").header("content-type", kind);
            let request = request.body(Body::from(body)).unwrap();
            let explain = Explain {
                explain: |json| {
                    let old = json.get("old").or(json.get(0))?;
                    Some(format!("it is {old}"))
                },
                if_large: "see the guide",
            };
            let read = JsonBody::<Vec<u8>>::read(request, Some(explain), Ok).await;
            read.map_err(|refused| (refused.status.as_u16(), refused.error))
        };
        let json = "application/json";
        assert_eq!(read(json, "[1]").await, Ok(vec![1]));
        let error = read(json, r#"{"old": 5}"#).await.unwrap_err();
        assert_eq!(error, (400, "it is 5".into()));
        for (kind, body, expected) in [
            (json, "{}", "expected a sequence"),
            (json, "{", "invalid JSON"),
            // Nothing is wrong with the JSON.
            ("text/plain", "[1]", "Content-Type"),
        ] {
            let (status, error) = read(kind, body).await.unwrap_err();
            assert_eq!(status, 400);
            assert!(error.contains(expected), "{error}");
        }
    }

    /// That would take many times its size in memory.
    #[test]
    fn only_small_json_is_explained() {
        let explain = Explain {
            explain: |_| Some("it is old".into()),
            if_large: "see the guide",
        };
        let (bytes, values) = MAX_EXPLAINED;
        let long = |bytes| format!("\"{}\"", "x".repeat(bytes - 2));
        let many = |values| format!("[{{}}{}]", ",{}".repeat(values / 2 - 1));
        for (json, expected) in [
            (long(bytes), "it is old"),
            (long(bytes + 1), "wrong; see the guide"),
            (many(values - 1), "it is old"),
            (many(values + 1), "wrong; see the guide"),
        ] {
            let error = explain.error(json.as_bytes(), "wrong".into());
            assert_eq!(error, expected, "{} bytes", json.len());
        }
    }

    #[test]
    fn an_error_is_never_as_long_as_the_body() {
        for letter in ["x", "\u{fc}", "\u{1f600}"] {
            let error = Refused::invalid(letter.repeat(MAX_ERROR_BYTES + 1)).error;
            assert!((MAX_ERROR_BYTES - 3..=MAX_ERROR_BYTES).contains(&error.len()));
            assert!(error.starts_with(letter) && error.ends_with("(shortened)"));
        }
        let exact = "x".repeat(MAX_ERROR_BYTES);
        assert_eq!(Refused::invalid(&exact).error, exact);
    }

    #[test]
    fn errors_do_not_repeat_values() {
        let secret = "se\"cr\\\"et\\";
        for json in [
            serde_json::json!([[secret]]),
            serde_json::json!([secret, secret]),
            serde_json::json!(secret),
        ] {
            let result = serde_json::from_value::<Vec<Vec<u8>>>(json);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("cr"), "{error}");
            let shown = without_values(&error);
            assert!(!shown.contains("cr") && !shown.contains("et"), "{shown}");
            let expected = "invalid type: a string, expected ";
            assert!(shown.starts_with(expected), "{shown}");
        }
        let other = "headers: missing field `name` at line 1 column 2";
        assert_eq!(without_values(other), other);
        assert_eq!(without_values("string \"half"), "a string");

        for (json, found) in [
            (serde_json::json!([86753, 1]), "an integer"),
            (serde_json::json!([-86753]), "an integer"),
            (serde_json::json!([867.53]), "a floating point number"),
            (serde_json::json!(["integer `86753` \"86753"]), "a string"),
        ] {
            let result = serde_json::from_value::<Vec<Vec<u8>>>(json);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("867"), "{error}");
            let expected = format!("invalid type: {found}, expected a sequence");
            assert_eq!(without_values(&error), expected);
        }
    }
}
