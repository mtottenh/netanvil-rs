# Status of the archived designs

These designs were written before the current code. They are kept for their ideas and are
not maintained: names, traits and crates in them are not those of today. The current design
is [architecture.md](../architecture.md), and what comes next is in the
[roadmap](../roadmap.md).

- **Built**: the purpose is met, though the code differs from the design.
- **In part**: the last column says what is missing.
- **Replaced**: another design does this now.
- **Not built**: there is nothing like it.

| Design | Status | Today |
|---|---|---|
| [SystemsDesign](design/SystemsDesign.md), [1 Architecture](design/section-1-architecture.md) | In part | Pipeline, coordinated omission and distributed load are built. Kernel profiling is not |
| [2.1 Rate control](design/section-2-1-rate-control.md) | Built | Static, step and adaptive rates, external signals |
| [2.2 Client sessions](design/section-2-2-client-session-manager.md) | Not built | Requests belong to no simulated client |
| [2.3 Request scheduler](design/section-2-3-request-scheduler.md) | Built | Timer thread with constant and Poisson schedules |
| [2.10 Metrics registry](design/section-2-10-metrics-registry.md) | Replaced | Each worker has its own collector, and the coordinator merges them |
| [3.1 Request processing](design/3-1-request-processing-overview.md) | In part | Pipeline, HTTP/2, connection lifetimes and slow clients are built. Simulated client addresses are not |
| [3.1 Generator](design/section-3-1-request-generator.md) | Built | Native and plugin generators |
| [3.2 Transformer](design/section-3-2-request-transformer.md) | Built | |
| [eBPF profiling](design/eBPFProfiling.md) | Not built | `--health-sample-rate` samples `TCP_INFO` instead |
| [4.1 Distributed overview](design/section-4-1-distributed-overview-design.md), [4.2 Coordination](design/section-4-2-distributed-coordination-design.md) | Replaced | One leader controls its agents over HTTP |
| [4.3 CRDTs](design/section-4-3-crdt-implementation-design.md), [4.4 CRDT library](design/section-4-4-crdt-library-integration.md) | Replaced | Agents report totals to the leader, which merges them |
| [4.5 Gossip](design/section-4-5-gossip-protocol-design.md) | Replaced | Agents only talk to the leader |
| [4.6 Leader election](design/section-4-6-leader-election-design.md) | Replaced | The leader is the program that was started as one. If it dies, the agents stop when their lease ends |
| [4.7 Load distribution](design/section-4-7-load-distribution-design.md) | In part | Shares follow workers and saturation. Regions are not known |
| [4.8 Failure detection](design/section-4-8-failure-detection-design.md) | Replaced | Leases and time limits. The others take over the share of a lost agent |
| [4.9 Integration guide](design/section-4-9-distributed-integration-guide.md) | Replaced | Local tests and the leader share the control loop |
| [4.10 Testing strategy](design/section-4-10-distributed-testing-strategy.md) | In part | Tests with real agents, lost answers and stopped processes, and models of a server for rate control. No simulation of a whole cluster |
| [5.1 External API](design/section-5-1-external-api-design.md) | In part | HTTP with JSON, OpenAPI, certificates and permissions. No gRPC, and progress is polled, not streamed |
| [5.2 Job scheduling](design/section-5-2-job-scheduling-design.md) | In part | A queue in order of arrival that survives a restart. No priorities, start times, recurring or dependent tests, or notifications |
| [5.3 Client SDK and CLI](design/section-5-3-client-sdk-cli-design.md) | In part | The command line and a dashboard in the terminal are built. There are no client libraries |

The [implementation plan](implementation/README.md) has its phases checked off. The documents
in `gaps/` and `netanvil-types-status/` describe a code base that has been replaced as a
whole, so their lists are not a list of open work.
