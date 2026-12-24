//! The Lua plugin of the guide in docs/plugins.md, run with the real binary.
//! The WASM one is in `wasm_examples.rs`.

mod common;
mod shop;

#[test]
fn the_lua_shop_sends_what_the_guide_says() {
    shop::check_shop(&shop::repository().join("examples/lua-plugin/shop.lua"));
}
