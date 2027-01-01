//! The protocols and plugin languages, and what the rest of the program has to
//! know about each.
//!
//! What can be said in a value is in the table of facts, so that it is said once.
//! A new variant does not compile without its facts, and where the program treats
//! variants differently it uses a `match` without `_`.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{NetAnvilError, Result};
use crate::target::quoted;

/// An enum that knows its variants, so that no list of them can lack one: `ALL`.
#[macro_export]
macro_rules! kinds {
    ($(#[$attribute:meta])* pub enum $name:ident {
        $($(#[$about:meta])* $variant:ident,)*
    }) => {
        $(#[$attribute])*
        pub enum $name { $($(#[$about])* $variant,)* }

        impl $name {
            /// In the order in which they are declared.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];
        }
    };
}

kinds! {
    /// The protocol a test speaks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum Protocol {
        Http,
        Tcp,
        Udp,
        Dns,
        Redis,
    }
}

#[derive(Debug)]
pub struct ProtocolFacts {
    /// In lower case.
    pub name: &'static str,
    /// As in a sentence.
    pub title: &'static str,
    /// The schemes of its targets, which no other protocol has.
    pub schemes: &'static [Scheme],
    pub target_form: TargetForm,
    /// The limit on connections per core and target if the user does not choose
    /// one, with 0 for no limit. `None` if there are no connections, which could
    /// be kept or limited.
    ///
    /// HTTP has no limit, so that a slow target cannot hold back the load.
    pub default_max_connections: Option<usize>,
    /// The request timeout if the user does not choose one.
    ///
    /// Datagrams get lost, and nothing but the timeout tells: a request whose
    /// reply will never come is outstanding until then. So UDP and DNS have a
    /// shorter one. Five seconds is also what DNS resolvers wait.
    pub default_request_timeout: Duration,
    /// What to do instead of putting credentials into a target, if they have
    /// another place.
    pub credentials: Option<&'static str>,
}

impl ProtocolFacts {
    pub fn has_connections(&self) -> bool {
        self.default_max_connections.is_some()
    }
}

#[derive(Debug)]
pub struct Scheme {
    pub name: &'static str,
    /// Whether connections use TLS.
    pub is_encrypted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetForm {
    /// The client looks up the host.
    Url,
    /// `HOST:PORT`, with or without the scheme. Looked up before the test.
    Address,
}

const fn plain(name: &'static str) -> Scheme {
    Scheme {
        name,
        is_encrypted: false,
    }
}

const fn encrypted(name: &'static str) -> Scheme {
    Scheme {
        name,
        is_encrypted: true,
    }
}

impl Protocol {
    const HTTP: ProtocolFacts = ProtocolFacts {
        name: "http",
        title: "HTTP",
        schemes: &[plain("http"), encrypted("https")],
        target_form: TargetForm::Url,
        default_max_connections: Some(0),
        default_request_timeout: Duration::from_secs(30),
        credentials: Some(
            "send them in a header, for example with --header/-H or `headers`: \
             Authorization: Basic ...",
        ),
    };
    const TCP: ProtocolFacts = ProtocolFacts {
        name: "tcp",
        title: "TCP",
        schemes: &[plain("tcp")],
        target_form: TargetForm::Address,
        default_max_connections: Some(100),
        default_request_timeout: Duration::from_secs(30),
        credentials: None,
    };
    const UDP: ProtocolFacts = ProtocolFacts {
        name: "udp",
        title: "UDP",
        schemes: &[plain("udp")],
        target_form: TargetForm::Address,
        default_max_connections: None,
        default_request_timeout: Duration::from_secs(5),
        credentials: None,
    };
    const DNS: ProtocolFacts = ProtocolFacts {
        name: "dns",
        title: "DNS",
        schemes: &[plain("dns")],
        target_form: TargetForm::Address,
        default_max_connections: None,
        default_request_timeout: Duration::from_secs(5),
        credentials: None,
    };
    const REDIS: ProtocolFacts = ProtocolFacts {
        name: "redis",
        title: "Redis",
        schemes: &[plain("redis")],
        target_form: TargetForm::Address,
        default_max_connections: Some(100),
        default_request_timeout: Duration::from_secs(30),
        credentials: Some(
            "give the password with --redis-password-file, NETANVIL_REDIS_PASSWORD or \
             `protocol.password`",
        ),
    };

    pub fn facts(self) -> &'static ProtocolFacts {
        match self {
            Self::Http => &Self::HTTP,
            Self::Tcp => &Self::TCP,
            Self::Udp => &Self::UDP,
            Self::Dns => &Self::DNS,
            Self::Redis => &Self::REDIS,
        }
    }

    pub fn name(self) -> &'static str {
        self.facts().name
    }

    /// The protocol of a target, by its scheme.
    pub fn from_target(target: &str) -> Result<Self> {
        let (protocol, _) = by_scheme(target).ok_or_else(|| {
            NetAnvilError::Config(format!(
                "invalid target{}: it has to begin with {}",
                quoted(target),
                Self::all_schemes()
            ))
        })?;
        Ok(protocol)
    }

    /// For messages: `http://, https:// or tcp://`.
    pub fn all_schemes() -> String {
        let schemes = Self::ALL.iter().flat_map(|p| p.facts().schemes);
        let schemes: Vec<_> = schemes.map(|s| format!("{}://", s.name)).collect();
        enumerate(&schemes, "or")
    }

    /// For messages: `http, tcp and redis`.
    pub fn names(protocols: &[Self]) -> String {
        let names: Vec<_> = protocols.iter().map(|p| p.name().into()).collect();
        enumerate(&names, "and")
    }
}

/// The protocol of a target and the scheme that says so. The case does not matter.
fn by_scheme(target: &str) -> Option<(Protocol, &'static Scheme)> {
    let (given, _) = target.split_once("://")?;
    Protocol::ALL.iter().find_map(|protocol| {
        let mut schemes = protocol.facts().schemes.iter();
        let scheme = schemes.find(|scheme| scheme.name.eq_ignore_ascii_case(given))?;
        Some((*protocol, scheme))
    })
}

/// Whether the scheme of a target asks for TLS.
pub fn is_encrypted(target: &str) -> bool {
    by_scheme(target).is_some_and(|(_, scheme)| scheme.is_encrypted)
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

kinds! {
    /// Available plugin runtime types.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub enum PluginType {
        /// Lua script that runs once and describes the requests; native Rust
        /// generates them. HTTP only.
        Hybrid,
        /// Lua per-request generator.
        Lua,
        /// WASM module per-request generator.
        Wasm,
        /// Rhai per-request generator.
        Rhai,
        /// V8 JavaScript per-request generator. Requires the `v8` feature flag.
        Js,
        /// Python per-request generator. Requires the `python` feature flag.
        Python,
    }
}

#[derive(Debug)]
pub struct PluginFacts {
    /// In lower case, as on the command line.
    pub name: &'static str,
    pub other_names: &'static [&'static str],
    /// How the names of its files end. `None` if that does not tell it from
    /// another type.
    pub extension: Option<&'static str>,
    pub summary: &'static str,
    /// The source is text, otherwise a binary.
    pub is_text: bool,
    pub only_http: bool,
    /// It is called for every request, not only when it is loaded.
    pub generates_requests: bool,
    /// It cannot leave out the payload of a request, for which that of the
    /// configuration would be used.
    pub always_sets_payload: bool,
}

impl PluginType {
    pub fn facts(self) -> &'static PluginFacts {
        match self {
            Self::Hybrid => &PluginFacts {
                name: "hybrid",
                other_names: &[],
                extension: None,
                summary: "Lua configuration, native generator",
                is_text: true,
                only_http: true,
                generates_requests: false,
                always_sets_payload: false,
            },
            Self::Lua => &PluginFacts {
                name: "lua",
                other_names: &["luajit"],
                extension: Some("lua"),
                summary: "Lua per request",
                is_text: true,
                only_http: false,
                generates_requests: true,
                always_sets_payload: false,
            },
            Self::Wasm => &PluginFacts {
                name: "wasm",
                other_names: &[],
                extension: Some("wasm"),
                summary: "WASM per request",
                is_text: false,
                only_http: false,
                generates_requests: true,
                always_sets_payload: true,
            },
            Self::Rhai => &PluginFacts {
                name: "rhai",
                other_names: &[],
                extension: Some("rhai"),
                summary: "Rhai per request",
                is_text: true,
                only_http: false,
                generates_requests: true,
                always_sets_payload: false,
            },
            Self::Js => &PluginFacts {
                name: "js",
                other_names: &["v8", "javascript"],
                extension: Some("js"),
                summary: "V8 JavaScript, requires --features v8",
                is_text: true,
                only_http: false,
                generates_requests: true,
                always_sets_payload: false,
            },
            Self::Python => &PluginFacts {
                name: "python",
                other_names: &["py"],
                extension: Some("py"),
                summary: "Python per request, requires --features python",
                is_text: true,
                only_http: false,
                generates_requests: true,
                always_sets_payload: false,
            },
        }
    }

    pub fn name(self) -> &'static str {
        self.facts().name
    }

    /// The case does not matter.
    pub fn from_name(name: &str) -> Option<Self> {
        let is_named = |facts: &PluginFacts| {
            let mut names = facts.other_names.iter().chain([&facts.name]);
            names.any(|known| known.eq_ignore_ascii_case(name))
        };
        Self::ALL.iter().copied().find(|t| is_named(t.facts()))
    }

    /// By the name of its file.
    pub fn from_path(path: &str) -> Option<Self> {
        let extension = Path::new(path).extension()?.to_str()?;
        let has_it = |t: &Self| t.facts().extension == Some(extension);
        Self::ALL.iter().copied().find(has_it)
    }

    /// For messages.
    pub fn all_names() -> String {
        let names: Vec<_> = Self::ALL.iter().map(|t| t.name().into()).collect();
        enumerate(&names, "or")
    }
}

impl std::fmt::Display for PluginType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// For messages: `a, b and c`.
pub fn enumerate(names: &[String], last: &str) -> String {
    match names {
        [] => String::new(),
        [name] => name.clone(),
        [names @ .., name] => format!("{} {last} {name}", names.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scheme_decides_on_the_protocol() {
        for protocol in Protocol::ALL {
            for scheme in protocol.facts().schemes {
                for name in [scheme.name.to_string(), scheme.name.to_uppercase()] {
                    let target = format!("{name}://a:1");
                    assert_eq!(Protocol::from_target(&target).unwrap(), *protocol);
                    assert_eq!(is_encrypted(&target), scheme.is_encrypted);
                }
            }
        }
        for target in [
            "a:1",
            "",
            "ftp://a:1",
            "tcp:/a:1",
            " http://a",
            "tcpx://a:1",
        ] {
            let error = Protocol::from_target(target).unwrap_err().to_string();
            assert!(error.contains("invalid target"), "{error}");
            let all = "http://, https://, tcp://, udp://, dns:// or redis://";
            assert!(error.ends_with(all), "{error}");
        }
    }

    #[test]
    fn a_target_without_a_protocol_may_contain_a_password() {
        for target in ["me:hunter2@a", ":hunter2@a://b", "x://:hunter2@a"] {
            let error = Protocol::from_target(target).unwrap_err().to_string();
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    /// Otherwise the first one would win.
    #[test]
    fn nothing_stands_for_two() {
        let mut names: Vec<_> = PluginType::ALL.iter().map(|t| t.facts()).collect();
        let extensions: Vec<_> = names.iter().filter_map(|f| f.extension).collect();
        let schemes = Protocol::ALL.iter().flat_map(|p| p.facts().schemes);
        let schemes: Vec<_> = schemes.map(|s| s.name).collect();
        let names: Vec<_> = names
            .drain(..)
            .flat_map(|f| f.other_names.iter().copied().chain([f.name]))
            .collect();
        for mut all in [names, extensions, schemes] {
            let count = all.len();
            all.sort_unstable();
            all.dedup();
            assert_eq!(all.len(), count, "{all:?}");
        }
    }

    #[test]
    fn plugin_types_are_found_by_name_and_file() {
        for (name, expected) in [
            ("hybrid", PluginType::Hybrid),
            ("LuaJIT", PluginType::Lua),
            ("v8", PluginType::Js),
            ("Python", PluginType::Python),
        ] {
            assert_eq!(PluginType::from_name(name), Some(expected));
        }
        assert_eq!(PluginType::from_name("ruby"), None);
        assert_eq!(PluginType::from_path("a/b.c.lua"), Some(PluginType::Lua));
        for path in ["a.txt", "lua", "a.lua/b"] {
            assert_eq!(PluginType::from_path(path), None, "{path}");
        }
    }
}
