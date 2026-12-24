//! Lua 5.4 plugin runtime for netanvil-rs.
//!
//! An alternative to LuaJIT for scripts that need Lua 5.4, with its integers,
//! bitwise operators and `utf8` library, or for platforms that LuaJIT does not
//! support. It interprets scripts, which makes long computations far slower.
//!
//! The implementation and the script interface are those of
//! `netanvil-plugin-luajit`, built with the feature `lua54`. A program can
//! contain only one of the two, because both define the same C functions.

pub use netanvil_plugin_luajit::{config_from_lua, LuaJitGenerator as Lua54Generator};

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::{GenerateError, RequestContext, RequestGenerator, UdpRequestSpec};

    fn generate(body: &str) -> std::result::Result<UdpRequestSpec, GenerateError> {
        let now = std::time::Instant::now();
        let ctx = RequestContext {
            request_id: 1,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        let script = format!("function generate(ctx) {body} end");
        Lua54Generator::new(&script, &["127.0.0.1:1".into()])
            .unwrap()
            .generate(&ctx)
    }

    #[test]
    fn targets_and_failures() {
        assert_eq!(generate("return {payload = 'x'}").unwrap().target.port(), 1);
        let own = generate("return {payload = 'x', target = '127.0.0.9:9'}").unwrap();
        assert_eq!(own.target.to_string(), "127.0.0.9:9");
        assert!(generate("error('boom')").is_err());
        assert!(Lua54Generator::<UdpRequestSpec>::new("x = 1", &[]).is_err());
        // The language is that of Lua 5.4.
        let halves = generate("return {payload = _VERSION .. 7 // 2}").unwrap();
        assert_eq!(halves.payload, &b"Lua 5.43"[..]);
    }
}
