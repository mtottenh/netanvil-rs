# Roadmap

What is done, what is being worked on, and what is open. It is not a promise of dates.
How the finished parts work is in [architecture.md](architecture.md), and what has to be
changed when upgrading in [migration.md](migration.md). The status of the older designs is
in the [archive](archive/README.md).

## Done

- [x] Worker loop that finishes, limits and counts requests under overload
- [x] Rate control with thresholds and setpoints, checked against models of a server
- [x] Topology of the machine as a library: kinds of cores, caches, NUMA domains, sockets
- [x] Timer thread that hands requests out early, and workers that poll before they are due
- [x] Checks of the machine before a test: open files, ports, CPU quota
- [x] Leader and agents: leases, exact shares of limits, a queue that survives a restart
- [x] Waits for a connection measured on their own, not as service time of the target
- [x] Pass or fail criteria with exit codes
- [x] Plugins in LuaJIT, Lua 5.4, Rhai and WASM with limits of time and memory, with tested examples
- [x] Certificates for every service and client, with permissions for each kind of client
- [x] A dashboard in the terminal, from the whole cluster down to a thread and its log, for
  tests on this machine, on agents and on a leader daemon
- [x] Many workers: cheaper merging of histograms, and workers that drop more requests than
  the others are named

## Being worked on

- [x] Certificates
  - [x] A record of who did what, and clients that may only change their own tests
  - [x] Warnings before a certificate ends, and taking one back
  - [x] Login at a leader with an SSH key, for a certificate that lasts hours
- [ ] One place for every rule and list
  - [x] Crates and their dependencies, protocols, plugin languages, control handlers, limits and defaults
  - [x] One form of a test for the command line, the leader and agents
  - [ ] HTTP options in a section of their own, like those of the other protocols
  - [x] API documentation from the routes
- [x] One format of results for `test` and `leader`, in JSON and Prometheus
- [x] Bodies of requests that are shared, not copied

## Open

Nobody works on these. Those with a question need a decision first.

- [ ] Measurements on a machine with many cores, chiplets and sockets. So far, larger
  machines are only simulated.
- [ ] One timer thread per last-level cache, if the measurements show that one is not enough
- [ ] Requests from several source addresses, for more connections to one target than one
  address has ports, and for targets that treat clients by their address
- [ ] Load tests of Rust functions. The design and prototypes are on the branch
  `claude/balter-api-design`. Open: tokio as an optional dependency, and whether it is published.
- [ ] Login with the accounts of a company (single sign-on). The login is built for further
  methods. One that asks another service also needs a limit for each client: see `Method` in
  `netanvil-login`.
- [ ] From the older designs: simulated clients with sessions, profiling in the kernel,
  recurring and dependent tests, client libraries
