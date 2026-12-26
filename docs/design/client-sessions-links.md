# Slow and distant clients, one link per connection

**Status:** addendum to [Simulated clients with sessions](client-sessions.md), section 6, for
decision. Nothing of it is built. It answers two questions: can the Linux kernel model a slow or
distant client, and can it do so for each connection by itself, not for a class that many
connections share?

**Yes, for each connection, in two steps.**

1. **Without privileges, with socket options.** `TCP_TX_DELAY` gives every connection a round trip
   of its own. The times agree with a really delayed link to about 1 ms, and the server's TCP
   measures the round trip. The device needs the queue `fq`: one command of an administrator,
   after each start of the machine. A slow reader and `SO_MAX_PACING_RATE` give each connection
   its bandwidth. What is missing is the queue of a slow link, so the server never sees loss.
2. **With eBPF** (`CAP_BPF` and `CAP_NET_ADMIN`, or a set-up by root once). Two small programs keep
   a link for each socket: delay, bandwidth in both directions, a queue of its own, loss. The
   server's congestion control then saw the same windows, round trips and repeated packets as on a
   real slow link.

Classes of `htb` or `tbf` with `netem` cannot do this: their connections share the bandwidth.

Everything marked *measured* ran on Linux 6.18, built as user-mode Linux in this session's
container: one CPU, client and server in network namespaces, `veth` devices, segmentation offload
off, server with Cubic unless noted. "Real link" means a router between both that delays each
direction by half the round trip with `netem` and limits the rate with `tbf` and a queue of 200 ms.
The kernel's rules are *from the source* of 6.18. A list of what is *not tested* is at the end.

## 1. What the kernel offers for one connection

| Piece | Does | For | Needs | Since |
|---|---|---|---|---|
| `TCP_TX_DELAY` (socket option) | Every packet of the socket leaves later by a fixed time: SYN, data, ACK, FIN | One socket | `fq` on the device. No capability | 5.3 |
| `SO_MAX_PACING_RATE` (socket option) | Limits how fast the socket sends | One socket | Nothing (`fq`, or TCP paces by itself) | 3.13 |
| Reading slowly, with `SO_RCVBUF` | The window closes, so the server sends at the rate of the reader | One socket | Nothing | always |
| `SO_ATTACH_FILTER` with a random number | Drops a share of what arrives for the socket, before TCP sees it | One socket | Nothing | always |
| `SO_TXTIME` | Time of departure for each datagram (UDP) | One packet | `fq`. No capability with the monotonic clock | 4.19 |
| eBPF on a cgroup, on the way out | Sets the time of departure, or drops. State for each socket (`BPF_MAP_TYPE_SK_STORAGE`) | One socket, any protocol | `CAP_BPF`, `CAP_NET_ADMIN`, `fq` | 5.2 |
| eBPF at `tc`, on the way in | Finds the socket of a packet, gives it a time (`bpf_skb_set_tstamp`) and sends it through an `ifb` device with `fq`, or drops it | One socket | The same | 5.18 |
| eBPF hook on `setsockopt` | The tool sets the link of a socket with an option of our own, without any privilege | One socket | Loaded once with `CAP_BPF` | 5.3 |
| `netem`, `tbf`, `htb` | Delay, rate, queue and loss for a device or a class | A class | Root | old |

`fq` is the only queue that sends each packet at its time of departure. That time travels with the
packet, so there is no class and no limit on their number. `htb` has at most 65,535 classes on a
device, each needs commands of root when the connection opens, and choosing a class from the socket
(`SO_PRIORITY`, `SO_MARK`) needs a capability again (*from the source*).

*Measured* as a user without any capability: `TCP_TX_DELAY`, `SO_MAX_PACING_RATE`, the socket
filter and the option of our own (after root had loaded the programs) all worked; `SO_MARK` was
refused.

## 2. Step 1: socket options

**Delay.** The whole round trip is put on what the client sends. For a request and its response
this gives the same times as a link that delays both directions by half.

| *Measured*, first request on a connection | Real link | `TCP_TX_DELAY` |
|---|---|---|
| 100 ms: connect, 1 KB, 30 KB, 100 KB, 300 KB | 101, 103, 204 to 206, 305 to 306, 505 to 523 ms | 101, 103, 204, 307, 505 ms |
| 300 ms: 30 KB, 300 KB | 604, 1,514 to 1,520 ms | 603, 1,518 ms |
| Round trip that the server's TCP measures (100 ms) | 100.2 to 100.5 ms | 100.2 to 100.5 ms |
| 1,000 connections, each with a delay of its own from 10 to 500 ms, 100 new a second: connect is late by | | median 0.4 ms, p99 8 ms, worst 18 ms |

The last line ran with the measuring program and the server on the same single CPU; with no delay
at all it was off by up to 2.5 ms.

**Bandwidth.** Download: the tool hands data on only as fast as the link would, and the receive
buffer holds what the link's queue would. Upload: `SO_MAX_PACING_RATE`.

| *Measured* | Real link | Socket options |
|---|---|---|
| 300 KB and 1 MB down, 150 ms, 1.6 Mbit/s | 1.82 s, 5.44 to 5.49 s | 1.69 to 1.73 s, 5.24 to 5.29 s (4 to 6 % less) |
| The same, 600 ms, 5 Mbit/s | 3.15 s, 4.81 to 4.85 s | 3.13 s, 4.48 to 4.54 s |
| 300 KB and 1 MB up, 150 ms, 750 kbit/s | 3.47 s, 11.4 to 11.5 s | 3.33 s, 10.8 s (4 to 6 % less) |
| Eight connections at once, each 300 KB over its own 1.6 Mbit/s | 1.81 to 1.83 s (one alone) | 1.77 to 1.85 s each |
| The same eight in one class of 1.6 Mbit/s | 6.5 to 12.9 s | |
| The same eight in one class of 12.8 Mbit/s | 0.96 to 1.94 s | |
| What the server sees on the slow link | 59 to 74 repeated packets, round trips up to 340 ms | none repeated; held back by the client's window 55 to 87 % of the time |

**The receive buffer has to hold rate × (round trip + queue).** *Measured* with the rule of
today's `--bandwidth` (100 ms of data, at most 64 KB; rebuilt in the test client, not run in
NetAnvil): 25 to 30 % too slow at 150 ms, and 1.5 to 2.6 times too slow at 600 ms and 5 Mbit/s.
So today's `--bandwidth` gives less than it says when the target is far away. That is a fault of
its own, apart from sessions.

**Where step 1 is wrong.** A real slow link has a queue, and it drops packets when the server
sends a burst into it. The server then waits and repeats. With socket options nothing is dropped.
Over 6 links, 5 sizes and 3 requests on each connection (the second right after the first, the
third 50 ms later), with a time counted as right if it is within 4 % of what the real link gave in
six runs:

| *Measured*: times that agree with the real link | First request | Second | Third |
|---|---|---|---|
| Model in the tool, as in the design's prototype | 25 of 30 | 13 of 30 | 22 of 30 |
| Socket options | 28 of 30 | 15 of 30 | 23 of 30 |
| eBPF link (step 2) | 29 of 30 | 27 of 30 | 27 of 30 |

The misses of the socket options are all too fast: by 4 to 5 % on a first request, and by up to a
factor of 6 on a later one (30 KB over 400 kbit/s: 0.84 s, where the real link takes 3.0 s because
the server's burst overflows the queue). The model in the tool misses in the same places, and is
also 4 to 14 % too slow on small first requests over slow links: it does not know that a link lets
a first few packets pass at once. The design's own figure for it (81 of 90) came from another
comparison, with a pause of 1 s before the third request and no such allowance on the real link.

**Loss** without privileges: a socket filter that drops 1 % of the incoming packets. *Measured*,
1 MB at 100 ms, 16 runs each: 0.8 to 7.9 s (median 2.4), against 1.0 to 5.8 s (median 3.2) with
`netem` on the router; the server repeated 6.7 and 7.2 packets a run. With receive offload a
"packet" here is up to 64 KB (*from the source*, not measured).

## 3. Step 2: a link for each socket with eBPF

The state of a link is small: when its queue will be empty, for each direction. It lives in the
socket's own storage, so it needs no table and goes away with the socket.

```c
struct link { u32 delay_us, down_kbit, up_kbit, queue_ms, loss_ppm; u64 up_free, down_free; };

// When would this packet have left the link? 0 if the queue is full.
static u64 leaves(u64 *free, u64 now, u32 len, u32 kbit, u32 queue_ms) {
  u64 burst = BURST * 8000000ull / kbit;                 // bytes that pass at once after a pause
  u64 start = *free + burst > now ? *free : now - burst;
  u64 done = start + len * 8000000ull / kbit;
  if (done > now && done - now > queue_ms * 1000000ull) return 0;
  *free = done;
  return done > now ? done : now;
}
```

- **Out** (cgroup program): `leaves` for the uplink, then the packet's time of departure. `fq`
  holds it until then.
- **In** (`tc` program on the device): find the socket (`bpf_sk_lookup_tcp`), drop by chance
  (loss), then `leaves` for the downlink: drop if the queue is full, else give the packet its time
  and send it through an `ifb` device with `fq`.
- **Setting it** (hook on `setsockopt`): the tool calls `setsockopt(fd, SOL_LINK, …)` on its own
  socket. Only sockets of the tool's cgroup are touched. A second option reads the drops.

That is 108 lines of C. This is the same state machine as in section 6 of the design, so the model
in the tool and the programs can share their rules and tests (section 6 here shows how).

| *Measured*: 3 MB down, 150 ms, 1.6 Mbit/s, queue 200 ms | Real link | eBPF link |
|---|---|---|
| Cubic: time; largest window; longest round trip; repeated packets | 16.03 s; 88 to 92; 341 ms; 66 to 74 | 15.97 to 16.12 s; 90 to 92; 348 ms; 75 |
| BBR: time; repeated | 16.33 to 16.40 s; 46 | 16.42 to 16.48 s; 36 |
| Reno: time; repeated | 16.06 to 16.15 s; 53 | 15.97 to 16.12 s; 52 |
| 300 KB (Cubic) | 1.82 s; 64 repeated | 1.87 to 1.88 s; 63 |
| Eight connections at once, each 300 KB over its own link | 1.81 to 1.83 s (one alone) | 1.82 to 1.92 s each |
| Four different links at once, 300 KB: 400 kbit/s 300 ms; 1.6 Mbit/s 150 ms; 5 Mbit/s 600 ms; 20 Mbit/s 30 ms | 6.53; 1.82; 3.15; 0.22 s (each alone) | 6.53; 1.84; 3.18; 0.21 s |
| 1 MB up, 150 ms, 750 kbit/s | 11.4 to 11.5 s | 10.9 s. A full queue shows to the client's TCP at once, not as a lost packet |
| Loss of 1 %, 1 MB at 100 ms, 16 runs | 1.0 to 5.8 s, median 3.2; 7.2 repeated | 1.0 to 6.0 s, median 2.0; 6.8 repeated |

The 7 misses of the eBPF link in the table of section 2: three on links with delay only, where a
repeated request took one round trip less or more (the real link itself varied between one and three
there), and four on slow links, the worst with a queue of only ten packets (100 KB over 400 kbit/s:
3.7 s against 2.3 s). Which packets such a queue drops is decided by microseconds.

**Cost.** *Measured* on this container's own kernel (6.18, with the compiler for eBPF): 186 ns for
each packet out and 274 ns for each packet in, counted by the kernel. The hook costs about 0.5 µs
on every `setsockopt` of the tool. The cost of `fq`, of the `ifb` device and of `TCP_TX_DELAY` is
*not measured*: this kernel has no `fq`, and user-mode Linux has one CPU and no compiler for eBPF.

## 4. Traps, each found by measuring

1. **Without `fq`, `TCP_TX_DELAY` does nothing, and says nothing.** With no queue, `fq_codel` or
   `pfifo_fast`, a connection with 100 ms took 0.3 to 0.5 ms. Many systems use `fq_codel` by default
   (from memory, not checked), and the `veth` devices of containers have no queue at all. The tool
   has to check before the test and name the command: read the device's queue, and compare the round
   trip of a first connection (`TCP_INFO`) with the delay it asked for.
2. **`fq` as it comes drops packets of a delayed connection.** A connection may have 100 packets
   waiting (`flow_limit`). The ACKs of a larger flight were dropped (up to 512 on a 3 MB download
   at 300 ms, which then took 3.18 s once, not 2.84 s), and a 1 MB upload took 22 % longer. With
   `flow_limit 10000` nothing was dropped. Packets more than 10 s ahead are dropped as well
   (`horizon`).
3. **A delay must not be made by eBPF for TCP.** TCP limits what a socket may have waiting below
   it, and knows only about `TCP_TX_DELAY`. A 300 KB upload at 300 ms took 15.6 s with the delay
   from the program, 1.60 s with `TCP_TX_DELAY`, 1.52 s on the real link. So: delay by the socket
   option, queue and loss by the programs.
4. **All the delay on one side changes the client's receive window a little.** A second 300 KB
   download on the same connection took one round trip (104 ms) in about half of 26 runs, where
   the real link always took two (204 ms). First requests are not affected.
5. **A server on the same machine is not a fair target.** Its packets that wait in the client's
   queue still count against its own socket, so its window stopped at 50 and nothing was dropped.
   Through a router, or from another machine, it behaved as on the real link. NetAnvil's own tests
   use servers on the loopback device, so tests of step 2 need a namespace with a router.
6. **The data has already crossed the wire.** On the way in, the programs hold or drop what the
   network card has received. The real network carries the full load, and each connection can hold
   up to rate × queue in memory.

## 5. What I recommend

| | Without privileges | With `fq` on the device | With eBPF as well |
|---|---|---|---|
| Round trip | Model in the tool | **`TCP_TX_DELAY`** | `TCP_TX_DELAY` |
| Bandwidth | Slow reader with the right buffer, `SO_MAX_PACING_RATE` | the same | **A link with its queue for each socket** |
| Loss | Socket filter | the same | In the programs |
| The server's TCP sees | A near neighbour that reads slowly | The round trip | Round trip, queue and loss |
| Times right, of 90 (section 2) | 60 (model) | 66 | 83 |

1. **Use the kernel's delay wherever `fq` is there**, and say in the report which way was used. It
   costs one option per connection, is right to a millisecond, and removes the weak point that the
   design names: a server that sees every client next door. Where `fq` is missing, the model in
   the tool stays, with a line in the report.
2. **Fix the buffer of the slow reader** to rate × (round trip + queue), also for today's
   `--bandwidth`.
3. **Build the eBPF link as an option of stage 4**, next to source addresses, which need
   privileges too. A helper with the two capabilities sets it up (programs, `ifb` device, `fq`)
   and stays (section 6); tests then run without privileges. The tool never needs it to run.
4. The link stays one state machine with one set of tests, in Rust for the model and in C for the
   programs.

This changes decision 4 and section 6 of the design: they said that the kernel needs root and
only delays what the tool sends. Both are wrong for a single connection.

**Questions for you**

- A. May a test with `rtt` ask for `fq` on the device (one command of root, once per start of the
  machine), and fall back to the model with a warning? Or should it refuse without `fq`, so that
  there is only one meaning of `rtt`?
- B. Do you want the eBPF link at all? It brings aya into the tool, a compiled program into the
  repository, and nightly Rust into one job of CI (section 6). All helpers that the programs call
  are open to any licence (*from the source*), so the program can be MIT like NetAnvil.
- C. Is Linux 5.18 as the oldest kernel for the eBPF link, and 5.3 for the delay, acceptable?

## 6. The eBPF link in Rust, with aya

**It works.** I wrote the programs of section 3 again in Rust with
[aya](https://github.com/aya-rs/aya), loaded them with a loader made with aya, and ran the tests
again on Linux 6.18. *Measured*:

| | Programs in C, `libbpf` loader | Programs in Rust, aya loader | Programs in C, aya loader |
|---|---|---|---|
| 3 MB down, 150 ms, 1.6 Mbit/s: time; repeated packets | 15.97 to 16.12 s; 75 | 16.03 to 16.04 s; 75 | 16.03 to 16.04 s; 65 to 72 |
| 300 KB, the same link | 1.87 to 1.88 s | 1.83 to 1.90 s | 1.83 to 1.90 s |
| Eight connections at once, each with its own link | 1.82 to 1.92 s | 1.83 to 1.98 s | 1.84 to 1.93 s |
| Used by a user without capabilities | yes | yes | yes |
| Cost for a packet out; in (this container's kernel) | 186; 274 ns | 188; 297 ns | 211; 287 ns |
| Lines; size of the object without debug data | 108; 28 KB with it | 187 and 20 shared; 17 KB | |

**What it takes**

| Part | Crate | Rust | Brings in | Licence |
|---|---|---|---|---|
| Loader, in the tool | `aya` 0.14.0 | 1.87 or later: *built* with 1.89 | Rust only: no `libbpf`, `libelf` or `clang`. Three crates that NetAnvil does not have yet (`aya`, `aya-obj`, `assert_matches`) and a second version of `foldhash` | MIT or Apache-2.0; `foldhash`: Zlib |
| Programs, for the kernel | `aya-ebpf` 0.2.1 | **Nightly**, as `core` has to be built for the eBPF target | `bpf-linker`, a program of 104 MB that is downloaded, or built against LLVM 23 | MIT or Apache-2.0 |

A build takes 15 s. All three kinds of program and the map that we need are there.

**What went wrong on the way**

1. **A division made the kernel refuse the program.** Rust adds a branch that panics on a division
   by zero, and such a branch has no end that the kernel accepts ("last insn is not an exit or
   jmp"). `checked_div` cured it. The same goes for an index or anything else that can panic, and
   nothing warns at build time: only loading shows it.
2. **The map of a socket has no safe use in our kinds of program.** aya's methods for it take the
   context of one other kind only, so the programs call the kernel's helper themselves. With the
   raw pointers of each context, most of the code is `unsafe`. Rust does not make these programs
   safer than C; the kernel's verifier checks both.
3. **aya 0.14 cannot leave the programs behind.** It can pin the link of the device (from its
   source, not run), but not those of the cgroup: that did not compile. The loader in C of section 3
   left them attached when it ended. With aya the process that loaded them has to stay: NetAnvil
   itself, started with the two capabilities, or a small helper. "Root sets it up once and leaves"
   needs a change in aya or a call of our own.
4. **A C object needs one name changed**: aya knows the section `classifier`, not `tc`.

**The reason to write them in Rust** is the rule of the queue (`leaves`, section 3). I put it into
a crate without `std` of 20 lines. The programs use it, and so can the model in the tool; ordinary
unit tests on stable Rust check it (three passed). One rule and one set of tests for both, as
section 6 of the design asks.

**How I would build it**

- A crate for the rule (`no_std`, stable), a crate for the programs (nightly, outside the default
  members, as the Lua 5.4 and JavaScript plugins are), and the loader behind a feature of the
  tool.
- The compiled object, 17 KB, is kept in the repository, so that nobody needs nightly to build
  NetAnvil, and its minimum of Rust 1.89 holds. An eighth job of CI builds it again and runs the
  tests of section 3 in a network namespace (not tried on GitHub's machines).
- Building twice in one directory gave the same file; in another directory it did not (paths are
  in it). So that job compares behaviour, not bytes, unless paths are mapped (not tried).

## 7. Not tested

- A real network card: several queues, receive and segmentation offload, a device above another
  (bridge, VLAN, bond). On a card with several queues each needs `fq`.
- More than one CPU. The programs change a socket's state without a lock; that needs one
  (`bpf_spin_lock`) before it runs on several cores.
- More than 1,000 delayed connections at once, and the cost of `fq` with 100,000 of them.
- IPv6 (the program for incoming packets reads IPv4 only), UDP with `SO_TXTIME` or the programs,
  TLS, HTTP/2, a connection of NetAnvil itself. The test client was a small Python program.
- Jitter. `TCP_TX_DELAY` can be changed while a connection lives; the programs could vary each
  packet.
- An eBPF queue (`sch_bpf`, since 6.16) in place of `ifb` with `fq`: user-mode Linux cannot run it.
- With aya: kernels before 6.6, where it attaches to the device in the older way; `aya-build`,
  which builds the programs from a build script; the loader inside NetAnvil.
- Kernels other than 6.18. The versions in section 1 are those where the pieces first appear in
  the source.
- The scripts and programs of these measurements are in this session's scratch directory only. I
  can add them to the prototype's branch if you want them kept.
