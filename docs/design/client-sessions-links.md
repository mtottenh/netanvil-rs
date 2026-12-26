# Slow and distant clients, one link per connection

**Status:** addendum to [Simulated clients with sessions](client-sessions.md), section 6, for
decision. Nothing of it is built. It answers two questions: can the Linux kernel model a slow or
distant client, and can it do so for each connection by itself, not for a class that many
connections share?

**Yes, for each connection, in two steps.**

1. **With socket options, and no privileges for the tool.** `TCP_TX_DELAY` gives every connection
   a round trip of its own. First downloads agree with a really delayed link to 1 or 2 ms, and the
   server's TCP measures the round trip. An administrator has to put the queue `fq` on the device
   first, in the tool's own network namespace and after each start of the machine (section 4). A
   slow reader and `SO_MAX_PACING_RATE` give each connection its bandwidth. What is missing is
   the queue of a slow link, so the server sees no loss from it.
2. **With eBPF** (a helper with `CAP_BPF` and `CAP_NET_ADMIN`). Two small programs keep
   a link for each socket: delay, bandwidth in both directions, a queue of its own, loss. The
   server's congestion control then saw about the same windows, round trips and repeated packets
   as on a slow link made with `netem` and `tbf`.

Classes of `htb` or `tbf` with `netem` cannot do this: their connections share the bandwidth.

Everything marked *measured* ran on Linux 6.18, built as user-mode Linux in this session's
container: one CPU, client and server in network namespaces, `veth` devices, segmentation offload
off, server with Cubic unless noted. "Real link" means the reference: a router between both that
delays each direction by half the round trip with `netem` and limits the rate with `tbf` (3,200
bytes at once, then a queue of 200 ms). It is not a link of a real network.
The kernel's rules are *from the source* of 6.18. A list of what is *not tested* is at the end.

## 1. What the kernel offers for one connection

| Piece | Does | For | Needs | Since |
|---|---|---|---|---|
| `TCP_TX_DELAY` (socket option) | Every packet of the socket leaves later by a fixed time: SYN, data, ACK, FIN | One socket | `fq` on the device. No capability | 5.3 |
| `SO_MAX_PACING_RATE` (socket option) | Limits how fast the socket sends | One socket | Nothing (`fq`, or TCP paces by itself) | 3.13 |
| Reading slowly, with `SO_RCVBUF` | The window closes, so the server sends at the rate of the reader | One socket | Nothing | always |
| `SO_ATTACH_FILTER` with a random number | Drops a share of what arrives for the socket, before TCP sees it | One socket | Nothing | always |
| `SO_TXTIME` | Time of departure for each datagram (UDP) | One packet | `fq`. No capability with the monotonic clock in 6.18 (older kernels not checked) | 4.19 |
| eBPF on a cgroup, on the way out | Sets the time of departure, or drops. State for each socket (`BPF_MAP_TYPE_SK_STORAGE`) | One socket, any protocol | `CAP_BPF`, `CAP_NET_ADMIN`, `fq` | 5.2 |
| eBPF at `tc`, on the way in | Finds the socket of a packet, gives it a time (`bpf_skb_set_tstamp`) and sends it through an `ifb` device with `fq`, or drops it | One socket | The same | 5.18 |
| eBPF hook on `setsockopt` | The tool sets the link of a socket with an option of our own, without any privilege | One socket | Loaded with `CAP_BPF` and `CAP_NET_ADMIN` | 5.3 |
| `netem`, `tbf`, `htb` | Delay, rate, queue and loss for a device or a class | A class | Root | old |

`fq` is the only queue that sends the packets of a TCP socket at their time of departure (`etf`
and `taprio` do it for sockets with `SO_TXTIME` only). That time travels with the packet, so there
are no classes to set up and no limit on how many different links there are. What `fq` does limit
is the number of packets that wait (section 4). `htb` has at most 65,535 classes on a device, and
root has to make them and their filters: beforehand for a fixed set of ports, or as connections
open. A socket can name its class itself only with a capability (*from the source*).

*Measured* as a user without any capability: `TCP_TX_DELAY`, `SO_MAX_PACING_RATE`, the socket
filter and the option of our own (after root had loaded the programs) all worked; `SO_MARK` was
refused.

## 2. Step 1: socket options

**Delay.** The whole round trip is put on what the client sends. For a request and its response
this gives the same times as a link that delays both directions by half.

| *Measured*, first request on a connection | Real link | `TCP_TX_DELAY` |
|---|---|---|
| 100 ms: connect, 1 KB, 30 KB, 100 KB, 300 KB | 101, 101 to 106, 203 to 207, 303 to 308, 505 to 523 ms (621 once) | 101, 102 to 105, 203 to 205, 303 to 309, 504 to 519 ms |
| 300 ms: 30 KB, 300 KB | 603 to 606, 1,505 to 1,521 ms | 602 to 605, 1,507 to 1,522 ms |
| Round trip that the server's TCP measures (100 ms) | 100.2 to 100.5 ms | 100.2 to 100.5 ms |
| 1,000 connections one after another, 100 new a second and about 50 to 75 open at a time, each with a delay of its own from 10 to 500 ms: late by | | connect: median 0.4 ms, p99 8, worst 18. Request: median 6 ms, p99 35, worst 43 |

The last line says more about the test than about the kernel: the measuring program and the
server are in Python and share the one CPU. With no delay at all they were off by up to 5 ms, and
in other runs, next to other work, by hundreds of milliseconds. In such a run the reviewer
captured the packets at the server: the connection requests arrived on time (p99 1.2 ms, worst
2.7 ms).

Uploads over a delay of 300 ms: 300 KB took 1.60 s against 1.52 s (5 % more), and 1 MB 2.17 to 2.23
s against 2.15 to 2.48 s. With `fq`, TCP spreads what it sends over the round trip, as on any
machine with `fq`; with `fq nopacing` the reviewer measured 1.53 s for the 300 KB.

**Bandwidth.** Download: the tool hands data on only as fast as the link would, and the receive
buffer holds what the link's queue would. Upload: `SO_MAX_PACING_RATE`.

| *Measured* | Real link | Socket options |
|---|---|---|
| 300 KB and 1 MB down, 150 ms, 1.6 Mbit/s | 1.81 to 1.83 s, 5.44 to 5.49 s | 1.69 to 1.74 s, 5.24 to 5.29 s (4 to 7 % less) |
| The same, 600 ms, 5 Mbit/s | 3.15 s, 4.81 to 4.85 s | 3.13 s, 4.48 to 4.54 s |
| 300 KB and 1 MB up, 150 ms, 750 kbit/s | 3.47 s, 11.4 to 11.5 s | 3.33 s, 10.8 s (4 to 6 % less) |
| Eight connections at once, each 300 KB over its own 1.6 Mbit/s | 1.81 to 1.83 s (one alone) | 1.77 to 1.85 s each |
| The same eight in one class of 1.6 Mbit/s | 6.5 to 12.9 s | |
| The same eight in one class of 12.8 Mbit/s | 0.96 to 1.94 s | |
| What the server sees on the slow link | 59 to 74 repeated packets, round trips up to 340 ms | none repeated; held back by the client's window 55 to 87 % of the time |

**The receive buffer has to hold rate × (round trip + queue).** *Measured* with the rule of
today's `--bandwidth` (a buffer of 100 ms of data and a window of at most 50 ms of data; rebuilt
in the test client, not run in NetAnvil): about 50 % too slow at 150 ms (2.65 s and 8.0 to 8.4 s
for the downloads above), and 1.5 and 2.9 times too slow at 600 ms and 5 Mbit/s. So today's
`--bandwidth` gives less than it says when the target is far away. That is a fault of its own,
apart from sessions.

**Where step 1 is wrong.** A real slow link has a queue, and it drops packets when the server
sends a burst into it. The server then waits and repeats. With socket options nothing is dropped.
Over 6 links, 5 sizes and 3 requests on each connection (the second right after the first, the
third 50 ms later). A time counts as right if the median of three runs lies within 4 % of the
range of six runs on the real link. Where the real link itself varies, that range is wide (5.9 to
7.0 s in one case), and a median hides a single run that is far off:

| *Measured*: times that agree with the real link | First request | Second | Third |
|---|---|---|---|
| Model in the tool, as in the design's prototype | 26 of 30 | 20 of 30 | 24 of 30 |
| Socket options | 29 of 30 | 23 of 30 | 25 of 30 |
| eBPF link (step 2) | 29 of 30 | 29 of 30 | 28 of 30 |

The 13 misses of the socket options are all too fast: by 5 % on a first request, and by up to a
factor of 6 on a later one (300 KB at 600 ms and 5 Mbit/s: 1.08 s, where the real link takes 5.9 to
7.0 s; 30 KB over 400 kbit/s: 0.84 s against 2.9 s). There the server's burst overflows the queue
of the real link. The model in the tool misses in the same places, and is also 5 to 14 % too slow
on small requests over slow links: it does not know that a link lets a first few packets pass at
once. The design's own figure for it (81 of 90) came from another reference, a program of the
prototype that delays packets, so the two cannot be compared.

A first version of this table was wrong for later requests: the test server waited before it read
the next request. The reviewer found it; these figures are from a run with the server corrected.

**Loss** without privileges: a socket filter that drops 1 % of the incoming packets. *Measured*,
1 MB at 100 ms, 16 runs each: 0.8 to 7.9 s (median 2.4), against 1.0 to 5.8 s (median 3.2) with
`netem` on the router; the server repeated 6.7 and 7.2 packets a run. It drops what comes in,
ACKs included, so it cannot stand for the loss of uploaded data. With receive offload a "packet"
here is up to 64 KB (*from the source*, not measured).

## 3. Step 2: a link for each socket with eBPF

The state of a link is small: when its queue will be empty, for each direction. It lives in the
socket's own storage, so it needs no table and goes away with the socket.

```c
struct link { u32 delay_us, down_kbit, up_kbit, queue_ms, loss_ppm; u64 up_free, down_free; };

// When would this packet have left the link? 0 if the queue is full.
static u64 leaves(u64 *free, u64 now, u32 len, u32 kbit, u32 queue_ms) {
    u64 burst = BURST * 8000000ull / kbit;                 // time for the bytes that pass at once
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
  socket. Only sockets of the tool's cgroup are touched. `getsockopt` reads the drops.

That is 108 lines of C. This is the same state machine as in section 6 of the design, so the model
in the tool and the programs can share their rules and tests (section 6 here shows how).

| *Measured*: 3 MB down, 150 ms, 1.6 Mbit/s, queue 200 ms | Real link | eBPF link |
|---|---|---|
| Cubic: time; largest window; longest round trip; repeated packets | 16.03 s; 88 to 92; 341 ms; 66 to 74 | 15.97 to 16.12 s; 90 to 92; 348 ms; 75 |
| BBR: time; largest window; repeated | 16.33 to 16.41 s; 70 to 72; 46 | 16.42 to 16.48 s; 64 to 67; 36 |
| Reno: time; repeated | 16.06 to 16.15 s; 53 | 15.97 to 16.12 s; 52 |
| 300 KB (Cubic) | 1.82 s; 64 repeated | 1.87 to 1.88 s; 63 |
| Eight connections at once, each 300 KB over its own link | 1.81 to 1.83 s (one alone) | 1.82 to 1.92 s each |
| Four different links at once, 300 KB: 400 kbit/s 300 ms; 1.6 Mbit/s 150 ms; 5 Mbit/s 600 ms; 20 Mbit/s 30 ms | 6.53; 1.82; 3.15; 0.22 s (each alone) | 6.53; 1.84; 3.18; 0.21 s |
| 300 KB and 1 MB up, 150 ms, 750 kbit/s | 3.47 s, 11.4 to 11.5 s | 3.27 s, 10.9 s (5 to 6 % less). A full queue shows to the client's TCP at once, not as a lost packet |
| Loss of 1 %, 1 MB at 100 ms, 16 runs | 1.0 to 5.8 s, median 3.2; 7.2 repeated | 1.0 to 6.0 s, median 2.0; 6.8 repeated |

The 4 misses of the eBPF link in the table of section 2 are all on slow links, and they repeat in
every run: the program's queue is not quite the queue of `tbf`. The worst has a queue of only ten
packets (100 KB over 400 kbit/s: 3.73 s against 2.33 s, and 2.83 s for the second request). The
other two are 9 and 10 % too fast. So "the same as a real link" holds for Cubic and Reno on the
link of the table above, about so for BBR, and not for very short queues.

**Cost.** *Measured* on this container's own kernel (6.18, which compiles eBPF to machine code):
186 ns for each packet out and 274 ns for each packet in, counted by the kernel. The hook costs
about 0.5 µs on every `setsockopt` and `getsockopt` of the tool. The cost of `fq`, of the `ifb`
device and of `TCP_TX_DELAY` is *not measured*: this kernel has no `fq`, and user-mode Linux has
one CPU and only interprets eBPF.

**More than one core.** As measured above, every incoming packet of every core passes the one
queue of the `ifb` device: one lock, and one task that hands the packets on (*from the source*).
That goes against NetAnvil's rule that workers share nothing. There are two ways around it, both
*measured* on one CPU only, so they show that the times stay right, not that it scales:

| 150 ms, 1.6 Mbit/s, queue 200 ms | Real link | `ifb`, one queue | `ifb`, four queues | No queue for incoming packets |
|---|---|---|---|---|
| 3 MB down, Cubic: time; repeated | 16.03 to 16.04 s; 66 to 74 | 15.97 to 16.12 s; 75 | 16.06 to 16.08 s; 72 | 16.05 to 16.08 s; 62 to 75 |
| Largest window; round trip the server measures | 88 to 92; 341 ms | 90 to 92; 348 ms | 88; 349 ms | 93; 340 to 348 ms |
| BBR: time; repeated | 16.33 to 16.41 s; 46 | 16.42 to 16.48 s; 36 | | 16.39 to 16.42 s; 44 |
| Reno: time; repeated | 16.06 to 16.15 s; 53 | 15.97 to 16.12 s; 52 | | 16.22 to 16.24 s; 39 |
| 300 KB, eight at once, each with its own link | 1.81 to 1.83 s alone | 1.82 to 1.92 s | | 1.88 to 1.96 s |
| Times right, of 90 (section 2): first, second, third request | | 29, 29, 28 | | 30, 24, 24 |

1. **An `ifb` device with a queue for each core**, each with an `fq` of its own (`ip link add ifb0
   numtxqueues N type ifb`, then `mq`). The programs do not change. The kernel picks the queue
   from the queue of the card that the packet came in on, or from a hash of the connection, so
   one connection stays on one queue: four connections used three of the four queues.
2. **No queue for incoming packets at all.** The program never holds a packet. It only works out
   when the link would have delivered it, drops it if the link's queue were full, and lets it
   pass. The ACK that answers it then leaves that much later, through the `fq` of the real
   device, which has a queue for each core anyway. So the server sees the slow link, though the
   data is at the client early. The tool asks with `getsockopt` when the link would have
   delivered the last packet, and counts the response as complete then. There is no `ifb`
   device, and nothing waits that is charged to nobody. The time to the first byte is not
   corrected this way.

The second way is a first attempt and less exact on later requests of a connection over a slow link:
up to twice too slow (100 KB as second request: 1.35 s against 0.67 to 0.70 s). Two changes, alone
and together, gave 76 to 82 of 90: an ACK that waits for exactly the packet it answers, and the
client's merging of selective ACKs turned off. One cause is that a burst which arrives at once makes
the client's TCP acknowledge differently than when the packets arrive one by one; I have not found
all of it.

**Who may set a link, and what it can cost others** (*from the source* and the programs, not
tested). Any process in the cgroup can give its own sockets any link; delay and loss hurt only
that socket. But packets that wait on the `ifb` device are charged to nobody, and its limit is
shared: one user can fill it for the others and hold kernel memory up to that limit (not so
without a queue for incoming packets, see above). The program
on the device looks up a socket for every incoming TCP packet of the device, not only the tool's.
So the cgroup should hold NetAnvil alone, its values need bounds in the program, and a machine
shared with strangers is the wrong place for it.

## 4. Traps, each found by measuring

1. **Without `fq`, `TCP_TX_DELAY` does nothing, and says nothing.** With no queue, `fq_codel` or
   `pfifo_fast`, a connection with 100 ms took 0.3 to 0.5 ms. Many systems use `fq_codel` by default
   (from memory, not checked), and the `veth` devices of containers have no queue at all. The tool
   has to check before the test and name the command: read the device's queue, and compare the round
   trip of a first connection (`TCP_INFO`) with the delay it asked for.
2. **`fq` as it comes drops packets of delayed connections.** A connection may have 100 packets
   waiting (`flow_limit`). The ACKs of a larger flight were dropped (512 in two downloads of 3 MB
   at 300 ms, one of which took 3.18 s, not 2.84 s), and a 1 MB upload took 2.6 to 2.7 s, not 2.2
   s. All connections together may have 10,000 waiting (`limit`): about packets per second ×
   delay, so 20,000 new connections a second with 300 ms need over 18,000 for their first packets
   alone, and a dropped one comes back after 1 s. Every measurement here ran with `flow_limit
   10000 limit 1000000`, and nothing was dropped. Above 100 new connections a second nothing was
   tested. Packets more than 10 s ahead are dropped as well (`horizon`).
3. **`fq` has to be where the tool is.** The time of departure does not survive the way into
   another network namespace or through a router (*from the source*). In a container, `fq` has to
   be on the container's own device, which takes `CAP_NET_ADMIN` there; on a card with several
   queues each needs it. It then paces all TCP of that device. The first use of `TCP_TX_DELAY`
   also switches on a check for all TCP sockets of the machine, which stays on.
4. **A delay must not be made by eBPF for TCP.** TCP limits what a socket may have waiting below
   it, and knows only about `TCP_TX_DELAY`. A 300 KB upload at 300 ms took 15.6 s with the delay
   from the program, 1.60 s with `TCP_TX_DELAY`, 1.52 s on the real link. So: delay by the socket
   option, queue and loss by the programs.
5. **All the delay on one side changes the client's receive window a little.** A second 300 KB
   download on the same connection took one round trip (104 ms) in about half of 26 runs, where
   the real link took two (204 ms), and once three. First requests are not affected.
6. **A server on the same machine is not a fair target.** Its packets that wait in the client's
   queue still count against its own socket, so its window stopped at 50 and nothing was dropped.
   Through a router it behaved as on the real link; I expect the same from another machine.
   NetAnvil's own tests use servers on the loopback device, so tests of step 2 need a namespace with
   a router.
7. **The data has already crossed the wire.** On the way in, the programs hold or drop what the
   network card has received. The real network carries the full load, and each connection can hold
   up to rate × queue in memory.

## 5. What I recommend

| | Nothing set up | An administrator has set up `fq` | A helper has loaded eBPF as well |
|---|---|---|---|
| Round trip | Model in the tool | **`TCP_TX_DELAY`** | `TCP_TX_DELAY` |
| Bandwidth | Slow reader with the right buffer, `SO_MAX_PACING_RATE` | the same | **A link with its queue for each socket** |
| Loss | Socket filter | the same | In the programs |
| The server's TCP sees | A near neighbour that reads slowly | The round trip | Round trip, queue and loss |
| Times right, of 90 (section 2) | 70 (model) | 77 | 86 |

1. **Use the kernel's delay wherever `fq` is there**, and say in the report which way was used. It
   is one option per connection in the code, is right to 1 or 2 ms for a first download, and
   removes the weak point that the design names: a server that sees every client next door. Where
   `fq` is missing, the model in the tool stays, with a line in the report. **First measure it at
   NetAnvil's rates and on several cores** (20,000 requests a second for each core): that was not
   possible here, and the size of `fq`'s queue depends on it (trap 2).
2. **Fix the buffer of the slow reader** to rate × (round trip + queue), also for today's
   `--bandwidth`.
3. **Build the eBPF link as an option of stage 4**, next to source addresses, which need
   privileges too. A helper with the two capabilities sets it up (programs, `ifb` device, `fq`)
   and stays (section 6); tests then run without privileges. The tool never needs it to run.
   Start with an `ifb` queue for each core, which keeps the times of the table in section 2, and
   measure it on a machine with several cores. If that does not scale, the way without a queue
   is there, and needs more work on later requests.
4. The link stays one state machine with one set of tests, in one crate for the model and the
   programs (section 6).

Decision 4 and section 6 of the design are changed with this addendum. Before, they said that the
kernel needs root and only delays what the tool sends. Both are wrong for a single connection.

**Questions for you**

- A. May a test with `rtt` ask for `fq` on the device (set by root after each start of the machine,
  section 4), and fall back to the model with a warning? Or should it refuse without `fq`, so that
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
- More than about 75 delayed connections at once or 100 new ones a second, and the cost of `fq`
  and of `TCP_TX_DELAY` at NetAnvil's rates.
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
