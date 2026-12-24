//! What a request costs in memory does not depend on the size of its payload.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use netanvil_redis::{RedisExecutor, SimpleRedisGenerator};
use netanvil_tcp::{SimpleTcpGenerator, TcpExecutor, TcpFraming, TcpTestMode};
use netanvil_types::{RequestContext, RequestExecutor, RequestGenerator};
use netanvil_udp::{SimpleUdpGenerator, UdpConfig, UdpExecutor, UdpMatching};

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// Adds up what each thread allocates, no matter when it is freed.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn count(bytes: usize) {
    ALLOCATED.set(ALLOCATED.get() + bytes);
}

// SAFETY: everything is left to `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        System.dealloc(memory, layout)
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        System.realloc(memory, layout, size)
    }
}

const TIMEOUT: Duration = Duration::from_secs(30);

const PAYLOAD: usize = 60_000;

/// A request takes about 2 kB here. New memory for the payload is far more.
const LIMIT: usize = 10_000;

fn serve(answer: impl Fn(TcpStream) + Send + Copy + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            std::thread::spawn(move || answer(stream.unwrap()));
        }
    });
    addr
}

fn tcp_echo() -> SocketAddr {
    serve(|mut stream| {
        let mut buf = vec![0; 1 << 16];
        while let Ok(n @ 1..) = stream.read(&mut buf) {
            if stream.write_all(&buf[..n]).is_err() {
                return;
            }
        }
    })
}

/// Answers each `size` bytes with `reply`.
fn replies_with(size: usize, reply: Vec<u8>) -> SocketAddr {
    let reply: &'static [u8] = reply.leak();
    serve(move |mut stream| {
        let mut request = vec![0; size];
        while stream.read_exact(&mut request).is_ok() {
            if stream.write_all(reply).is_err() {
                return;
            }
        }
    })
}

fn udp_echo() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = vec![0; 1 << 16];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            let _ = socket.send_to(&buf[..n], peer);
        }
    });
    addr
}

/// Run requests one after the other, and count what those after the first few
/// allocate.
#[track_caller]
fn check<G, E>(name: &str, generator: G, executor: E)
where
    G: RequestGenerator,
    E: RequestExecutor<Spec = G::Spec>,
{
    check_below(LIMIT, name, generator, executor);
}

#[track_caller]
fn check_below<G, E>(limit: usize, name: &str, mut generator: G, executor: E)
where
    G: RequestGenerator,
    E: RequestExecutor<Spec = G::Spec>,
{
    let requests = 50;
    let run = async {
        let mut before = 0;
        for request_id in 0..requests + 5 {
            if request_id == 5 {
                before = ALLOCATED.get();
            }
            let now = Instant::now();
            let context = RequestContext {
                request_id,
                intended_time: now,
                sent_time: now,
                actual_time: now,
                dispatch_time: now,
                core_id: 0,
                is_sampled: false,
                session_id: None,
            };
            let spec = generator.generate(&context).unwrap();
            let error = executor.execute(&spec, &context).await.error;
            assert!(error.is_none(), "{name}: {error:?}");
        }
        (ALLOCATED.get() - before) / requests as usize
    };
    let each = compio::runtime::Runtime::new().unwrap().block_on(run);
    assert!(each < limit, "{name}: {each} bytes per request");
}

#[test]
fn requests_allocate_no_memory_for_their_payload() {
    let payload = vec![b'x'; PAYLOAD];
    for framing in [
        TcpFraming::Raw,
        TcpFraming::LengthPrefixed { width: 4 },
        TcpFraming::Delimiter(b"\r\n".to_vec()),
        TcpFraming::FixedSize(PAYLOAD + 10_000),
    ] {
        let name = format!("tcp {framing}");
        let generator = SimpleTcpGenerator::new(vec![tcp_echo()], payload.clone(), framing, true);
        check(&name, generator, TcpExecutor::new());
    }

    let server = netanvil_test_servers::tcp::start_tcp_echo();
    for mode in [TcpTestMode::RR, TcpTestMode::Sink] {
        let generator =
            SimpleTcpGenerator::new(vec![server.addr], payload.clone(), TcpFraming::Raw, true)
                .with_mode(mode)
                .with_request_size(u16::MAX)
                .with_response_size(PAYLOAD as u32);
        check(&format!("tcp {mode}"), generator, TcpExecutor::new());
    }

    for matching in [UdpMatching::Raw, UdpMatching::Sequenced] {
        let executor = UdpExecutor::with_config(UdpConfig {
            matching,
            ..Default::default()
        });
        let generator = SimpleUdpGenerator::new(vec![udp_echo()], payload.clone(), true);
        check(&format!("udp {matching:?}"), generator, executor);
    }

    // Far larger than what is read at once. Every read costs some hundred bytes.
    let long = vec![b'x'; 1 << 20];
    let limit = long.len() / 20;
    let prefixed = [&(long.len() as u32).to_be_bytes()[..], &long].concat();
    let delimited = [&long[..], b"\r\n"].concat();
    for (framing, reply) in [
        (TcpFraming::LengthPrefixed { width: 4 }, prefixed),
        (TcpFraming::Delimiter(b"\r\n".to_vec()), delimited),
    ] {
        let name = format!("tcp {framing}, long reply");
        let request = match framing {
            TcpFraming::Delimiter(_) => 6,
            _ => 8,
        };
        let servers = vec![replies_with(request, reply)];
        let generator = SimpleTcpGenerator::new(servers, "ping", framing, true);
        check_below(limit, &name, generator, TcpExecutor::new());
    }

    let value = String::from_utf8(payload).unwrap();
    let args = vec!["key".to_string(), value.clone()];
    let set = format!("*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n${PAYLOAD}\r\n{value}\r\n");
    let server = replies_with(set.len(), b"+OK\r\n".to_vec());
    let generator = SimpleRedisGenerator::new(vec![server], "SET".into(), args);
    check("redis SET", generator, RedisExecutor::new(TIMEOUT));

    let get = "*2\r\n$3\r\nGET\r\n$3\r\nkey\r\n";
    let server = replies_with(get.len(), format!("${PAYLOAD}\r\n{value}\r\n").into());
    let generator = SimpleRedisGenerator::new(vec![server], "GET".into(), vec!["key".into()]);
    check("redis GET", generator, RedisExecutor::new(TIMEOUT));
}
