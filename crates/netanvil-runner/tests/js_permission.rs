//! In a process of its own, because the permission is for the whole process.
#![cfg(feature = "v8")]

use netanvil_runner::{allow_js_plugins, prepare};
use netanvil_types::{PluginConfig, PluginType, TestConfig};

#[test]
fn js_plugins_need_permission() {
    let test = |plugin_type| {
        let source = match plugin_type {
            PluginType::Js => "function generate() {}",
            _ => "function generate() end",
        };
        prepare(TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            num_cores: 1,
            plugin: Some(PluginConfig {
                plugin_type,
                source: source.into(),
                limits: Default::default(),
            }),
            ..Default::default()
        })
        .map(drop)
        .map_err(|e| e.to_string())
    };
    let error = test(PluginType::Js).unwrap_err();
    assert!(error.contains("--allow-js-plugins"), "{error}");
    assert_eq!(test(PluginType::Lua), Ok(()));
    allow_js_plugins().unwrap();
    assert_eq!(test(PluginType::Js), Ok(()));
}
