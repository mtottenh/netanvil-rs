# Plugin System

netanvil-rs supports several plugin types for custom request generation, ranging
from zero-overhead declarative configuration to full per-request programmability.
Lua is the one to start with: LuaJIT compiles the scripts to machine code while they
run, so that they are easy to write and fast at once.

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

# WASM: compiled module (Rust, C, Go, etc.) (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.wasm

# JavaScript: V8, only in builds with `--features v8` (any protocol)
netanvil-cli test --url http://api.example.com --plugin generator.js
```

The `--plugin-type` flag accepts `hybrid`, `lua`, `rhai`, `wasm`, or `js`. If
omitted, it is auto-detected from the file extension (`.lua` defaults to
per-request Lua, `.rhai` to Rhai, `.wasm` to WASM, `.js` to JavaScript).

`--url` and `--plugin` belong together: the plugin gets the URLs in `init`. An
HTTP plugin that returns complete URLs of its own can do without `--url`.

The protocol is auto-detected from the `--url` scheme: `http://` or `https://`
for HTTP, `dns://` for DNS, `tcp://` for TCP, `udp://` for UDP. The plugin's
`generate()` function must return a table matching the detected protocol (see
[Multi-Protocol Plugins](#multi-protocol-plugins) below).

## Plugin Types at a Glance

| Capability                      | Hybrid       | Lua           | Rhai          | WASM           | JavaScript    |
|---------------------------------|--------------|---------------|---------------|----------------|---------------|
| Protocol support                | HTTP only    | All           | All           | All            | All           |
| Conditional logic per request   | No           | Yes           | Yes           | Yes            | Yes           |
| Stateful across requests        | Counter only | Yes (globals) | Yes (globals) | Yes (globals)  | Yes (globals) |
| Dynamic HTTP method per request | No           | Yes           | Yes           | Yes            | Yes           |
| Dynamic headers per request     | No           | Yes           | Yes           | Yes            | Yes           |
| Session simulation              | No           | Yes           | Yes           | Yes            | Yes           |
| Language                        | Lua (config) | Lua 5.1 or [5.4](#lua-54) | Rhai | Any -> WASM | JavaScript    |
| Runs as                         | Native code  | Machine code (LuaJIT) | Interpreted | Machine code | Machine code |
| Confined to its own data        | Yes          | Yes           | Yes           | Yes            | Yes           |
| Time and memory limits hold for malicious plugins | Memory only | Memory only | Yes, see below | Yes | No |
| Debugging                       | Easy         | `print` to the log | `print` to the log | Limited | Limited |
| Availability                    | Always       | Always        | Always        | Always         | `--features v8` |

## Limits and Access

Whoever can submit a test chooses its plugin, so plugins are treated as
untrusted code. What is guaranteed depends on the runtime:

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

If a plugin does not stop, the test still ends and its result is kept. All requests
that these threads did not report count as abandoned. The result has an `error`
with the number of threads, so the test has not passed, and `test` and `leader` end
with exit code 1. An agent then refuses new tests until those
threads have ended, and says so in `/info` and `/status`; if they do not end, it
has to be restarted.

Every core runs its own instance of the plugin, with these limits:

| Limit | Default | Allowed | CLI option | In the test configuration |
|-------|---------|---------|------------|---------------------------|
| Loading: running the script, `init`, `response_config`, `configure` | 10 s | up to 60 s | `--plugin-load-timeout` | `plugin.limits.load_timeout_ms` |
| One call of `generate`, `on_response` or `update_targets` (not for hybrid plugins, where there are none) | 1 s | up to 10 s | `--plugin-call-timeout` | `plugin.limits.call_timeout_ms` |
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

- **Lua**, **Rhai** and **JavaScript** keep it, and the next call goes on with whatever
  the stopped one left behind. JavaScript that has run out of memory is loaded
  again with the current targets, and so is a Rhai script that ran out of memory
  because its variables fill more than half of it.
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

Plugins cannot reach anything outside of their instance:

| Runtime | Available | Not available |
|---------|-----------|---------------|
| Lua, hybrid | `string`, `table`, `math`, `bit`, `coroutine`, `os.time`, `os.clock`, `os.date`, `os.difftime`, `print` (to the log, up to 1000 lines) | `io`, the rest of `os`, `require` and `package`, `load`, `loadstring`, `loadfile`, `dofile`, `string.dump`, bytecode, `debug`, `ffi`, `jit`, `getfenv`, `setfenv`, `newproxy` |
| Lua 5.4 | As above, without `bit`, and with `utf8`, `string.pack` and `table.move` | As above; also `coroutine.close` and the metamethod `__gc` |
| Rhai | The language and its standard functions, `print` (to the log, up to 1000 lines) | `import`, `eval`, `sleep`, `curry`, closures that capture variables |
| WASM | WASI clocks and random numbers; empty arguments and environment; output is discarded | Files, sockets, waiting, threads, all imports that are not from WASI |
| JavaScript | The language itself | Files, network, timers, modules, `WebAssembly`, `SharedArrayBuffer`, `Atomics`, resizable `ArrayBuffer`s |

A plugin's requests can go to any address, not only to the configured targets.

### JavaScript

**JavaScript is not safe for scripts from people you do not trust.** V8 does not
interrupt all of its built-in functions, and it ends the whole process when a
single operation needs more memory than it supports. The limits catch mistakes
but not attacks. An agent therefore refuses JavaScript plugins unless it is
started with `--allow-js-plugins`.

## Multi-Protocol Plugins

Plugins are not limited to HTTP. All but hybrid plugins can generate requests for
any supported protocol: HTTP, DNS, TCP, UDP, and Redis. The protocol is
determined by the `--url` scheme, and the plugin's `generate()` function must
return a table (or struct) matching that protocol.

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
```lua
return {
    method = "GET",                     -- HTTP method (default: "GET")
    url = "http://example.com/path",    -- full URL (required)
    headers = {{"Key", "Value"}},       -- list of {key, value} pairs (optional)
    body = nil,                         -- string or nil (optional)
}
```

**DNS:**
```lua
return {
    query_name = "www.example.com",     -- domain to query (required)
    query_type = "A",                   -- A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY (default: --dns-query-type)
    recursion = true,                   -- set RD flag (default: from the test configuration, true)
    dnssec = false,                     -- set DO flag (default: false)
}
```

**TCP:**
```lua
return {
    payload = "PING\r\n",              -- bytes to send (default: --payload)
}
```

**UDP:**
```lua
return {
    payload = "PING\r\n",              -- bytes to send (default: --payload)
}
```

**Redis:**
```lua
return {
    command = "SET",                   -- command name (required)
    args = {"key", "value"},           -- list of strings (optional)
}
```

Everything else, such as the framing, mode and response settings, comes from the
test configuration (`--url` and CLI flags).

### Targets

DNS, TCP, UDP and Redis requests go to the `--url` targets in turn. A plugin can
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
  --agent-token-file netanvil.token \
  --url http://api.example.com --plugin generator.lua \
  --rps 20000 --duration 60s
```

In a test for a leader daemon (`POST /tests`), `source` is the file in Base64, and
`plugin_type` is `Hybrid`, `Lua`, `Rhai`, `Wasm` or `Js`:

```json TestSpec
{
  "targets": ["http://api.example.com"],
  "duration": "60s",
  "rate": { "type": "Static", "rps": 20000 },
  "plugin": {
    "plugin_type": "Rhai",
    "source": "Zm4gZ2VuZXJhdGUoY3R4KSB7ICN7IHVybDogdGFyZ2V0c1swXSB9IH0=",
    "limits": { "call_timeout_ms": 500 }
  }
}
```

A plugin that works in a local test can still be refused by an agent, or behave
differently there:

|                         | Local test | Agent |
|-------------------------|------------|-------|
| JavaScript              | Needs a build with `--features v8` | Also needs `--allow-js-plugins` |
| Version of Lua          | That of the build | That of the agent's build |
| `--plugin-load-timeout` | Up to 60 s | Up to 30 s, or `--max-plugin-load-timeout` |
| `--plugin-call-timeout` | Up to 10 s | Up to 5 s, or `--max-plugin-call-timeout` |
| `--plugin-memory`       | Up to 2048 MiB | Up to a share of the memory, or `--max-plugin-memory` |
| Time to load the plugin [twice](#limits-and-access) | 30 s for the second time | 30 s for both |
| `update_targets`        | Called after `PUT /targets` | Only called after `PUT /targets` on the agent itself. A leader cannot change the targets of a running test |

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

- **Random numbers** differ between all instances in Lua, JavaScript and WASM. In
  hybrid plugins, `configure` runs once for each agent, so a random number in a
  pattern differs between agents but not between their cores. A script that calls
  `math.randomseed` with a fixed value or `ctx.core_id` sends the same requests from
  all agents. Rhai has no random numbers, so the agents send the same there.
- **Files** cannot be read by any plugin, on whatever machine. Data such as a pool of
  users has to be in the script.
- **Names** of targets are looked up by every agent itself, and `localhost` is its own
  machine.

What a plugin prints, and why it failed to generate a request, is in the log of the
agent. The leader only shows the number of generator errors.

---

## Hybrid Plugin (HTTP Only)

The hybrid plugin is the **fastest** option but is **HTTP-only**. A Lua script
runs **once** at setup to produce a declarative `GeneratorConfig`. The hot path
then executes in pure native Rust — no scripting engine is invoked per request.
For DNS, TCP, or UDP protocols, use Lua or WASM plugins instead.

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

```lua
-- session_generator.lua
-- Simulates realistic user sessions: login -> browse -> purchase

local targets = {}
local counter = 0

-- State that persists across calls (per-core, not shared between cores)
local user_pool = {}
local session_step = {}  -- tracks where each "session" is in its flow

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
        -- Dynamic path based on state: IMPOSSIBLE in hybrid.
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
            -- Per-request correlation ID
            {"X-Request-ID", tostring(ctx.request_id)},
            -- Custom header with computed value
            {"X-Session-Step", tostring(roll)},
        },
        body = body
    }
end
```

```bash
netanvil-cli test --url http://api.example.com \
  --plugin session_generator.lua \
  --rps 40000 --duration 120s --cores 4
```

This generates a realistic mixed workload:
```
POST /api/v1/auth/login        Authorization: Bearer tok-00007a69  {"username":"user-1",...}
GET  /api/v1/products/3847     Authorization: Bearer tok-0000f4d2  (no body)
GET  /api/v1/products/9182     Authorization: Bearer tok-00016e3b  (no body)
POST /api/v1/orders            Authorization: Bearer tok-0001e7a4  {"user_id":4,...}
GET  /api/v1/products/22491    Authorization: Bearer tok-000260d9  (no body)
...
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

```lua
-- dns_enumeration.lua
-- Usage: netanvil-cli test --url dns://8.8.8.8:53 --plugin dns_enumeration.lua

local counter = 0

local subdomains = {
    "www", "api", "cdn", "mail", "smtp", "imap", "ns1", "ns2",
    "staging", "dev", "beta", "auth", "login", "dashboard",
    "static", "assets", "media", "img", "video", "docs",
}

local domains = { "example.com", "example.org", "example.net" }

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

This generates a varied DNS workload:
```
A     www.example.com         RD=1  DO=0
AAAA  api.example.org         RD=1  DO=0
A     cdn.example.net         RD=1  DO=0
MX    mail.example.com        RD=1  DO=0
A     smtp.example.org        RD=1  DO=0
TXT   imap.example.net        RD=1  DO=0
```

The plugin returns DNS-shaped tables instead of HTTP-shaped ones. The `--url
dns://...` scheme tells netanvil-rs to use the DNS executor, and the plugin's
return table is interpreted as `{query_name, query_type, recursion, dnssec}`.

---

## Rhai Plugin

[Rhai](https://rhai.rs/book/) is a scripting language with a syntax like that of
Rust. The functions are the same as in Lua. `targets` (the URLs) and `counter`
(0 at first) exist from the start:

```rust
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
- `on_response` gets the body as a string. Bytes that are not UTF-8 are replaced.

---

## WASM Plugin

The WASM plugin loads a pre-compiled WebAssembly module and calls its
`generate()` function on every request. The module can be written in **any
language** that compiles to WASM (Rust, C, C++, Go, AssemblyScript, Zig).

### What It Can Do (Beyond Lua)

Everything Lua can do, plus:

- **Any language**: write plugins in Rust, C, Go, AssemblyScript — not just Lua
- **Compiled performance**: complex logic (crypto, compression, parsing) runs
  at near-native speed inside the WASM VM
- **Deterministic execution**: no GC pauses
- **Large data structures**: WASM linear memory can hold hash maps, bloom
  filters, or pre-computed lookup tables efficiently
- **Library ecosystem**: use any Rust/C library that compiles to wasm32-wasip1

### Limitations

- **Harder development workflow**: write code, compile to `.wasm`, then load
- **Debugging is harder**: output of the module is discarded
- **Binary size**: ~40KB for a minimal plugin (includes allocator and postcard)

### Example: HMAC-Signed Requests with Bloom Filter Dedup

This example demonstrates capabilities that are **difficult or impossible in
Lua**: cryptographic HMAC signing, a bloom filter for deduplication, and
leveraging Rust's full standard library and crate ecosystem.

```rust
// wasm_generator/src/lib.rs
// Compile: cargo build --target wasm32-wasip1 --release
//
// This generator:
// 1. Produces unique request IDs using a bloom filter (avoids duplicates)
// 2. Signs each request body with HMAC-SHA256
// 3. Implements a state machine for multi-phase load testing
//
// These capabilities are difficult in Lua (no crypto stdlib, no bloom filter)
// and impossible in hybrid mode.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// 24-byte context received from the host via shared memory.
/// Must match the host's RawContext layout exactly.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawContext {
    request_id: u64,
    core_id: u32,
    flags: u8,       // bit 0: is_sampled, bit 1: has_session_id
    _pad: [u8; 3],
    session_id: u64,
}
const _: () = assert!(core::mem::size_of::<RawContext>() == 24);

#[derive(Serialize)]
struct HttpRequestSpec {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

// --- Bloom filter for request deduplication ---

struct BloomFilter {
    bits: Vec<u64>,
    num_hashes: usize,
}

impl BloomFilter {
    fn new(size_bits: usize, num_hashes: usize) -> Self {
        Self {
            bits: vec![0u64; (size_bits + 63) / 64],
            num_hashes,
        }
    }

    fn insert(&mut self, item: u64) {
        for i in 0..self.num_hashes {
            let hash = self.hash(item, i as u64);
            let idx = hash as usize % (self.bits.len() * 64);
            self.bits[idx / 64] |= 1 << (idx % 64);
        }
    }

    fn might_contain(&self, item: u64) -> bool {
        for i in 0..self.num_hashes {
            let hash = self.hash(item, i as u64);
            let idx = hash as usize % (self.bits.len() * 64);
            if self.bits[idx / 64] & (1 << (idx % 64)) == 0 {
                return false;
            }
        }
        true
    }

    fn hash(&self, item: u64, seed: u64) -> u64 {
        let mut hasher = DefaultHasher::new();
        item.hash(&mut hasher);
        seed.hash(&mut hasher);
        hasher.finish()
    }
}

// --- Simple HMAC-SHA256 (using basic hash, not cryptographic in this example) ---

fn hmac_sign(key: &[u8], message: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    message.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

// --- Test phases ---

#[derive(Clone, Copy)]
enum Phase {
    Warmup,     // gentle ramp: only GETs
    Steady,     // mixed read/write
    Spike,      // burst of writes to stress the system
}

// --- Global state ---

static mut COUNTER: u64 = 0;
static mut TARGETS: Vec<String> = Vec::new();
static mut OUTPUT_BUF: Vec<u8> = Vec::new();
static mut INITIALIZED: bool = false;
static mut BLOOM: Option<BloomFilter> = None;
static mut PHASE_THRESHOLDS: (u64, u64) = (1000, 5000); // warmup until 1K, spike at 5K
static mut SIGNING_KEY: Vec<u8> = Vec::new();

const INPUT_BUF_SIZE: usize = 65536;
static mut INPUT_BUF: [u8; INPUT_BUF_SIZE] = [0u8; INPUT_BUF_SIZE];

#[no_mangle]
pub extern "C" fn get_input_buf_ptr() -> *mut u8 {
    unsafe { INPUT_BUF.as_mut_ptr() }
}

#[no_mangle]
pub extern "C" fn get_output_buf_ptr() -> *const u8 {
    unsafe { OUTPUT_BUF.as_ptr() }
}

#[no_mangle]
pub extern "C" fn init(input_len: u32) -> u32 {
    unsafe {
        let input = &INPUT_BUF[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) => {
                TARGETS = targets;
                COUNTER = 0;
                INITIALIZED = true;
                // 1M-bit bloom filter, 3 hash functions
                BLOOM = Some(BloomFilter::new(1_000_000, 3));
                SIGNING_KEY = b"netanvil-rs-test-key-2024".to_vec();
                0
            }
            Err(_) => 1,
        }
    }
}

#[no_mangle]
pub extern "C" fn generate(input_len: u32) -> u32 {
    unsafe {
        if !INITIALIZED || TARGETS.is_empty() {
            return 0;
        }

        // Read 24-byte binary context directly (zero deserialization).
        if (input_len as usize) < core::mem::size_of::<RawContext>() {
            return 0;
        }
        let ctx = &*(INPUT_BUF.as_ptr() as *const RawContext);

        COUNTER += 1;
        let counter = COUNTER;

        // Determine test phase based on request count.
        // This kind of state machine is impossible in hybrid mode.
        let phase = if counter < PHASE_THRESHOLDS.0 {
            Phase::Warmup
        } else if counter >= PHASE_THRESHOLDS.1 {
            Phase::Spike
        } else {
            Phase::Steady
        };

        // Generate a unique entity ID, checking bloom filter for collisions.
        // Lua has no bloom filter; you'd need to maintain a huge table.
        let bloom = BLOOM.as_mut().unwrap();
        let mut entity_id = (counter * 31 + ctx.core_id as u64 * 1_000_000) % 10_000_000;
        while bloom.might_contain(entity_id) {
            entity_id = entity_id.wrapping_add(1);
        }
        bloom.insert(entity_id);

        let (method, path, body_str) = match phase {
            Phase::Warmup => {
                // Warmup: only reads
                ("GET", format!("/api/v1/entities/{entity_id}"), None)
            }
            Phase::Steady => {
                // Steady: 70% reads, 30% writes
                if counter % 10 < 7 {
                    ("GET", format!("/api/v1/entities/{entity_id}"), None)
                } else {
                    let body = format!(
                        r#"{{"entity_id":{entity_id},"value":"data-{counter}","core":{}}}"#,
                        ctx.core_id
                    );
                    ("PUT", format!("/api/v1/entities/{entity_id}"), Some(body))
                }
            }
            Phase::Spike => {
                // Spike: 90% writes to stress the write path
                let body = format!(
                    r#"{{"entity_id":{entity_id},"burst":true,"seq":{counter}}}"#
                );
                ("POST", "/api/v1/entities".to_string(), Some(body))
            }
        };

        // HMAC-sign the body (or path for GETs).
        // Crypto is natural in Rust/WASM; very painful in Lua.
        let sign_payload = body_str.as_deref().unwrap_or(&path);
        let signature = hmac_sign(&SIGNING_KEY, sign_payload.as_bytes());

        let target_idx = (counter as usize) % TARGETS.len();
        let url = format!("{}{}", TARGETS[target_idx], path);

        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("X-Request-ID".to_string(), format!("{}", ctx.request_id)),
            // HMAC signature header: trivial in Rust, painful in Lua
            ("X-Signature".to_string(), signature),
            // Phase indicator for server-side analysis
            ("X-Test-Phase".to_string(), match phase {
                Phase::Warmup => "warmup",
                Phase::Steady => "steady",
                Phase::Spike  => "spike",
            }.to_string()),
        ];

        if let Some(ref body) = body_str {
            headers.push(("Content-Length".to_string(), body.len().to_string()));
        }

        let spec = HttpRequestSpec {
            method: method.to_string(),
            url,
            headers,
            body: body_str.map(|s| s.into_bytes()),
        };

        OUTPUT_BUF = postcard::to_allocvec(&spec).unwrap_or_default();
        OUTPUT_BUF.len() as u32
    }
}

#[no_mangle]
pub extern "C" fn update_targets(input_len: u32) -> u32 {
    unsafe {
        let input = &INPUT_BUF[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) if !targets.is_empty() => { TARGETS = targets; 0 }
            _ => 1,
        }
    }
}
```

```bash
# Compile once
cd wasm_generator && cargo build --target wasm32-wasip1 --release

# Run
netanvil-cli test --url http://api.example.com \
  --plugin target/wasm32-wasip1/release/wasm_generator.wasm \
  --rps 35000 --duration 300s --cores 8
```

This generates a phased workload:
```
Phase: warmup (requests 0-999)
  GET  /api/v1/entities/31       X-Signature: a1b2c3...  X-Test-Phase: warmup

Phase: steady (requests 1000-4999)
  GET  /api/v1/entities/8847     X-Signature: d4e5f6...  X-Test-Phase: steady
  GET  /api/v1/entities/12003    X-Signature: 78a9b0...  X-Test-Phase: steady
  PUT  /api/v1/entities/15291    X-Signature: c1d2e3...  X-Test-Phase: steady
                                 {"entity_id":15291,"value":"data-1502",...}

Phase: spike (requests 5000+)
  POST /api/v1/entities          X-Signature: f4a5b6...  X-Test-Phase: spike
                                 {"entity_id":19847,"burst":true,"seq":5001}
```

**Key things only WASM can do well here:**
- Bloom filter for deduplication (Lua would need a huge table, hybrid impossible)
- HMAC signing of request bodies (no crypto in Lua stdlib)
- Multi-phase state machine with different read/write ratios per phase
- Written in Rust with full access to `std` and crate ecosystem

### Building a WASM Plugin from Scratch

A minimal template is provided at `examples/wasm-plugin/`. To create your own:

**1. Create a new crate:**

```bash
cargo new --lib my-plugin
cd my-plugin
```

**2. Configure `Cargo.toml`:**

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
serde = { version = "1", features = ["derive"] }
postcard = { version = "1", default-features = false, features = ["alloc"] }

[profile.release]
opt-level = "s"
lto = true
```

**3. Implement the required exports in `src/lib.rs`:**

Your module must export five C-ABI functions: `get_input_buf_ptr`,
`get_output_buf_ptr`, `init`, `generate`, and `update_targets`. See the
template at `examples/wasm-plugin/src/lib.rs` for the full implementation. If your
input buffer is not exactly 65536 bytes long, also export `get_input_buf_len`.

The key function is `generate()`:

```rust
#[no_mangle]
pub extern "C" fn generate(input_len: u32) -> u32 {
    unsafe {
        // Read 24-byte binary context (zero deserialization).
        let ctx = &*(INPUT_BUF.as_ptr() as *const RawContext);

        // Build your request spec.
        let spec = HttpRequestSpec {
            method: "GET".to_string(),
            url: format!("{}?id={}", TARGETS[0], ctx.request_id),
            headers: vec![],
            body: None,
        };

        // Encode with postcard and return length.
        OUTPUT_BUF = postcard::to_allocvec(&spec).unwrap_or_default();
        OUTPUT_BUF.len() as u32
    }
}
```

**4. Build:**

```bash
rustup target add wasm32-wasip1   # one-time setup
cargo build --target wasm32-wasip1 --release
```

**5. Run:**

```bash
netanvil-cli test --url http://your-target:8080 \
  --plugin target/wasm32-wasip1/release/my_plugin.wasm \
  --rps 1000 --duration 30s
```

---

## Choosing a Plugin Type

```
Is the protocol HTTP?
  |
  No (DNS, TCP, UDP) --> Do you need per-request logic?
  |                        |
  |                        No --> Use native generator (no plugin needed)
  |                        |
  |                        Yes --> Do you need crypto or non-Lua languages?
  |                                  |
  |                                  No --> Use LUA
  |                                  |
  |                                  Yes --> Use WASM
  |
  Yes (HTTP) --> Do you need per-request logic?
                   |
                   No --> Use HYBRID (fastest, simplest)
                   |
                   Yes --> Do you need crypto, complex data structures, or non-Lua languages?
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
| HMAC-signed requests                              | WASM        |
| Bloom filter / HyperLogLog deduplication         | WASM        |
| Protocol buffer serialization                     | WASM        |
| Plugin written in Go, C, or Zig                   | WASM        |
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
| Rhai         | 4.8 us      |

Lua 5.4 was measured in a separate run with the same script, and JavaScript with
`cargo bench -p netanvil-plugin-v8`, where it took about 10% longer than WASM. A
core can therefore generate more than 400,000 requests per second in LuaJIT.

What the plugin itself does comes on top. Benchmarks measure generation overhead
only; actual protocol execution latency varies by protocol.

## Plugin API Reference

### Hybrid Plugin (Lua)

Must define a `configure()` function returning a table:

```lua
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

```lua
function init(targets)         -- called once with target URLs
function generate(ctx)         -- called per request, must return spec table
function update_targets(new)   -- called when targets change mid-test
function on_response(result)   -- called with the result of each request
function response_config()     -- returns { headers = bool, body = bool }: what on_response needs
```

**ctx fields:** `request_id` (u64), `core_id` (int), `is_sampled` (bool), `session_id` (int or nil).
The last two are not used yet: they are always `false` and `nil`.

`request_id` is unique on one machine, but [not between agents](#distributed-mode). The
cores take turns in one numbering, so on one core `ctx.request_id % N` can pick the
same target every time. Count with a variable of your own to rotate through targets.

**Return table** (shape depends on protocol detected from `--url`):

HTTP (`http://`, `https://`):
```lua
{ method = "GET", url = "http://...", headers = {{"K","V"}}, body = nil }
```

DNS (`dns://`):
```lua
{ query_name = "example.com", query_type = "A", recursion = true, dnssec = false }
```

TCP (`tcp://`):
```lua
{ payload = "PING\r\n" }
```

UDP (`udp://`):
```lua
{ payload = "PING\r\n" }
```

Redis (`redis://`):
```lua
{ command = "GET", args = {"key"} }
```

All but HTTP also accept `target = "HOST:PORT"`.

### Rhai Plugin

The same functions, arguments and results as in Lua, with object maps and arrays in
place of tables. `init` is optional here too, because the script has `targets`:

```rust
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

- **Target lists** (init/update_targets): `postcard`-encoded `Vec<String>`.

See `examples/wasm-plugin/` for a minimal template, or `crates/netanvil-plugin/guest-wasm/`
for the reference implementation.
