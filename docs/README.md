# NetAnvil-RS Documentation

## First Steps

A test that runs on this machine alone, with `netanvil-cli test`, needs nothing but a
target. A leader and its agents prove who they are with certificates. This is the way
from nothing to a leader with two agents, on one machine. Each agent needs a terminal
of its own, and the leader the URL of something that you may test:

```sh
netanvil-cli certs init
netanvil-cli agent --listen 127.0.0.1:9091 --cores 1
netanvil-cli agent --listen 127.0.0.1:9092 --cores 1
netanvil-cli leader --workers localhost:9091,localhost:9092 \
  --url http://localhost:8080 --rps 100 --duration 10s
```

[README](../README.md#distributed-mode) explains these commands, and how to do the
same with several machines. The manual pages in [man](../man/README.md) describe all
options.

## Current Design

- **[Architecture](architecture.md)** — The authoritative design document.
  Covers system architecture, core traits, data types, crate structure,
  extension points, and distributed integration analysis.
- **[Migration](migration.md)** — What has to be changed when upgrading.
- **[Roadmap](roadmap.md)** — What is done, being worked on, and open.

## Archived Documents

Prior design documents are preserved in `archive/` for historical reference.
These were written during early design exploration and contain ideas that
informed the current architecture, but the trait signatures, crate structure,
and runtime choices in them are **superseded** by `architecture.md`.

[Their status](archive/README.md) says for each design whether it was built.

- `archive/design/` — Original per-component design specs (sections 1-5)
- `archive/implementation/` — Original 20-crate implementation plan
- `archive/gaps/` — Gap analysis documents
- `archive/netanvil-types-status/` — Early netanvil-types implementation status
