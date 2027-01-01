# Plugin System

netanvil-rs supports several plugin types for custom request generation, ranging
from zero-overhead declarative configuration to full per-request programmability.
Lua is the one to start with: LuaJIT compiles the scripts to machine code while they
run, so that they are easy to write and fast at once.

**New here?** [Write your first plugin](#write-your-first-plugin), step by step, in
Lua or in WASM.

## Quick Start

```bash
# Hybrid: Lua configures patterns, native Rust executes (fastest, HTTP only)
netanvil-cli test --url http://api.example.com --plugin config.lua --plugin-type hybrid

# Lua: per-request scripting via LuaJIT (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.lua
netanvil-cli test --url dns://8.8.8.8:53 --plugin dns_enumeration.lua
netanvil-cli test --url tcp://echo-server:7000 --plugin tcp_generator.lua

# Rhai: per-request scripting, with a syntax like Rust (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.rhai

# WASM: compiled module, for example from Rust (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.wasm

# JavaScript: V8, only in builds with `--features v8` (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.js

# Python: with its standard library, only in builds with `--features python` (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.py
```

The `--plugin-type` flag accepts `hybrid`, `lua`, `rhai`, `wasm`, `js`, or `python`.
If omitted, it is auto-detected from the file extension (`.lua` defaults to
per-request Lua, `.rhai` to Rhai, `.wasm` to WASM, `.js` to JavaScript, `.py` to
Python).

`--url` and `--plugin` belong together: the plugin gets the URLs in `init`. An
HTTP plugin that returns complete URLs of its own can do without `--url`.

The scheme of `--url` selects the protocol: `http://` or `https://` for HTTP,
`tcp://` for TCP, `udp://` for UDP, `dns://` for DNS, `redis://` for Redis. The
plugin's `generate()` function must return a table matching the protocol (see
[Multi-Protocol Plugins](#multi-protocol-plugins) below).

CI runs the Lua, Rhai and Python scripts of this document, and builds its WASM example
from the files it shows. It does not run the JavaScript blocks, or those that are
only fragments.

---

## Write Your First Plugin

The same plugin in Lua and in WASM: the users of a small shop. Nine requests in
ten look at an item under `/items/`, the tenth is a `POST` to `/orders` with a
JSON body, every one names its user in a header, and if the server hands out a
session token, it is sent back. Both need `netanvil-cli` on your `PATH`; see
[the README](../README.md) for how to build it.

To try it out, start a web server in a second terminal. Any will do; this one
comes with Python and prints every request that arrives:

```sh
python3 -m http.server 8000 --bind 127.0.0.1
```

It has none of the shop's pages and answers 404 and 501. `--error-threshold 0`
in the commands below counts those as answers instead of errors. Leave the
option out against a real server.

### In Lua

Save this as `shop.lua` in an empty directory:

```lua examples/lua-plugin/shop.lua
-- A first Lua plugin: the users of a small shop.
--
-- Nine requests in ten look at an item, the tenth orders one. If the server
-- hands out a session token, all further requests carry it.

local base  -- the URL of the shop
local token -- the session token, once the server has sent one

-- Called once on every core, with the values of --url.
function init(targets)
    base = targets[1]:gsub("/$", "")
end

-- Called for every request. Returns the request to send.
function generate(ctx)
    local user = ctx.request_id % 1000
    local item = ctx.request_id % 50

    local headers = { ["X-User"] = "user-" .. user }
    if token then
        headers["Authorization"] = "Bearer " .. token
    end

    if ctx.request_id % 10 == 9 then
        headers["Content-Type"] = "application/json"
        return {
            method = "POST",
            url = base .. "/orders",
            headers = headers,
            body = string.format('{"user":%d,"item":%d}', user, item),
        }
    end

    return { method = "GET", url = base .. "/items/" .. item, headers = headers }
end

-- Optional: called with the result of every request.
function on_response(result)
    -- Names of response headers are in lower case.
    local new = result.headers and result.headers["x-session-token"]
    if new then
        token = new
    end
end
```

Check it with a few requests on one core:

```sh
netanvil-cli test --url http://127.0.0.1:8000 --plugin shop.lua --cores 1 --rps 5 --duration 2s --error-threshold 0
```

The web server shows requests for `/items/0`, `/items/1` and so on, and a
`POST` to `/orders` as the tenth. The result ends with `PASSED`. Then run the real
test, against your own server (Python's cannot keep up with it):

```sh
netanvil-cli test --url http://your-server:8080 --plugin shop.lua --rps 500 --duration 30s
```

Three mistakes that are easy to make:

1. **`require`, `io`, `os.getenv`.** Scripts reach
   [nothing outside of themselves](#limits-and-access):
   `attempt to call global 'require' (a nil value)`, or for `os.getenv`, since
   `os` has a few functions, `attempt to call field 'getenv' (a nil value)`.
   At the top of a script this stops the test from starting; in `generate` it
   fails every request. Build JSON with `string.format`, and put data into the
   script.
2. **The wrong shape.** `body` has to be a string, not a table
   (`'body' must be a string`), and a misspelled field, such as `header`, is an
   error too (`unknown field 'header'`).
3. **A URL without its server.** `url` has to be there (`missing 'url'`) and be
   complete: `base .. "/items"`, not `"/items"`
   (`'url' has to begin with http:// or https://`). What `generate` cannot
   produce is [counted and logged](#errors), not sent.

To run it on [agents](#distributed-mode), use `leader` with the same options. The
script only has to exist where the leader runs, but the URL has to be reachable
from the agents. To try it on one machine, make certificates for it, unless you have
done that before. In a cluster, [the machines need others](../README.md):

```sh
netanvil-cli certs init
```

Start an agent in another terminal:

```sh
netanvil-cli agent --listen 127.0.0.1:9090
```

```sh
netanvil-cli leader --workers 127.0.0.1:9090 --url http://127.0.0.1:8000 --plugin shop.lua --rps 5 --duration 2s --error-threshold 0
```

Every core of every agent has its own `token`, and numbers its requests from 0,
so the same users appear on every agent.

### In WASM, written in Rust

A WASM plugin is more work: it exchanges bytes with the host through its
[binary interface](#wasm-plugin-1), and has to be compiled. Take it if you need
Rust crates, or more speed. Once:

```sh
rustup target add wasm32-wasip1
```

Then create a library:

```sh
cargo new --lib shop-plugin
cd shop-plugin
```

Replace `Cargo.toml` with

```toml examples/wasm-plugin/Cargo.toml
[package]
name = "shop-plugin"
version = "0.1.0"
edition = "2021"
publish = false

# Keeps the crate out of any workspace around it.
[workspace]

[lib]
crate-type = ["cdylib"]

[dependencies]
serde = { version = "1", features = ["derive"] }
postcard = { version = "1", default-features = false, features = ["alloc"] }

[profile.release]
opt-level = "s"
lto = true
```

and `src/lib.rs` with

```rust examples/wasm-plugin/src/lib.rs
//! A first WASM plugin: the users of a small shop.
//!
//! Nine requests in ten look at an item, the tenth orders one. If the server
//! hands out a session token, all further requests carry it.

use std::cell::RefCell;

use serde::Serialize;

/// The request to send. The host reads the fields in this order, as postcard
/// stores no names.
#[derive(Serialize)]
struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

/// What `on_response` reads of the data that follows the 40 fixed bytes of a
/// response: the error and the headers. The body comes after them.
type ErrorAndHeaders = (Option<String>, Vec<(String, String)>);

/// Everything the plugin keeps between calls.
struct Plugin {
    /// The host writes the arguments of a call here.
    input: Vec<u8>,
    /// The host reads the request from here.
    output: Vec<u8>,
    base: String,
    token: Option<String>,
}

thread_local! {
    // A module runs on a single thread, so there is one of these per instance.
    static PLUGIN: RefCell<Plugin> = RefCell::new(Plugin {
        // Never resized, so that its address stays the same.
        input: vec![0; 65536],
        output: Vec::new(),
        base: String::new(),
        token: None,
    });
}

#[no_mangle]
pub extern "C" fn get_input_buf_ptr() -> *mut u8 {
    PLUGIN.with_borrow_mut(|plugin| plugin.input.as_mut_ptr())
}

#[no_mangle]
pub extern "C" fn get_output_buf_ptr() -> *const u8 {
    PLUGIN.with_borrow(|plugin| plugin.output.as_ptr())
}

/// Called once, with the values of `--url`. 0 means success.
#[no_mangle]
pub extern "C" fn init(input_len: u32) -> u32 {
    update_targets(input_len)
}

#[no_mangle]
pub extern "C" fn update_targets(input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        let input = &plugin.input[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) if !targets.is_empty() => {
                plugin.base = targets[0].trim_end_matches('/').to_string();
                0
            }
            _ => 1,
        }
    })
}

/// Called for every request. Returns the length of the encoded request.
#[no_mangle]
pub extern "C" fn generate(_input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        // The input begins with the number of the request.
        let request_id = u64::from_le_bytes(plugin.input[..8].try_into().unwrap());
        let user = request_id % 1000;
        let item = request_id % 50;

        let mut headers = vec![("X-User".to_string(), format!("user-{user}"))];
        if let Some(token) = &plugin.token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }

        let request = if request_id % 10 == 9 {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
            Request {
                method: "POST".to_string(),
                url: format!("{}/orders", plugin.base),
                headers,
                body: Some(format!(r#"{{"user":{user},"item":{item}}}"#).into_bytes()),
            }
        } else {
            Request {
                method: "GET".to_string(),
                url: format!("{}/items/{item}", plugin.base),
                headers,
                body: None,
            }
        };

        plugin.output = postcard::to_allocvec(&request).expect("a request can be encoded");
        plugin.output.len() as u32
    })
}

/// Optional: what `on_response` wants to see. 1 = headers, 2 = body.
#[no_mangle]
pub extern "C" fn response_config() -> u32 {
    1
}

/// Optional: called with the result of every request.
#[no_mangle]
pub extern "C" fn on_response(input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        let input = &plugin.input[..input_len as usize];
        // Bit 1 of byte 10 says that headers, body or an error follow.
        if input[10] & 2 == 0 {
            return 0;
        }
        let Ok((_, headers)) = postcard::from_bytes::<ErrorAndHeaders>(&input[40..]) else {
            return 1;
        };
        for (name, value) in headers {
            // Names of response headers are in lower case.
            if name == "x-session-token" {
                plugin.token = Some(value);
            }
        }
        0
    })
}
```

Build it, check it with the web server from above, and then run it against your
own server:

```sh
cargo build --release --target wasm32-wasip1
netanvil-cli test --url http://127.0.0.1:8000 --plugin target/wasm32-wasip1/release/shop_plugin.wasm --cores 1 --rps 5 --duration 2s --error-threshold 0
netanvil-cli test --url http://your-server:8080 --plugin target/wasm32-wasip1/release/shop_plugin.wasm --rps 500 --duration 30s
```

The requests of the check are the same as with Lua, and so is the result.

Three mistakes that are easy to make:

1. **No module, or an incomplete one.** Without `crate-type = ["cdylib"]` there is
   no `.wasm` file (its name has `_` for `-`). A function without `#[no_mangle]`
   is not exported: `missing generate: failed to find function export`.
2. **Panics.** An `unwrap` that fails shows as
   ``wasm trap: wasm `unreachable` instruction executed``, without the message:
   output of a module is discarded. The module is then loaded again, so it has
   forgotten its token and everything else.
3. **Fields in another order.** [postcard](https://docs.rs/postcard) stores no
   names. With `url` before `method` in `Request`, every request fails with
   `invalid HTTP method 'http://...'`.

On agents it runs like the Lua script: give `leader` the `.wasm` file.

---

## Plugin Types at a Glance

| Capability                      | Hybrid       | Lua           | Rhai          | WASM           | JavaScript    | Python        |
|---------------------------------|--------------|---------------|---------------|----------------|---------------|---------------|
| Protocol support                | HTTP only    | All           | All           | All            | All           | All           |
| Conditional logic per request   | No           | Yes           | Yes           | Yes            | Yes           | Yes           |
| Stateful across requests        | Counter only | Yes (globals) | Yes (globals) | Yes (globals)  | Yes (globals) | Yes (globals) |
| Dynamic HTTP method per request | No           | Yes           | Yes           | Yes            | Yes           | Yes           |
| Dynamic headers per request     | No           | Yes           | Yes           | Yes            | Yes           | Yes           |
| Session simulation              | No           | Yes           | Yes           | Yes            | Yes           | Yes           |
| Language                        | Lua (config) | Lua 5.1 or [5.4](#lua-54) | Rhai | Rust, C -> WASM | JavaScript    | Python 3.12 or later |
| Runs as                         | Native code  | Machine code (LuaJIT) | Interpreted | Machine code | Machine code | Interpreted   |
| Confined to its own data        | Yes          | Yes           | Yes           | Yes            | Yes           | No            |
| Time and memory limits hold for malicious plugins | Memory only | Memory only | Yes, see below | Yes | No | No |
| Debugging                       | Easy         | `print` to the log | `print` to the log | Limited | Limited | `print` and exceptions to the log |
| Availability                    | Always       | Always        | Always        | Always         | `--features v8` | `--features python` |

## Limits and Access

Whoever can submit a test with a plugin chooses what it does, so all runtimes but
Python confine plugins. What is guaranteed depends on the runtime:

- **WASM**: a plugin reaches nothing outside of its instance, and all limits
  hold.
- **Lua and hybrid**: a plugin reaches nothing outside of its instance, and the
  memory limit holds. The time limit stops every endless loop and all library
  functions, but not a script that was built to evade it: a single table
  operation can take many seconds then, and occupies its core until it is done.
- **Rhai**: a plugin reaches nothing outside of its instance, and both limits
  hold. They are checked between the operations of a script, so a single
  operation can exceed the memory limit for a moment.
- **JavaScript**: see [below](#javascript).
- **Python**: a plugin can do whatever the process can, see [below](#python).

If a plugin does not stop, the test still ends and its result is kept. All requests
that these threads did not report count as abandoned. The result has an `error`
with the number of threads, so the test has not passed, and `test` and `leader` end
with exit code 1. An agent then refuses new tests until those
threads have ended, and says so in `/info` and `/status`; if they do not end, it
has to be restarted.

Every core runs its own instance of the plugin, with these limits:

| Limit | Default | Allowed | CLI option | In the test configuration |
|-------|---------|---------|------------|---------------------------|
| Loading: running the script, `init`, `response_config`, `configure` | 10 s | up to 60 s | `--plugin-load-timeout` | `plugin.limits.load_timeout` |
| One call of `generate`, `on_response` or `update_targets` (not for hybrid plugins, where there are none) | 1 s | up to 10 s | `--plugin-call-timeout` | `plugin.limits.call_timeout` |
| Memory of the instance | 128 MiB | 16 to 2048 MiB | `--plugin-memory` | `plugin.limits.memory_mb` |

The operator of an agent can lower what tests may ask for with
`--max-plugin-load-timeout` (default 30 s), `--max-plugin-call-timeout` (5 s) and
`--max-plugin-memory`. By default, the plugins on all cores together can use half
of the machine's memory. An agent refuses tests that ask for more.

The memory limit counts what the plugin asks for. The process needs more than that
for each instance, because memory is handed out in larger pieces: about a third more
with Lua, and up to half more with a limit of 16 MiB. Allow for that when planning
the memory of a machine: a limit of 256 MiB on eight cores can take 2.7 GiB.

A single request can be at most an eighth as large as the memory limit.

All but hybrid plugins are loaded twice: once to check them, and then on every core.
The cores have 30 seconds for that, even if the limit is higher. Agents have 30 seconds
for both together.

A plugin that exceeds a limit while it is loading fails the start of the test.
Later, the call is stopped and counts as a [generator error](#errors). What
happens to the plugin's own state depends on the runtime:

- **Lua**, **Rhai**, **JavaScript** and **Python** keep it, and the next call goes on
  with whatever the stopped one left behind. JavaScript that has run out of memory is
  loaded again with the current targets, and so is a Rhai or Python script that ran
  out of memory because its variables fill more than half of it.
- **WASM** modules are always loaded again with the current targets, also after
  a trap such as a Rust panic.

If loading again fails, all further calls fail.

All the responses that are delivered between two requests share the time limit of
one call. A failure in `on_response` or `update_targets` is reported in place of
the next request.

These limits do not cover the compilation of a WASM module. Instead, modules that
would take more than a few seconds to compile are refused: those of many
megabytes, with tens of thousands of functions, or with single functions that
combine very many loops, branches and variables. A process compiles one module at
a time.

Plugins in all languages but Python cannot reach anything outside of their instance:

| Runtime | Available | Not available |
|---------|-----------|---------------|
| Lua, hybrid | `string`, `table`, `math`, `bit`, `coroutine`, `os.time`, `os.clock`, `os.date`, `os.difftime`, `print` (to the log, up to 1000 lines) | `io`, the rest of `os`, `require` and `package`, `load`, `loadstring`, `loadfile`, `dofile`, `string.dump`, bytecode, `debug`, `ffi`, `jit`, `getfenv`, `setfenv`, `newproxy` |
| Lua 5.4 | As above, without `bit`, and with `utf8`, `string.pack` and `table.move` | As above; also `coroutine.close` and the metamethod `__gc` |
| Rhai | The language and its standard functions, `print` (to the log, up to 1000 lines) | `import`, `eval`, `sleep`, `curry`, closures that capture variables |
| WASM | WASI clocks and random numbers; empty arguments and environment; output is discarded | Files, sockets, waiting, threads, all imports that are not from WASI |
| JavaScript | The language itself | Files, network, timers, modules, `WebAssembly`, `SharedArrayBuffer`, `Atomics`, resizable `ArrayBuffer`s |
| Python | The language, its standard library and installed modules; files, network, programs, environment; `print` (to the log, up to 1000 lines) | Threads, `fork`, standard input, extension modules that do not support more than one interpreter |

A plugin's requests can go to any address, not only to the configured targets.

### JavaScript

**JavaScript is not safe for scripts from people you do not trust.** V8 does not
interrupt all of its built-in functions, and it ends the whole process when a
single operation needs more memory than it supports. The limits catch mistakes
but not attacks. An agent therefore refuses JavaScript plugins unless it is
started with `--allow-js-plugins`.

### Python

**A Python plugin can do everything that the user can who runs `netanvil-cli`**: read
and write files, use the network, start programs. Nothing confines it, and the limits
catch mistakes, not attacks. What keeps strangers out is who may bring one:

- Builds have no Python, unless they were made with `--features python`.
- An agent only obeys leaders, which it knows by their certificates, and a leader
  daemon only takes plugins from an `operator`.

So on agents with Python, every `operator` and everybody with a copy of a leader's key
has, in effect, a shell of the user that runs the agent. Give that user no more rights
than it needs. There is no option that turns Python off in such a build: for agents
that should not have it, use one without the feature.

The limits work like this:

- The time limit raises an exception in the script, as soon as Python gets to its next
  instruction. It is not an `Exception`, so `except Exception` does not catch it. A
  single function written in C is not interrupted: `time.sleep(60)`, a regular
  expression that tries too many combinations or a sum over a very large `range` holds
  up its core until it is done. The call counts as one that took too long then, and if
  it does not end in time, the same happens as for [other plugins](#limits-and-access)
  that do not stop.
- The memory limit applies to everything that Python allocates, and a script that
  exceeds it gets a `MemoryError`. Extension modules with an allocator of their own are
  not counted.

## Multi-Protocol Plugins

Plugins are not limited to HTTP. All but hybrid plugins can generate requests for
any supported protocol. The protocol is determined by the `--url` scheme, and the
plugin's `generate()` function must return a table (or struct) matching that
protocol.

### Protocol Detection

The URL scheme tells netanvil-rs which protocol executor to use and which return
table shape to expect from the plugin:

| URL scheme            | Protocol | Plugin return shape                                |
|-----------------------|----------|----------------------------------------------------|
| `http://`, `https://` | HTTP     | `{method, url, headers, body}`                     |
| `dns://`              | DNS      | `{query_name, query_type, recursion, dnssec, target}` |
| `tcp://`              | TCP      | `{payload, target}`                                |
| `udp://`              | UDP      | `{payload, target}`                                |
| `redis://`            | Redis    | `{command, args, target}`                          |

The same plugin script can only target one protocol per test run. A Lua plugin
that returns DNS tables will not work if `--url` is `http://...`.

### Return Table Shapes

**HTTP:**
```lua fragment
return {
    method = "GET",                     -- HTTP method (default: "GET")
    url = "http://example.com/path",    -- full URL (required)
    headers = { ["Key"] = "Value" },    -- names and values (optional)
    body = nil,                         -- string or nil (optional)
}
```

`headers` can be written in two ways, in all the languages:

- A map from names to values: `{ ["X-User"] = "1" }` in Lua, `#{ "X-User": "1" }`
  in Rhai, `{ "X-User": "1" }` in JavaScript and Python. The headers are sent sorted by
  name.
- A list of pairs, `{ { "X-User", "1" } }`, or `[["X-User", "1"]]` in Rhai,
  JavaScript and Python, which keeps their order and can name a header twice. In
  Python, tuples will do as well.

Numbers are converted to strings in Lua and JavaScript; Rhai and Python need strings, so
write `"" + n` or `str(n)`. A table that mixes both forms, or has a value that is not a
string or number, is an error that names the field, as is a field that the
protocol of the run does not have.

**DNS:**
```lua fragment
return {
    query_name = "www.example.com",     -- domain to query (required)
    query_type = "A",                   -- A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY (default: --dns-query-type)
    recursion = true,                   -- set RD flag (default: from the test configuration, true)
    dnssec = false,                     -- set DO flag (default: false)
}
```

**TCP:**
```lua fragment
return {
    payload = "PING\r\n",              -- bytes to send (default: --payload)
}
```

**UDP:**
```lua fragment
return {
    payload = "PING\r\n",              -- bytes to send (default: --payload)
}
```

**Redis:**
```lua fragment
return {
    command = "SET",                   -- command name (required)
    args = {"key", "value"},           -- list of strings (optional)
}
```

Everything else, such as the framing, mode and response settings, comes from the
test configuration (`--url` and CLI flags).

So do connections. A plugin describes a request, and whether that needs a new
connection is only decided when it is sent. Options such as `--connection-policy`
and `--tcp-fast-open` therefore work the same with all plugins, and `ctx` has nothing
about them. With `--tcp-fast-open`, a request can in rare cases reach the target twice
(see `netanvil-protocols(7)`), which matters if yours change something.

### Targets

Requests of all protocols but HTTP go to the `--url` targets in turn. A plugin can
send a request elsewhere by also returning `target = "HOST:PORT"`. A host name is
looked up the first time it is used. That blocks the core, for at most the time
limit of one call; if the address is not known by then, requests to that name
fail until it is. Prefer IP addresses.

A target is always one address. If a name has several, the first IPv4 address is
used, or the first one if there is no IPv4 address. To spread load over all of
them, list the addresses as separate targets.

`init` and `update_targets` both receive the targets exactly as they were
configured, for example `udp://localhost:9000`.

HTTP plugins always return the full `url`.

### New targets while a test runs

`PUT /targets` is answered with 409 and the reason if the plugin cannot notice it. The
answer 200 is no promise that the requests change, as nobody can tell that from a
script in advance:

- a plugin that mentions `update_targets` gets the new targets. What it does with them
  is up to the plugin. If the function fails, that counts as a
  [generator error](#errors). If there is no global function of that name when they
  arrive, for example because it is `local` or only in a comment, the log has a warning;
- a Rhai script also gets them without that function if one of its functions uses the
  variable `targets`. What was made from it before stays, and a variable of its own with
  that name hides it;
- other HTTP plugins make their URLs without the new targets, and hybrid plugins always
  do. The answer is 409;
- for the other protocols, new targets are used by the requests without a `target`. The
  answer is 409 as long as the plugin gives all requests one of its own.

### Errors

A test does not start if the plugin cannot be loaded, has no `generate`
function, or fails in `init`.

A field that is missing takes the default given above. If `generate` fails, omits
a required field, or returns a field of the wrong type, nothing is sent for that
slot of the schedule. It is counted as a *generator error*, apart from the
requests and errors of the target: "Not generated" in the results,
`generator_errors` in the JSON output and the metrics API, and
`netanvil_generator_errors_total` in Prometheus. The reason is logged, at a
decreasing rate if it keeps happening. There is no fallback request.

What this means for the outcome of `test` and `leader`:

| What happens | Exit code |
|--------------|-----------|
| The plugin cannot be loaded, exceeds a limit while it is loading, or is refused by an agent | 2 |
| `generate` fails every time | 1, as there is nothing to judge |
| `generate` fails or exceeds a limit sometimes | 0. These requests count as failed for `--require`, so `--require 'error-rate < 1'` or `--require 'generator-errors <= 0'` makes it 3 |
| The plugin does not stop | 1 |

### Protocol Support by Plugin Type

| Plugin type | HTTP | DNS | TCP | UDP | Redis |
|-------------|------|-----|-----|-----|-------|
| Hybrid      | Yes  | No  | No  | No  | No    |
| Lua         | Yes  | Yes | Yes | Yes | Yes   |
| Rhai        | Yes  | Yes | Yes | Yes | Yes   |
| WASM        | Yes  | Yes | Yes | Yes | Yes   |
| JavaScript  | Yes  | Yes | Yes | Yes | Yes   |
| Python      | Yes  | Yes | Yes | Yes | Yes   |

Hybrid plugins remain HTTP-only because they produce a declarative
`GeneratorConfig` with HTTP-specific fields (method, URL patterns, headers). The
other plugin types share one conversion per protocol (the `PluginSpec` trait), so
they all accept the same fields.

### Distributed Mode

All types of plugins run on agents too, with the protocols in the table above. The
leader sends the plugin along with the test, so the file only has to exist where the
leader is started. `leader` has the same options for plugins as `test`:

```bash
netanvil-cli leader --workers agent1:9090,agent2:9090 \
  --url http://api.example.com --plugin generator.lua \
  --rps 20000 --duration 60s
```

An agent takes no plugins if it finds a private key beside its own, such as that of a leader:
let it run as a user of its own, see *AN AGENT BESIDE A LEADER* in netanvil-cli-certs(1).

A plugin is a program that all agents run, so a leader daemon only takes it from an
`operator`, see netanvil-cli-users(1).

In a test for a leader daemon (`POST /tests`), `source` is the file in Base64, and
`plugin_type` is `Hybrid`, `Lua`, `Rhai`, `Wasm`, `Js` or `Python`:

```json TestConfig
{
  "targets": ["http://api.example.com"],
  "duration": "60s",
  "rate": { "type": "Static", "rps": 20000 },
  "plugin": {
    "plugin_type": "Rhai",
    "source": "Zm4gZ2VuZXJhdGUoY3R4KSB7ICN7IHVybDogdGFyZ2V0c1swXSB9IH0=",
    "limits": { "call_timeout": "500ms" }
  }
}
```

A plugin that works in a local test can still be refused by an agent, or behave
differently there:

|                         | Local test | Agent |
|-------------------------|------------|-------|
| JavaScript              | Needs a build with `--features v8` | Also needs `--allow-js-plugins` |
| Python                  | Needs a build with `--features python` | The same. Version and modules are those of the agent |
| Version of Lua          | That of the build | That of the agent's build |
| `--plugin-load-timeout` | Up to 60 s | Up to 30 s, or `--max-plugin-load-timeout` |
| `--plugin-call-timeout` | Up to 10 s | Up to 5 s, or `--max-plugin-call-timeout` |
| `--plugin-memory`       | Up to 2048 MiB | Up to a share of the memory, or `--max-plugin-memory` |
| Time to load the plugin [twice](#limits-and-access) | 30 s for the second time | 30 s for both |
| `update_targets`        | Called after `PUT /targets` | The same if the test was started at the agent itself. The targets of a leader's test cannot be changed while it runs |

If an agent refuses the plugin, the test does not start on the others either, and the
leader shows which agent it was and why.

Every core of every agent has its own instance of the plugin, and these know nothing of
each other. What to consider when writing one:

- **State** is not shared. Variables, counters and pools exist once for each instance.
  On two agents with four cores each, eight instances begin with the first user of a
  pool. An instance only counts its own requests and only gets the responses to
  those. If requests should change at the same time everywhere, use the time instead
  of a counter, for example `os.time()`. The clocks of the agents have to agree then.
- **IDs** repeat. `ctx.request_id` and `ctx.core_id` start at 0 on every agent, and so
  do `{request_id}`, `{core_id}` and `{seq}` of hybrid plugins. Nothing tells a plugin
  which agent it runs on. Where IDs have to be unique in the whole test, add a random
  number:

  ```lua
  local instance = string.format("%08x", math.random(0, 2^32 - 1))

  function generate(ctx)
      return {
          url = "http://api.example.com/",
          headers = {{"X-Request-ID", instance .. "-" .. ctx.request_id}},
      }
  end
  ```

- **Random numbers** differ between all instances in Lua, JavaScript, Python and WASM. In
  hybrid plugins, `configure` runs once for each agent, so a random number in a
  pattern differs between agents but not between their cores. A script that calls
  `math.randomseed` with a fixed value or `ctx.core_id` sends the same requests from
  all agents. Rhai has no random numbers, so the agents send the same there.
- **Files** can only be read by Python plugins, and those of an agent are on its own
  machine. Data such as a pool of users has to be in the script, which is all that the
  leader sends.
- **Names** of targets are looked up by every agent itself, and `localhost` is its own
  machine.

What a plugin prints, and why it failed to generate a request, is in the log of the
agent. The leader only shows the number of generator errors.

---

## Hybrid Plugin (HTTP Only)

The hybrid plugin is the **fastest** option but is **HTTP-only**. A Lua script
runs **once** at setup to produce a declarative `GeneratorConfig`. The hot path
then executes in pure native Rust — no scripting engine is invoked per request.
For other protocols, use another type of plugin.

### What It Can Do

- Define weighted URL patterns with placeholders (`{seq}`, `{core_id}`, `{request_id}`)
- Set a fixed HTTP method for all requests
- Set static headers applied to every request
- Define a body template with the same placeholders

### What It Cannot Do

- **No conditional logic**: every request follows the same pattern. You cannot
  say "if request_id is even, use endpoint A; otherwise use endpoint B."
- **No dynamic headers**: headers are fixed at setup. You cannot rotate
  authentication tokens or vary `Content-Type` per request.
- **No dynamic method**: all requests use the same HTTP method.
- **No stateful sequences**: you cannot implement login-then-browse flows or
  build request bodies that depend on the previous request's data.
- **No external data**: you cannot read from CSV files, user pools, or databases.
- **Limited placeholders**: only `{seq}`, `{core_id}`, and `{request_id}` are
  available. No randomness, no timestamps, no computed values.

### Example: Weighted API Endpoints

```lua
-- hybrid_config.lua
-- Called ONCE at startup. Returns a static configuration.
function configure()
    return {
        method = "POST",
        url_patterns = {
            { pattern = "http://api.example.com/users/{request_id}", weight = 3.0 },
            { pattern = "http://api.example.com/items/{seq}",        weight = 1.0 },
        },
        headers = {
            {"Content-Type", "application/json"},
            {"Authorization", "Bearer static-test-token"},
        },
        body_template = '{"id":{request_id},"seq":{seq},"core":{core_id}}',
    }
end
```

```bash
netanvil-cli test --url http://api.example.com \
  --plugin hybrid_config.lua --plugin-type hybrid \
  --rps 50000 --duration 60s --cores 4
```

This generates requests like:
```
POST /users/42           {"id":42,"seq":0,"core":0}
POST /users/43           {"id":43,"seq":1,"core":0}
POST /items/2            {"id":44,"seq":2,"core":0}    <- one in four
POST /users/45           {"id":45,"seq":3,"core":0}
```

Weights are relative and can be any positive numbers. The patterns alternate in a
fixed order that keeps to the proportions at all times. 75% of requests hit
`/users`, 25% hit `/items`. All use POST with the same
headers. The body varies only through placeholder expansion.

### Where Hybrid Falls Short

Suppose you need to:
1. Rotate through 10,000 user IDs from a pool
2. Use GET for reads and POST for writes (80/20 split)
3. Include a per-request HMAC signature header

Hybrid cannot do any of these. You need Lua or WASM.

---

## Lua Plugin (LuaJIT)

The Lua plugin runs a `generate(ctx)` function **on every request**. It can
maintain arbitrary state and implement complex request generation logic.
The language is Lua 5.1 with the extensions of LuaJIT, such as the `bit` library.

LuaJIT compiles the parts of a script that run often to machine code. That makes
Lua a choice for more than putting strings together: a script can compute hashes,
checksums or random distributions for every request. The time limit applies to
compiled code as well, on agents as in local tests:

| Generator | LuaJIT | The same, interpreted |
|-----------|--------|-----------------------|
| Counter in the URL                               | 1.0 us | 1.1 us  |
| `api_load_test.lua`: URL, JSON body, three headers | 2.5 us | 2.7 us  |
| `session_generator.lua`: login, browse, buy      | 4.3 us | 5.4 us  |
| Strings: `format`, `gsub`, `concat` in a loop    | 3.2 us | 4.5 us  |
| SHA-256 of 256 bytes, written in Lua             | 4.3 us | 57 us   |
| Loop with 100,000 iterations                     | 54 us  | 1029 us |

The times are for one request, including its conversion for the executor. They
are the best of several runs on a shared virtual machine; busy runs took up to
twice as long.

Because of the limits, two things are slower than in LuaJIT itself:

- **Pattern functions on long strings.** The native `find`, `match`, `gmatch` and
  `gsub` cannot be interrupted. They are used where they are quick: for strings of up
  to 100,000 bytes, or 2,000 bytes if the pattern has one repetition (`*`, `+`,
  `-`, `?`, `%b`), and fewer with more of them. Beyond that, and for `gsub` with a
  function or a table with a metatable, slower replacements take over. `gsub` takes
  4 to 7 times as long then. Fill in a large template with several calls for its
  parts, or split it once and use `table.concat`.
- **Tables that a loop creates and drops again.** LuaJIT can often do without
  creating them, but would not survive running out of memory then, so this is
  switched off. Each such table costs about 0.15 us. Only scripts that create very
  many for each request notice: a loop that adds up 100 vectors with a new table for
  each sum takes about 16 us instead of 1.5 us. Reuse tables, or use local variables.

A script that exceeds the memory limit gets an error, which it can catch. The
garbage collector and the compiler of LuaJIT may exceed the limit for a moment,
because they do not cope with errors: by at most about a sixth of the limit and
the size of one compiled trace. The compiled code itself does not count. It is at most
512 KiB for each instance.

LuaJIT has to be built with the options and the additional code in
`third_party/luajit-src`. With MSVC that is not possible, and the build says so;
Lua 5.4 can be used there.

### What It Can Do (Beyond Hybrid)

- **Conditional logic**: vary method, URL, headers, and body based on request
  context, internal state, or randomness
- **Stateful sequences**: implement multi-step flows (login, browse, checkout)
- **Dynamic headers**: rotate auth tokens, compute signatures, add timestamps
- **External data at init**: load user pools, URL lists, or test data from
  tables defined in the script
- **String manipulation**: format, concatenate, pattern-match on URLs and bodies
- **Math/randomness**: Lua's `math.random()` for probabilistic workloads. Every
  core starts with a different random seed. A script that calls
  `math.randomseed` itself, for repeatable runs, should include `ctx.core_id`;
  otherwise all cores send the same requests. With several agents, they still do on
  [every agent](#distributed-mode)

### Limitations

- **No filesystem or network access**: see [Limits and Access](#limits-and-access)
- **No true parallelism**: each core gets its own Lua VM; they don't share state
- **More overhead per request than hybrid and WASM**: see [Performance](#performance)

### Lua 5.4

A build can contain Lua 5.4 in place of LuaJIT, for scripts that need its integers,
bitwise operators or `utf8` library:

```bash
cargo build --release --no-default-features --features lua54
```

`lua` and `hybrid` plugins then run in Lua 5.4, with the same functions, limits and
restrictions. A program cannot contain both, because they define the same C
functions, and all agents of a test should be built alike. Lua 5.4 only
interprets: typical generators take 1 to 3.5 times as long as in LuaJIT, and the loop
above 19 times. Scripts written for LuaJIT may need changes, because there is no
`bit` library, no `unpack` (it is `table.unpack`), and `/` always yields a float:
`"/item/" .. 4 / 2` is `/item/2.0`. The integer division is `//`.

### Example: Session Simulation with User Pool

This example demonstrates capabilities that are **impossible** with the hybrid
plugin: rotating user IDs, conditional HTTP methods, dynamic auth headers, and
multi-step session flows.

```lua crates/netanvil-plugin/examples/scripts/session_generator.lua
-- Session simulation generator for netanvil-rs.
--
-- Demonstrates capabilities IMPOSSIBLE with the hybrid plugin:
-- - Mixed HTTP methods (GET/POST) based on conditional logic
-- - Per-user Authorization headers rotating through a user pool
-- - Multi-step session flows (login -> browse -> purchase)
-- - Dynamic URL paths computed from internal state
--
-- Usage:
--   netanvil-cli test --url http://api.example.com --plugin session_generator.lua

local targets = {}
local counter = 0

-- State that persists across calls (per-core, not shared between cores)
local user_pool = {}

function init(target_list)
    targets = target_list
    counter = 0

    -- Build a pool of 10,000 test users
    for i = 1, 10000 do
        user_pool[i] = {
            id = i,
            name = "user-" .. i,
            token = "tok-" .. string.format("%08x", i * 31337),
        }
    end
end

function generate(ctx)
    counter = counter + 1

    -- Rotate through users (each core has its own pool index)
    local user_idx = ((counter - 1) % #user_pool) + 1
    local user = user_pool[user_idx]

    -- 3-step session: login (10%) -> browse (70%) -> purchase (20%)
    -- This is IMPOSSIBLE in hybrid mode: it requires conditional logic.
    local roll = counter % 10
    local method, path, body

    if roll == 0 then
        -- Step 1: Login (POST)
        method = "POST"
        path = "/api/v1/auth/login"
        body = string.format(
            '{"username":"%s","password":"test-pass-%d"}',
            user.name, user.id
        )
    elseif roll <= 7 then
        -- Step 2: Browse products (GET) -- no body
        local product_id = (counter * 7 + user.id) % 50000
        method = "GET"
        path = "/api/v1/products/" .. product_id
        body = nil
    else
        -- Step 3: Purchase (POST)
        local product_id = (counter * 13 + user.id) % 50000
        method = "POST"
        path = "/api/v1/orders"
        body = string.format(
            '{"user_id":%d,"product_id":%d,"quantity":%d}',
            user.id, product_id, (counter % 5) + 1
        )
    end

    local base_url = targets[((counter - 1) % #targets) + 1]

    return {
        method = method,
        url = base_url .. path,
        headers = {
            {"Content-Type", "application/json"},
            -- Dynamic per-user auth header: IMPOSSIBLE in hybrid.
            {"Authorization", "Bearer " .. user.token},
            {"X-Request-ID", tostring(ctx.request_id)},
            {"X-Session-Step", tostring(roll)},
        },
        body = body
    }
end

function update_targets(new_targets)
    targets = new_targets
end
```

```bash
netanvil-cli test --url http://api.example.com \
  --plugin session_generator.lua \
  --rps 40000 --duration 120s --cores 4
```

**Key things hybrid cannot do here:**
- Mixed HTTP methods (GET/POST) based on logic
- Per-user `Authorization` header rotating through 10,000 tokens
- Conditional URL paths (`/auth/login` vs `/products/N` vs `/orders`)
- Computed body content that depends on internal state
- Session step tracking

### Example: DNS Subdomain Enumeration

Lua plugins work with non-HTTP protocols too. This example generates DNS queries
across a set of subdomains with weighted query type distribution — useful for
testing DNS server performance under varied query patterns.

```lua crates/netanvil-plugin/examples/scripts/dns_enumeration.lua
-- dns_enumeration.lua: DNS subdomain enumeration load test
--
-- Generates DNS queries across a configurable set of subdomains and query
-- types. Useful for testing DNS server performance under varied query
-- patterns — authoritative servers, resolvers, or caching layers.
--
-- The plugin cycles through subdomain prefixes and query types, producing
-- a realistic mix of A, AAAA, MX, and TXT lookups across the domain space.
--
-- Usage:
--   netanvil-cli test --url dns://8.8.8.8:53 --plugin dns_enumeration.lua

local counter = 0

-- Subdomain prefixes to cycle through. Edit for your test scenario.
local subdomains = {
    "www", "api", "cdn", "mail", "smtp", "imap", "ns1", "ns2",
    "staging", "dev", "beta", "auth", "login", "dashboard",
    "static", "assets", "media", "img", "video", "docs",
    "status", "metrics", "grafana", "kibana", "elastic",
    "db", "redis", "cache", "queue", "worker",
}

-- Base domains to query against.
local domains = {
    "example.com",
    "example.org",
    "example.net",
}

-- Query type distribution: realistic mix weighted toward A records.
local query_types = {
    { type = "A",     weight = 50 },
    { type = "AAAA",  weight = 20 },
    { type = "MX",    weight = 10 },
    { type = "TXT",   weight = 10 },
    { type = "CNAME", weight = 5 },
    { type = "NS",    weight = 5 },
}

-- Precompute cumulative weights
local total_weight = 0
local cumulative = {}
for i, qt in ipairs(query_types) do
    total_weight = total_weight + qt.weight
    cumulative[i] = total_weight
end

function init(_target_list)
    counter = 0
end

function generate(ctx)
    counter = counter + 1

    -- Select subdomain and domain via round-robin
    local sub = subdomains[((counter - 1) % #subdomains) + 1]
    local domain = domains[((counter - 1) % #domains) + 1]
    local fqdn = sub .. "." .. domain

    -- Weighted query type selection
    local roll = (counter % total_weight) + 1
    local qtype = query_types[1].type
    for i, cw in ipairs(cumulative) do
        if roll <= cw then
            qtype = query_types[i].type
            break
        end
    end

    return {
        query_name = fqdn,
        query_type = qtype,
        recursion = true,
        dnssec = false,
    }
end
```

```bash
netanvil-cli test --url dns://8.8.8.8:53 \
  --plugin dns_enumeration.lua \
  --rps 20000 --duration 60s --cores 4
```

The plugin returns DNS-shaped tables instead of HTTP-shaped ones. The `--url
dns://...` scheme tells netanvil-rs to use the DNS executor, and the plugin's
return table is interpreted as `{query_name, query_type, recursion, dnssec}`.

---

## Rhai Plugin

[Rhai](https://rhai.rs/book/) is a scripting language with a syntax like that of
Rust. The functions are the same as in Lua. `targets` (the URLs) and `counter`
(0 at first) exist from the start:

```rhai
let paths = ["/users", "/items"];

fn generate(ctx) {
    let url = targets[counter % targets.len()] + paths[counter % paths.len()];
    counter += 1;
    #{ method: "GET", url: url, headers: [["X-Request-ID", "" + ctx.request_id]] }
}
```

- Variables that are declared outside of functions keep their values between calls.
  `generate`, `on_response` and the other functions that are called from outside can
  use and change them. Functions that those call cannot, and need arguments.
- Closures cannot capture variables.
- Rhai interprets its scripts and is by far the slowest runtime for computations:
  the loop in the [comparison above](#lua-plugin-luajit) takes 15 ms.
- A string can be as long as 1/64 of the memory limit (2 MiB by default). Arrays,
  maps and blobs can have 10,000 elements, including those of nested ones, so
  binary payloads are limited to 10,000 bytes. A script can be 1 MiB long.
- `on_response` gets the body as a string. Bytes that are not UTF-8 are replaced by
  U+FFFD. `response_config` can ask for a blob of the bytes instead, with
  `body: "bytes"`. For DNS that is the only choice.

---

## WASM Plugin

The WASM plugin loads a compiled WebAssembly module and calls its `generate()`
function on every request. [Write Your First Plugin](#in-wasm-written-in-rust)
shows how to write one in Rust. Other languages work if they produce a core
module with the [exports and the binary layout](#wasm-plugin-1), that imports
nothing but WASI and needs no start-up call:

- **Rust** is what the examples and tests use, built for `wasm32-wasip1`.
- **C** works when built without the standard library
  (`clang --target=wasm32 -nostdlib -Wl,--no-entry`); this has been tried once
  by hand, and is not tested.
- **Go** does not work: its modules have to be started with `_initialize`, which
  the host does not call, and trap at once.
- Other languages have not been tried.

### When to Use It Instead of Lua

- **Rust crates** that compile to `wasm32-wasip1`: cryptography, serialization,
  compression
- **Compiled speed** without a garbage collector
- **Large data structures** in linear memory, up to `--plugin-memory`

### Limitations

- **Harder development workflow**: write code, compile to `.wasm`, then load
- **Debugging is harder**: output of the module is discarded
- **Binary size**: about 50 KB for the examples (with allocator and postcard)

### Example: Signed Requests

[`examples/wasm-plugin-hmac`](../examples/wasm-plugin-hmac) signs the body of
every request with HMAC-SHA256, using the `hmac` and `sha2` crates. Its exports
are those of the first plugin; what differs is the signing:

```rust examples/wasm-plugin-hmac/src/lib.rs part
/// The HMAC-SHA256 of the message, in hex.
fn sign(key: &[u8], message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(message);
    let tag = mac.finalize().into_bytes();
    tag.iter().map(|byte| format!("{byte:02x}")).collect()
}
```

and its use in `generate`:

```rust examples/wasm-plugin-hmac/src/lib.rs part
        let body = format!(r#"{{"order":{request_id}}}"#);
        let request = Request {
            method: "POST".to_string(),
            url: format!("{}/orders", plugin.base),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Signature".to_string(), sign(KEY, body.as_bytes())),
            ],
            body: Some(body.into_bytes()),
        };
```

```sh
cargo build --release --target wasm32-wasip1 --manifest-path examples/wasm-plugin-hmac/Cargo.toml
netanvil-cli test --url http://api.example.com --plugin examples/wasm-plugin-hmac/target/wasm32-wasip1/release/signed_requests_plugin.wasm --rps 1000 --duration 30s
```

A key in a module can be read by whoever has the module, and leaders send modules
to their agents. Use keys that are made for tests.

[`examples/wasm-plugin-response`](../examples/wasm-plugin-response) is a second
example of `on_response`.

---

## Choosing a Plugin Type

```
Is the protocol HTTP?
  |
  No --> Do you need per-request logic?
  |        |
  |        No --> Use native generator (no plugin needed)
  |        |
  |        Yes --> Do you need Rust crates or compiled speed?
  |                  |
  |                  No --> Use LUA
  |                  |
  |                  Yes --> Use WASM
  |
  Yes --> Do you need per-request logic?
            |
            No --> Use HYBRID (fastest, simplest)
            |
            Yes --> Do you need Rust crates or large data structures?
                      |
                      No --> Use LUA (easiest to write, fast enough)
                      |
                      Yes --> Use WASM (most powerful, but harder workflow)
```

### Decision Matrix

| Scenario                                         | Recommended |
|--------------------------------------------------|-------------|
| Hit 3 HTTP endpoints with static headers         | Hybrid      |
| Weighted URL distribution with body template     | Hybrid      |
| Rotate through user pool with auth tokens        | Lua         |
| Mixed GET/POST based on session state             | Lua         |
| A/B test with 80/20 traffic split                | Lua         |
| Conditional request bodies                        | Lua         |
| DNS subdomain enumeration with weighted types    | Lua         |
| TCP echo testing with varied payloads            | Lua         |
| UDP syslog message generation                     | Lua         |
| DNS zone transfer stress testing (varied types)  | Lua         |
| HMAC-signed requests                              | WASM, or Python |
| Uses the standard library of Python               | Python      |
| Bloom filter / HyperLogLog deduplication         | WASM        |
| Protocol buffer serialization                     | WASM        |
| Plugin written in Rust or C                       | WASM        |
| DNS with custom binary payload construction      | WASM        |
| TCP with protocol-specific binary framing        | WASM        |
| Checksums, hashes or statistics per request      | Lua or WASM |
| Script with the syntax and types of Rust         | Rhai        |
| Multi-phase test (warmup -> steady -> spike)     | Lua or WASM |

## Performance

Time to generate one HTTP request with a URL, two headers and a JSON body, measured
with `cargo bench -p netanvil-plugin` on a shared virtual machine. Expect other
absolute numbers elsewhere; the order is what matters.

| Plugin type  | Per request |
|--------------|-------------|
| Native Rust  | 0.3 us      |
| Hybrid       | 0.7 us      |
| WASM         | 1.2 us      |
| Lua (LuaJIT) | 2.3 us      |
| Lua 5.4      | 3 us        |
| Python       | 3 us with Python 3.14, 4 us with 3.12 |
| Rhai         | 4.8 us      |

Lua 5.4 was measured in a separate run with the same script, and JavaScript with
`cargo bench -p netanvil-plugin-v8`, where it took about 10% longer than WASM. Python
was measured with `cargo bench -p netanvil-plugin-python`. A core can therefore generate
more than 400,000 requests per second in LuaJIT.

What the plugin itself does comes on top, and there the languages differ more. Python
is fast where its library does the work, but it interprets loops: one with 500 steps
took 10 times as long as in LuaJIT. Loading takes about 20 ms for each core, more with
large modules. Benchmarks measure generation overhead only; actual protocol execution
latency varies by protocol.

## Plugin API Reference

### Hybrid Plugin (Lua)

Must define a `configure()` function returning a table:

```lua fragment
function configure()
    return {
        method = "GET",                    -- HTTP method (default: "GET")
        url_patterns = {                   -- at least one (required)
            { pattern = "http://...", weight = 1.0 },
        },
        headers = {                        -- optional
            {"Name", "Value"},
        },
        body_template = "...",             -- optional, supports {seq}, {core_id}, {request_id}
    }
end
```

### Lua Plugin

Must define a `generate(ctx)` function. The others are optional.

```lua fragment
function init(targets)         -- called once with target URLs
function generate(ctx)         -- called per request, must return spec table
function update_targets(new)   -- called when targets change mid-test
function on_response(result)   -- called with the result of each request
function response_config()     -- returns { headers = bool, body = bool or "bytes" }: what on_response needs
```

**result fields** of `on_response`: `request_id`, `status` (nil without a response),
`latency_ms` (from the start of the request, with the wait for a connection),
`bytes_sent`, `response_size` (of the body for HTTP), `error` (nil or a message),
`headers` (a table by name, with names in lower case) and `body`. The last two are
there if `response_config` asks for them; without that function, the headers are.
What they are depends on the [protocol](#responses-of-each-protocol).

**ctx fields:** `request_id` (u64), `core_id` (int), `is_sampled` (bool), `session_id` (int or nil).
The last two are not used yet: they are always `false` and `nil`.

`request_id` is unique on one machine, but [not between agents](#distributed-mode). The
cores take turns in one numbering, so on one core `ctx.request_id % N` can pick the
same target every time. Count with a variable of your own to rotate through targets.

**Return table** (shape depends on protocol detected from `--url`):

HTTP (`http://`, `https://`):
```lua fragment
{ method = "GET", url = "http://...", headers = {{"K","V"}}, body = nil }
```

DNS (`dns://`):
```lua fragment
{ query_name = "example.com", query_type = "A", recursion = true, dnssec = false }
```

TCP (`tcp://`):
```lua fragment
{ payload = "PING\r\n" }
```

UDP (`udp://`):
```lua fragment
{ payload = "PING\r\n" }
```

Redis (`redis://`):
```lua fragment
{ command = "GET", args = {"key"} }
```

All but HTTP also accept `target = "HOST:PORT"`.

### Rhai Plugin

The same functions, arguments and results as in Lua, with object maps and arrays in
place of tables. `init` is optional here too, because the script has `targets`:

```rhai
fn generate(ctx) {
    #{ method: "GET", url: `http://example.com/${ctx.request_id}`, headers: [["K", "V"]] }
}
```

### JavaScript Plugin

The same functions, arguments and results as in Lua, with objects and arrays in
place of tables:

```js
function generate(ctx) {
    return { method: "GET", url: `http://example.com/${ctx.request_id}`, headers: [["K", "V"]] };
}
```

`on_response` gets the body as a string. Bytes that are not UTF-8 are replaced by
U+FFFD. With `body: "bytes"` in `response_config` it is a `Uint8Array`. For DNS that
is the only choice. The result is the same object in each call, with other values. A
script that keeps something for later has to copy the fields it needs, not `result`.

### Python Plugin

The same functions, arguments and results as in Lua. `generate` returns a dict. The
fields of `ctx` and `result` are attributes, and those that are not there are `None`:

```python
import json
import random

instance = f"{random.getrandbits(32):08x}"
token = None


def init(targets):
    global base
    base = targets[0].rstrip("/")


def generate(ctx):
    headers = {"Content-Type": "application/json", "X-Request-ID": f"{instance}-{ctx.request_id}"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    order = {"item": random.randrange(50), "count": 1}
    return {"method": "POST", "url": f"{base}/orders", "headers": headers, "body": json.dumps(order)}


def response_config():
    return {"headers": True}


def on_response(result):
    global token
    if result.status == 200:
        token = result.headers.get("x-session-token", token)
```

- A `body` or `payload` can be a `str`, which is sent as UTF-8, or `bytes` or a
  `bytearray`. All other texts have to be `str`, and lists can be tuples.
- `on_response` gets the body as a `str`. Bytes that are not UTF-8 are replaced by
  U+FFFD. With `"body": "bytes"` in `response_config` it is `bytes`.
- An exception fails the request. The log has its type, its message and the line of the
  script.

**Building it** needs Python 3.12 or later with its headers and shared library, such as
`python3-dev` on Ubuntu 24.04:

```bash
cargo build --release --features python
```

That uses the first `python3` on the `PATH`, or the one that the environment variable
`PYO3_PYTHON` names, such as `/usr/bin/python3.13`. Wherever the program runs, so also
on agents, it needs the shared library (`libpython3.12.so.1.0`) and the standard library
of the same version. Ubuntu 22.04 and Debian 12 have older ones. If the shared library is
not where the system looks, set `LD_LIBRARY_PATH`. The standard library and installed
modules are found as by `python3` itself: next to the `python3` on the `PATH`, so also in
a virtual environment that is active, or with `PYTHONHOME` and `PYTHONPATH`.

Prefer Python 3.14 for agents that stay up for many tests. Up to 3.13, each interpreter
leaves about 3 MiB behind when it ends, and a test has one for each core and one more to
check the script: with eight cores, about 30 MiB for each test until the agent is started
again. 3.14 gives everything back.

**One interpreter per core.** Each instance has an interpreter of its own with its own
lock, so that all cores generate requests at once. This is why extension modules have to
support that. Those of the standard library do, and modules in pure Python always work.
Others say `does not support loading in subinterpreters` when they are imported, among
them numpy 2.6 and orjson 3.13, while PyYAML 6.0 works. Python's JIT does not work in such
interpreters, and builds without the global lock ("free-threaded") are not supported.

### Responses of Each Protocol

What `on_response` gets as `status` and `body`:

| Protocol | `status` | `body` |
|----------|----------|--------|
| HTTP     | The status code | The body, without transfer encoding |
| TCP      | nil | The message, without its length prefix or delimiter. With `raw` framing the bytes that came back, with a fixed size all of them, including padding, and in the modes `rr` and `crr` the response |
| UDP      | nil | The datagram, without the sequence number that `sequenced` matching puts in front. With `raw` matching, a duplicate or late reply can be taken for that of a later request |
| DNS      | The response code: 0 NOERROR, 2 SERVFAIL, 3 NXDOMAIN, 5 REFUSED | The DNS message, without the length in front of it over TCP |
| Redis    | 0 a value, 1 null, 2 an error, also one within an array | The reply as it is on the wire, such as `$5\r\nhello\r\n`, `:42\r\n` or `-ERR ...\r\n` |

- Only HTTP has `headers`.
- A body is complete, or it is nil: it is never cut. It is nil if no complete
  response came. An error that the server reports itself, such as an error of Redis
  or SERVFAIL, comes with its body.
- Use `sequenced` matching for UDP if the body has to belong to the request. That
  needs a server that returns the first 8 bytes of a datagram, as an echo server
  does.
- With `raw` framing for TCP, a reply has to be exactly as long as the payload. A
  shorter one times out and has no body. Servers with other replies need a framing.
- Two limits apply to the size of a body: that of the response, which is
  `--max-response-bytes` for TCP and 64 MiB for Redis, and that of the plugin. If a
  body is too large for the plugin, `on_response` fails:

  | Runtime    | Largest body |
  |------------|--------------|
  | Lua        | What fits into the memory limit |
  | Rhai       | As a string 1/64 of the memory limit (2 MiB by default), as a blob 10,000 bytes. Longer strings arrive, but adding to them or splitting them fails |
  | JavaScript | As a string what fits into the memory limit, as bytes 1/4 of it, together with all other `ArrayBuffer`s |
  | WASM       | The input buffer of the module, see `get_input_buf_len`, less about 60 bytes and the headers |
  | Python     | What fits into the memory limit |

- **Responses can be dropped before the plugin sees them.** They wait until the next
  request is due on that core. Up to 1024 can wait, with bodies and headers of up to
  `--plugin-memory` in all. Whatever arrives when there is no room is dropped: when
  the plugin is slower than the target, or many responses arrive at once, for
  example after a pause of the target. One response can always wait, whatever its
  size. `on_response` is not called for dropped responses, so a plugin must not count
  on seeing every one. They still count in the results, which do not say that the
  plugin missed them. A warning in the log does, on each core when it begins, and at
  the end of the test with the number; with agents, that is the log of the agent. It
  says whether a larger `--plugin-memory` would have helped.
- Bodies take memory in addition to that of the plugin. For each core, allow for

  > `--plugin-memory` + requests in flight x size of a body

  The first part is for responses that wait, the second for those that are still being
  received. 1000 requests in flight with bodies of 1 MiB take about 1 GiB. With TCP,
  HTTP/1 and Redis, there is at most one per connection. What limits this is
  `--max-in-flight`, `--max-connections`, and for TCP `--max-response-bytes`.
- Where responses never have a body, a plugin that asks for them is refused at the
  start: in the TCP modes `sink`, `source` and `bidir`, with a response size of 0 in
  `rr` and `crr`, and with `--no-response`.
- Bodies are copied for the plugin. Without `body` in `response_config` they are
  not, and cost nothing.

In Lua, the body is a string of the bytes. This is the value of a Redis string:

```lua fragment
local value = result.body:match("^%$%d+\r\n(.*)\r\n$")
```

### WASM Plugin

Must export these C-ABI functions:

```
get_input_buf_ptr() -> i32           -- pointer to input buffer (host writes here)
get_output_buf_ptr() -> i32          -- pointer to output buffer (host reads here)
init(input_len: i32) -> i32          -- initialize with postcard-encoded targets
generate(input_len: i32) -> i32      -- generate request, returns output byte length
update_targets(input_len: i32) -> i32 -- update targets with postcard-encoded list
```

These are optional:

```
get_input_buf_len() -> i32           -- size of the input buffer (default: 65536)
on_response(input_len: i32) -> i32   -- receives the result of a request
response_config() -> i32             -- what on_response needs: bit 0 = headers, bit 1 = body
```

The host never writes more than `get_input_buf_len()` bytes. If a target list
does not fit, loading or updating fails; a response that does not fit is an error
like any other failure of `on_response`.

**Binary protocol:**

- **Context** (host -> guest): 24-byte `#[repr(C)]` struct written directly to the
  input buffer. Read via pointer cast — zero deserialization.

  | Offset | Type   | Field        | Description                              |
  |--------|--------|--------------|------------------------------------------|
  | 0      | u64    | request_id   | Unique on this machine, not between agents; workers take turns |
  | 8      | u32    | core_id      | Which core is executing (0-based)        |
  | 12     | u8     | flags        | Bit 0: is_sampled, Bit 1: has_session_id |
  | 13     | [u8;3] | _pad         | Alignment padding                        |
  | 16     | u64    | session_id   | Valid only if flags bit 1 is set         |

- **Spec output** (guest -> host): `postcard`-encoded struct. The host reads
  directly from guest memory and decodes the fields of the detected protocol, in
  this order:

  | Protocol | Fields                                                                     |
  |----------|----------------------------------------------------------------------------|
  | HTTP     | `method: String, url: String, headers: Vec<(String, String)>, body: Option<Vec<u8>>` |
  | DNS      | `query_name: String, query_type: String, recursion: bool, dnssec: bool`    |
  | TCP, UDP | `payload: Vec<u8>, payload_str: Option<String>` (the text wins if both are set) |
  | Redis    | `command: String, args: Vec<String>`                                       |

  A `target: Option<String>` may follow the fields of any protocol but HTTP.

  postcard has no field names, so fields can only be left out at the end. The
  output may end after any of the fields that follow the required ones, which are
  `method` and `url`, `query_name`, `payload`, and `command`. What is missing
  gets the same default as in Lua. Bytes after the last field are an error.

- **Response** (host -> guest, for `on_response`): 40 bytes, little-endian,
  and then, if bit 1 of the flags is set, a `postcard`-encoded
  `(Option<String>, Vec<(String, String)>, Option<Vec<u8>>)`: the error, the
  headers (names in lower case) and the body.

  | Offset | Type   | Field         | Description                                   |
  |--------|--------|---------------|-----------------------------------------------|
  | 0      | u64    | request_id    | As in the context                             |
  | 8      | u16    | status        | As [above](#responses-of-each-protocol); 0 also without one    |
  | 10     | u8     | flags         | Bit 0: an error, Bit 1: more data follows     |
  | 11     | [u8;5] | _pad          | Alignment padding                             |
  | 16     | u64    | latency_ns    | Time from its start, with waits for a connection |
  | 24     | u64    | bytes_sent    |                                               |
  | 32     | u64    | response_size | Of the body for HTTP                          |

- **Target lists** (init/update_targets): `postcard`-encoded `Vec<String>`.

See [`examples/wasm-plugin/`](../examples/wasm-plugin) for the plugin of the
guide.
