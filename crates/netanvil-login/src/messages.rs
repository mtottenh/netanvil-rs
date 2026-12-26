//! What a client and a leader say to each other.

use netanvil_certs::Id;
use netanvil_serve::without_values;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Failure, Start};

/// A message of a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Message {
    /// The first one.
    Start(Start),
    Next(Next),
}

/// A later message of a client, on another connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Next {
    pub version: u32,
    /// See [`Again::id`].
    pub id: String,
    /// For the method.
    pub message: Value,
}

/// What a leader answers, if nothing is wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reply {
    /// In PEM form.
    Certificate(String),
    Again(Again),
}

/// The method needs another message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Again {
    /// Of this login.
    pub id: String,
    /// How many seconds the client has to wait before it sends that.
    pub after: u64,
    /// From the method.
    pub reply: Value,
}

impl Message {
    /// The version comes first: whoever has another one hears about that, and not about
    /// some field that is missing.
    pub fn read(message: &[u8]) -> Result<Self, Failure> {
        #[derive(Deserialize)]
        struct Any {
            version: u32,
            /// Only later messages have it.
            #[serde(default)]
            id: Option<Value>,
        }
        let Any { version, id } = read(message)?;
        Start::check_version(version)?;
        match id {
            None => read(message).map(Self::Start),
            Some(_) => read(message).map(Self::Next),
        }
    }
}

fn read<'a, T: Deserialize<'a>>(message: &'a [u8]) -> Result<T, Failure> {
    serde_json::from_slice(message).map_err(|e| {
        let why = without_values(&e.to_string());
        Failure::Unusable(format!("this is no message for a login: {why}"))
    })
}

impl Next {
    pub fn id(&self) -> Result<Id, Failure> {
        self.id.parse().map_err(Failure::Unusable)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn error(message: Value) -> String {
        let read = Message::read(message.to_string().as_bytes());
        match read.unwrap_err() {
            Failure::Unusable(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn both_messages_are_recognised() {
        let start = json!({
            "version": 1,
            "name": "ann",
            "method": "ssh-key",
            "request": "PEM",
            "message": {"signature": "PEM"},
        });
        let read = Message::read(start.to_string().as_bytes()).unwrap();
        let Message::Start(first) = read else {
            panic!("{read:?}");
        };
        assert_eq!(serde_json::to_value(first).unwrap(), start);
        let next = json!({"version": 1, "id": "1234", "message": null});
        let read = Message::read(next.to_string().as_bytes()).unwrap();
        let Message::Next(second) = read else {
            panic!("{read:?}");
        };
        assert_eq!(serde_json::to_value(&second).unwrap(), next);
        assert!(second.id().is_err());

        // A mixture is neither of them.
        let mut both = start.clone();
        both["id"] = "1234".into();
        assert!(error(both).contains("unknown field `method`"));
        for missing in ["name", "method", "request", "message"] {
            let mut start = start.clone();
            start.as_object_mut().unwrap().remove(missing);
            let expected = format!("missing field `{missing}`");
            assert!(error(start).contains(&expected), "{missing}");
        }
    }

    #[test]
    fn whoever_has_another_version_hears_about_that() {
        let other = json!({"version": 2, "somebody": "else"});
        assert!(error(other).contains("version 1 of the login, not 2"));
        for bad in [json!({"name": "ann"}), json!([]), json!("version")] {
            assert!(error(bad).contains("no message for a login"));
        }
        let secret = json!({"version": 1, "name": ["secret"], "method": "secret"});
        assert!(!error(secret).contains("secret"));
    }

    #[test]
    fn replies_have_one_form() {
        let certificate = Reply::Certificate("PEM".into());
        let again = Reply::Again(Again {
            id: "1234".into(),
            after: 5,
            reply: json!({"code": "ABCD"}),
        });
        let expected = [
            json!({"certificate": "PEM"}),
            json!({"again": {"id": "1234", "after": 5, "reply": {"code": "ABCD"}}}),
        ];
        assert_eq!([certificate, again].map(|r| json!(r)), expected);
    }
}
