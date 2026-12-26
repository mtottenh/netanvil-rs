//! An agent whose tests send nothing, on a clock that only moves when a test of
//! this crate waits.
//!
//! The agent, the tests of its runner and the requests to it are tasks of one
//! tokio runtime on the thread of the test, and the clock of that runtime is
//! paused: it jumps to the next thing that is due whenever nothing else is left
//! to do. The requests reach the agent over connections in memory. So a request
//! takes no time unless the agent waits for something before it answers, and
//! what a test asserts about times and numbers is exact.

#![allow(dead_code, reason = "not every file of tests uses all of it")]

use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request};
use netanvil_agent::testing::{FakeRunner, Script};
use netanvil_agent::AgentServer;
use netanvil_clock::sim::Following;
use netanvil_serve::{ClientTls, Local};
use serde::Serialize;
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

/// The runtime of a test, which is on its thread, and its clock.
struct World {
    // The tasks end before the runtime that they need for that.
    tasks: LocalSet,
    runtime: Runtime,
    started: Instant,
    /// The permit to send of a test of a leader asks `netanvil-clock` whether it
    /// has expired.
    _following: Following,
}

/// An agent on the runtime of the test.
pub struct PausedAgent {
    world: Rc<World>,
    url: String,
    local: Local,
    /// What plays the tests of the agent, and knows what became of them.
    pub runner: Arc<FakeRunner>,
}

fn tokio_now() -> Instant {
    tokio::time::Instant::now().into_std()
}

impl PausedAgent {
    /// Serve this agent, with tests that do what `script` says. The clock begins
    /// with it.
    pub fn start(server: AgentServer, script: Script) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let world = World {
            tasks: LocalSet::new(),
            started: runtime.block_on(async { tokio_now() }),
            runtime,
            _following: netanvil_clock::sim::follow(tokio_now),
        };
        Self::serve(Rc::new(world), server, script)
    }

    /// Serve another agent on the same runtime and clock.
    pub fn another(&self, server: AgentServer, script: Script) -> Self {
        Self::serve(self.world.clone(), server, script)
    }

    fn serve(world: Rc<World>, mut server: AgentServer, script: Script) -> Self {
        let (runner, playing) = FakeRunner::new(script);
        server.set_runner(runner.clone());
        let url = format!("https://{}", server.local_addr().unwrap());
        let local = server.local();
        world.tasks.spawn_local(playing);
        world
            .tasks
            .spawn_local(async move { server.serve().await.unwrap() });
        Self {
            world,
            url,
            local,
            runner,
        }
    }

    /// Let everything run until `future` is done, and then whatever else can
    /// happen at that instant: a test goes on when all that its last step has
    /// caused without a wait has happened. Nothing runs between two calls, and
    /// the clock stands still.
    pub fn run<T>(&self, future: impl Future<Output = T>) -> T {
        self.world.tasks.block_on(&self.world.runtime, async {
            let output = future.await;
            // A task that wants to run keeps the clock where it is, and each turn
            // lets every other task run that can. Nothing here takes nearly as
            // many steps to follow from one event, and as there is one thread and
            // nothing comes from outside, it is the same steps in every run.
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            output
        })
    }

    /// Let this time pass.
    pub fn sleep(&self, time: Duration) {
        self.run(async { tokio::time::sleep(time).await });
    }

    /// How much time has passed since the clock began.
    pub fn elapsed(&self) -> Duration {
        self.run(async { tokio_now() }) - self.world.started
    }

    /// Send a request as the client with this certificate. `content` is the type
    /// of its body and the body. Returns the status and the body of the answer,
    /// and how long it took.
    pub fn request(
        &self,
        client: &dyn ClientTls,
        method: &str,
        path: &str,
        content: Option<(&str, Vec<u8>)>,
    ) -> (u16, Vec<u8>, Duration) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.url));
        let request = match content {
            Some((kind, body)) => request
                .header(header::CONTENT_TYPE, kind)
                .header(header::CONTENT_LENGTH, body.len())
                .body(Body::from(body)),
            None => request.body(Body::empty()),
        };
        self.run(async {
            let sent = tokio_now();
            let answer = self.local.request(client.config(), request.unwrap());
            let answer = answer.await.unwrap();
            let took = tokio_now() - sent;
            (answer.status().as_u16(), answer.into_body().to_vec(), took)
        })
    }

    /// The same for a request with a body in JSON that the agent answers in JSON,
    /// and without waiting for anything.
    pub fn send(
        &self,
        client: &dyn ClientTls,
        method: &str,
        path: &str,
        body: &impl Serialize,
    ) -> (u16, Value) {
        let body = serde_json::to_vec(body).unwrap();
        let content = Some(("application/json", body));
        let (status, body, took) = self.request(client, method, path, content);
        assert_eq!(took, Duration::ZERO, "{method} {path}");
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// The answer in JSON to a request without a body, which the agent does not
    /// wait for either.
    pub fn get(&self, client: &dyn ClientTls, path: &str) -> (u16, Value) {
        let (status, body, took) = self.request(client, "GET", path, None);
        assert_eq!(took, Duration::ZERO, "GET {path}");
        (status, serde_json::from_slice(&body).unwrap())
    }
}
