# Prototype of simulated clients with sessions

Throwaway code behind the figures in the design,
[`docs/design/client-sessions.md`](https://github.com/mtottenh/netanvil-rs/blob/claude/keen-keller-za5b1a/docs/design/client-sessions.md)
on the branch `claude/keen-keller-za5b1a`. It is here so that the figures can be checked and
stage 2 can look things up. It is based on `main` at `5d1209d` and **not meant to be merged**: it
is switched by environment variables, stops with a panic where a tool would explain, and has no
tests.

## What is where

| | |
|---|---|
| `crates/netanvil-core/src/sessions.rs`, `io_worker.rs` | The queue of due steps in the worker, and one order for responses, steps and new sessions |
| `crates/netanvil-plugin-luajit/src/session.rs`, `sandbox.lua` | Sessions as coroutines in many Lua states, and garbage collection in gaps |
| `crates/netanvil-http/src/executor.rs`, `ports.rs` | A connection for each session, and local ports picked by the tool |
| `crates/netanvil-http/src/generator.rs` | The same kind of visit in Rust |
| `crates/netanvil-cli/examples/session_server.rs` | A server that gives out tokens and counts wrong ones |
| `prototype/run.sh`, `prototype/visits/` | One run of tool and server, and the visits in Lua |
| `prototype/models/` | Small models behind the figures that the design calls *simulated*, and the one of slow links |

## Try it

```bash
cargo build --release --locked -p netanvil-cli --bin netanvil-cli --example session_server
prototype/run.sh design 8000 0.3 11 --warmup 5s
```

This needs Linux and 4 CPUs: two for the tool, two for the server. `prototype/run.sh` without
arguments explains the rest. The output ends with what the server saw. "Delayed (>1ms)" is
missing if it is less than 1 %.

## Which command gives which figure

Run them one at a time, and on a machine that does nothing else. The design has medians of up to
17 runs in turns; single ones vary a lot, also with what other virtual machines on the host do.

| Figure in the design | Command |
|---|---|
| 100,000 sessions, visit of section 4 | `WORKERS=2 TOOL_CPUS=0,1,2 SERVER_CPUS=3 prototype/run.sh design 11620 7.5 110 --warmup 90s` |
| – simpler script, a visit in Rust | the same with `simple 20000 5.833 72 --warmup 50s` or `rust 20000 5.833 72 --warmup 50s` |
| Requests over 1 ms late, visit of section 4 | `prototype/run.sh design 8000 0.3 11 --warmup 5s` |
| – own connections | `OWN=1 TARGETS=8 prototype/run.sh design 6000 0.3 11 --warmup 5s` |
| – and with TLS | `OWN=1 TARGETS=8 TLS=1 prototype/run.sh design 2000 0.3 11 --warmup 5s` |
| – a visit in Rust | `prototype/run.sh rust 20000 0.5833 11 --warmup 5s`, also with `OWN` and `TLS` |
| – today's Lua script, plain requests | `prototype/run.sh today 12000 0 8 --warmup 2s`, `prototype/run.sh plain 20000 0 8 --warmup 2s` |
| Stall of 2 s: 1,670 active at most, 1,270 at the end | `SESSION_STATES=4 DELAY=50 STALL="10 2" TOOL_CPUS=0,1,2 SERVER_CPUS=3 prototype/run.sh simple 1400 1 20` |
| 540 visits per second, 18,900 at once, ports picked by the tool | `ip addr add 192.0.2.2/32 dev lo`, then `ADDRESS=192.0.2.2 OWN=1 OWN_PORTS=bind prototype/run.sh design 2484 6.63 112 --warmup 97s` |
| Limits of time and memory inside of sessions | `cargo run --release -p netanvil-plugin-luajit --example session_limits` |
| Pauses of the collector, by coroutines in one state | `LAZY=1 cargo run --release -p netanvil-plugin-luajit --example session_bench -- 100000 400000 auto 1 1` |
| CPU time of a TLS handshake | `cargo run --release -p netanvil-http --example handshake -- 4` |
| Memory of the histograms of a step | `cargo run --release -p netanvil-metrics --example step_size` |
| Controllers with sessions (section 2) | `cargo test --release -p netanvil-core --test session_lag -- --nocapture` |
| Section 1: the table, and 30 or 430 sessions that wait | `python3 prototype/models/stall.py`, `waiting.py` |
| Section 5: users from a file | `python3 prototype/models/users.py` |
| Section 6: the model of slow links against delayed packets | `prototype/models/link/compare.sh` (needs root; in two later runs, 82 and 83 of the 90 were within 4 %) |
| Section 7: the report and the table by rate | `python3 prototype/models/report.py`, `levels.py` |

With Lua 5.4, add `--no-default-features --features lua54` to the two examples of
`netanvil-plugin-luajit`.

## Where it differs from the design

- `--rps` is the number of sessions per second. In the design it is refused, and
  `--session-rate` takes its place.
- The report counts only requests. The workers print what they know of sessions to standard error.
- At the end, sessions that pause are cut off at once. In the design they get 30 s to finish.
- A step that finds no in-flight place ends its session. In the design it waits for its turn.
- There is no limit on active sessions, and none on sessions started.
- Pauses are `s:later(t)`, which only moves the clock, as `think` does in the design. `s:think(t)`
  goes to the host and back, and only the examples of `netanvil-plugin-luajit` use it.
- Scripts get one response header, `x-token`. There are no cookies.
- The model of slow links is not part of the engine.
- Ports picked by the tool are for IPv4 only, and nothing checks whether the server allows to use
  them again early.
