# Plugin Examples

Example Lua, Rhai, JavaScript, Python and WASM request generators for netanvil-rs.

## Plugin Modes

netanvil-rs supports these plugin execution modes:

| Mode | Language | Use case |
|------|----------|----------|
| **Hybrid** | Lua, once at startup | Static URL patterns, weighted routing |
| **Lua** | Lua per request | Dynamic logic, conditional paths, state |
| **Rhai** | Rhai per request | Like Lua, with a syntax like Rust |
| **WASM** | Rust, C | Maximum performance with full flexibility |
| **JavaScript** | V8, in builds with `--features v8` | Like Lua |
| **Python** | CPython, in builds with `--features python` | Scripts that need its standard library |

See [docs/plugins.md](../../../../docs/plugins.md) for their limits and
performance.

## Protocol Support

Plugins work across all supported protocols. The `generate(ctx)` return
table varies by protocol:

| Protocol | Return fields |
|----------|--------------|
| **HTTP** | `method`, `url`, `headers`, `body` |
| **DNS**  | `query_name`, `query_type`, `recursion`, `dnssec` |
| **TCP**  | `payload` (string or bytes) |
| **UDP**  | `payload` (string or bytes) |

Hybrid mode is HTTP-only. All other plugins work with all protocols.

## Examples

To write your own first plugin step by step, in Lua or in WASM, follow
[Write Your First Plugin](../../../../docs/plugins.md#write-your-first-plugin).

### Getting Started

- **[generator.lua](generator.lua)** — Minimal Lua generator: round-robin URLs with JSON body. Start here to understand the plugin API contract.
- **[generator.rhai](generator.rhai)** — The same in Rhai.
- **[generator.py](generator.py)** — The same in Python.
- **[hybrid_config.lua](hybrid_config.lua)** — Zero-overhead hybrid mode: URL patterns with weighted selection, evaluated entirely in native Rust.

### HTTP Workloads

- **[api_load_test.lua](api_load_test.lua)** — REST API CRUD simulation with weighted method distribution (80% GET, 10% POST, 5% PUT, 5% DELETE).
- **[session_generator.lua](session_generator.lua)** — Multi-step user session flow (login, browse, purchase) with per-user auth tokens. Demonstrates stateful logic impossible in hybrid mode.
- **[graphql_queries.lua](graphql_queries.lua)** — GraphQL endpoint testing with mixed queries and mutations of varying complexity.
- **[url_patterns.lua](url_patterns.lua)** — Parameterized URL generation with random path segments. Useful for cache/CDN testing where URL distribution matters.

- **[signed_requests.py](signed_requests.py)** — Signed JSON orders with random content in Python: HMAC, UUIDs and JSON come from its standard library.

### DNS Workloads

- **[dns_enumeration.lua](dns_enumeration.lua)** — Subdomain enumeration across multiple domains and query types (A, AAAA, MX, TXT, CNAME, NS) with weighted distribution.

### WASM

See [`examples/wasm-plugin/`](../../../../examples/wasm-plugin/) for a WASM plugin written in Rust.

## Plugin API

Every Lua, Rhai, JavaScript or Python plugin must define a `generate(ctx)` function. The context
is the same across all protocols:

```lua
-- ctx fields:
--   request_id  (number)  — request ID, unique on this node
--   core_id     (number)  — worker core index (0-based)
--   is_sampled  (boolean) — true if this request is being sampled for detailed metrics
--   session_id  (number)  — session identifier for connection-aware generators
```

### HTTP plugins

```lua
function generate(ctx)
    return {
        method = "GET",
        url = "http://example.com/path",
        headers = { ["Content-Type"] = "application/json" },
        body = nil,
    }
end
```

### DNS plugins

```lua
function generate(ctx)
    return {
        query_name = "www.example.com",
        query_type = "A",       -- A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY
        recursion = true,
        dnssec = false,
    }
end
```

### TCP/UDP plugins

```lua
function generate(ctx)
    return {
        payload = "PING\r\n",  -- string or raw bytes
    }
end
```

Optional lifecycle functions:

```lua
function init(target_list)       -- called once with --url values
function update_targets(targets) -- called when targets change mid-test
```

## Usage

```bash
# HTTP with Lua plugin
netanvil-cli test --url http://localhost:8080 --plugin api_load_test.lua

# HTTP with hybrid plugin (zero per-request overhead)
netanvil-cli test --url http://localhost:8080 --plugin hybrid_config.lua --plugin-type hybrid

# DNS with Lua plugin
netanvil-cli test --url dns://8.8.8.8:53 --plugin dns_enumeration.lua

# WASM plugin (any protocol)
netanvil-cli test --url http://localhost:8080 --plugin guest.wasm
```
