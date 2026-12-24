//! What all services have in common in what they accept and answer.

use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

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

/// Why a request is not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub status: StatusCode,
    pub error: String,
}

impl Refused {
    pub fn new(status: StatusCode, error: impl Into<String>) -> Self {
        let error = error.into();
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
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        (self.status, Json(ApiResponse::error(self.error))).into_response()
    }
}

/// The body of a request, which has to be JSON. Extracts like [`Json`], but
/// refuses what is not a `T` in the same form as everything else.
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = Refused;

    async fn from_request(request: Request, state: &S) -> Result<Self, Refused> {
        match Json::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(e) => Err(Refused::invalid(without_texts(&format!(
                "invalid JSON: {e}"
            )))),
        }
    }
}

/// An error of serde without the texts that it quotes. It says what it has found in
/// place of what it expected, and that may be a password: errors end up in logs.
/// The name of the field and the position stay.
pub fn without_texts(error: &str) -> String {
    const START: &str = "string \"";
    let mut kept = String::new();
    let mut rest = error;
    while let Some((before, quoted)) = rest.split_once(START) {
        kept += before;
        kept += "a string";
        let mut is_escaped = false;
        let end = quoted.find(|c| {
            let is_end = c == '"' && !is_escaped;
            is_escaped = c == '\\' && !is_escaped;
            is_end
        });
        rest = end.map_or("", |end| &quoted[end + 1..]);
    }
    kept + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_do_not_quote_texts() {
        let secret = "se\"cr\\\"et\\";
        for json in [
            serde_json::json!([[secret]]),
            serde_json::json!([secret, secret]),
            serde_json::json!(secret),
        ] {
            let result = serde_json::from_value::<Vec<Vec<u8>>>(json);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("cr"), "{error}");
            let shown = without_texts(&error);
            assert!(!shown.contains("cr") && !shown.contains("et"), "{shown}");
            let expected = "invalid type: a string, expected ";
            assert!(shown.starts_with(expected), "{shown}");
        }
        let other = "headers: missing field `name` at line 1 column 2";
        assert_eq!(without_texts(other), other);
        assert_eq!(without_texts("string \"half"), "a string");
    }
}
