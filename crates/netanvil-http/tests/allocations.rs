//! What a request costs in memory does not depend on the size of its body.
//!
//! In a binary of its own because it replaces the allocator.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;

use common::*;
use http::{Method, Response};
use http_body_util::BodyExt;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::HttpRequestSpec;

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

/// Too large for one write.
const BODY: usize = 100_000;

/// Send uploads one after the other. Returns what each of those after the first
/// few allocates.
fn allocated(executor: HttpConfig, url: String) -> usize {
    let requests = 50;
    let spec = HttpRequestSpec {
        method: Method::POST,
        body: Some(vec![b'x'; BODY].into()),
        ..get(url)
    };
    block_on(async {
        let executor = HttpExecutor::with_config(executor);
        let mut before = 0;
        for i in 0..requests + 5 {
            if i == 5 {
                before = ALLOCATED.get();
            }
            assert_ok(&send(&executor, spec.clone()).await);
        }
        (ALLOCATED.get() - before) / requests
    })
}

#[test]
fn bodies_are_not_copied() {
    let server = raw_server(|_, mut stream| {
        while read_request(&stream).is_some() {
            let response = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
            stream.write_all(response).unwrap();
        }
    });
    let each = allocated(HttpConfig::default(), server.url());
    // About 11 kB, most of it for reading the response.
    assert!(each < 30_000, "{each} bytes per request");
}

/// rustls puts every record into new memory.
#[test]
fn encrypted_bodies_are_only_copied_into_records() {
    let certs = Certs::new();
    let server = hyper_server(Some(certs.server(&["http/1.1"])), |request| async {
        request.into_body().collect().await.unwrap();
        Response::new(full("ok"))
    });
    let config = HttpConfig {
        tls: certs.client(),
        ..Default::default()
    };
    let each = allocated(config, server.url("https"));
    // About 113 kB.
    assert!(each < BODY + 40_000, "{each} bytes per request");
}
