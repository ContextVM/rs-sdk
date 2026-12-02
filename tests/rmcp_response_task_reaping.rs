//! Regression test: a long-lived rmcp server must not keep memory per reply.
//!
//! rmcp before 3.0 spawned every outgoing response into a `JoinSet` that the
//! serve loop only drained at shutdown, so each reply left one finished task
//! allocated for the life of the service. A ContextVM server runs a single
//! serve loop for every client it talks to, which turned that into unbounded
//! growth any caller could drive. rmcp 3.0 reaps finished response tasks in
//! the loop (modelcontextprotocol/rust-sdk#1026).
//!
//! The test counts live heap bytes with a global allocator, so it lives in its
//! own test binary and holds a single test: anything running beside it would
//! move the counter.

#![cfg(feature = "rmcp")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use futures::channel::mpsc;
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, PingRequest, ServerJsonRpcMessage};
use rmcp::{ClientHandler, ServerHandler, ServiceExt};

struct CountingAlloc;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call forwards to `System` unchanged; the counter is the only addition.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            LIVE_BYTES.fetch_add(
                new_size as isize - layout.size() as isize,
                Ordering::Relaxed,
            );
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone)]
struct IdleServer;
impl ServerHandler for IdleServer {}

#[derive(Clone)]
struct IdleClient;
impl ClientHandler for IdleClient {}

const WARMUP_REPLIES: usize = 500;
const MEASURED_REPLIES: usize = 5_000;
/// A leaked finished task costs a few hundred bytes. Steady state should be
/// close to zero; this bound leaves room for allocator and map-resize noise.
const MAX_BYTES_PER_REPLY: isize = 16;

async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn long_lived_server_does_not_retain_memory_per_reply() {
    let (to_client_tx, to_client_rx) = mpsc::channel::<ServerJsonRpcMessage>(16);
    let (to_server_tx, to_server_rx) = mpsc::channel::<ClientJsonRpcMessage>(16);

    let server = tokio::spawn(async move {
        IdleServer
            .serve((to_client_tx, to_server_rx))
            .await
            .expect("server initialize")
            .waiting()
            .await
            .expect("server loop")
    });
    let client = IdleClient
        .serve((to_server_tx, to_client_rx))
        .await
        .expect("client initialize");

    let ping = || ClientRequest::PingRequest(PingRequest::default());

    for _ in 0..WARMUP_REPLIES {
        client.send_request(ping()).await.expect("warmup ping");
    }
    settle().await;
    let before = LIVE_BYTES.load(Ordering::Relaxed);

    for _ in 0..MEASURED_REPLIES {
        client.send_request(ping()).await.expect("measured ping");
    }
    settle().await;
    let after = LIVE_BYTES.load(Ordering::Relaxed);

    let per_reply = (after - before) / MEASURED_REPLIES as isize;
    assert!(
        per_reply <= MAX_BYTES_PER_REPLY,
        "live heap grew {} bytes over {MEASURED_REPLIES} replies ({per_reply} bytes per reply); \
         the server is keeping state per reply",
        after - before,
    );

    client.cancel().await.expect("client cancel");
    let _ = server.await;
}
