# A first WASM plugin

The plugin of the guide
[Write Your First Plugin](../../docs/plugins.md#in-wasm-written-in-rust), which
also explains how to try it out. The same in Lua is
[`../lua-plugin/shop.lua`](../lua-plugin/shop.lua).

```bash
rustup target add wasm32-wasip1
cargo build --target wasm32-wasip1 --release
netanvil-cli test --url http://your-target:8080 \
  --plugin target/wasm32-wasip1/release/shop_plugin.wasm \
  --rps 1000 --duration 30s
```

To start your own plugin, copy this directory and change `generate` in
`src/lib.rs`. The functions that a module has to export, and the layout of what
they get and return, are in the [reference](../../docs/plugins.md#wasm-plugin-1).
