// Prototype 3 (runtime-abstracted worker), derived from 2: tokio-based user fns (reqwest) on the UNMODIFIED compio worker.
//  a) naive: no tokio context -> expected panic
//  b) enter(): companion tokio thread owns reactor/timer; user future polled on compio worker inside handle context
//  c) offload: Send future spawned onto companion tokio runtime, result awaited over oneshot
use std::{future::Future, pin::Pin, task::{Context, Poll}, time::{Duration, Instant}, marker::PhantomData};
use netanvil_core::GenericTestBuilder;
use netanvil_types::*; use std::result::Result;
#[derive(Debug, Clone)] struct Inv; impl ProtocolSpec for Inv {}
struct Gen; impl RequestGenerator for Gen { type Spec = Inv; fn generate(&mut self, _: &RequestContext) -> Inv { Inv } }
struct Tr; impl RequestTransformer for Tr { type Spec = Inv; fn transform(&self, s: Inv, _: &RequestContext) -> Inv { s } }
struct FnExec<F, Fut>(F, PhantomData<Fut>);
impl<F: Fn() -> Fut, Fut: Future<Output = Result<(), String>>> RequestExecutor for FnExec<F, Fut> {
    type Spec = Inv; type PacketSource = NoopPacketSource;
    async fn execute(&self, _: &Inv, c: &RequestContext) -> ExecutionResult {
        let t = Instant::now(); let r = (self.0)().await;
        ExecutionResult { request_id: c.request_id, intended_time: c.intended_time, sent_time: c.sent_time, actual_time: c.actual_time,
            dispatch_time: c.dispatch_time, timing: TimingBreakdown { total: t.elapsed(), ..Default::default() }, status: None, bytes_sent: 0,
            response_size: 0, error: r.err().map(ExecutionError::Other), response_headers: None, response_body: None }
    }
}
struct InCtx<F> { h: tokio::runtime::Handle, f: Pin<Box<F>> }
impl<F: Future> Future for InCtx<F> { type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> { let h = self.h.clone(); let _g = h.enter(); self.f.as_mut().poll(cx) } }
fn cfg(rps: f64) -> TestConfig { TestConfig { targets: vec![], duration: Duration::from_secs(5), rate: RateConfig::Static { rps }, num_cores: 1, control_interval: Duration::from_secs(1), ..Default::default() } }
fn show(name: &str, rps: f64, r: netanvil_core::TestResult) {
    println!("{name}: target={rps} got={:.1}/s n={} err={} p50={:?} p99={:?} max={:?} delay_mean={}us >1ms={:.4} fire_drops={}", r.request_rate, r.total_requests, r.total_errors,
        r.latency_p50, r.latency_p99, r.latency_max, r.saturation.scheduling_delay_mean_ns/1000, r.saturation.delayed_request_ratio, r.saturation.backpressure_drops);
}
fn run<F, Fut>(name: &str, rps: f64, f: F) where F: Fn() -> Fut + Clone + Send + 'static, Fut: Future<Output = Result<(), String>> + 'static {
    let r = GenericTestBuilder::new(cfg(rps), move |_| FnExec(f.clone(), PhantomData), Box::new(|_| Box::new(Gen)), Box::new(|_| Box::new(Tr))).run().unwrap(); show(name, rps, r);
}
fn run_tk<F, Fut>(name: &str, rps: f64, f: F) where F: Fn() -> Fut + Clone + Send + 'static, Fut: Future<Output = Result<(), String>> + 'static {
    let r = GenericTestBuilder::new(cfg(rps), move |_| FnExec(f.clone(), PhantomData), Box::new(|_| Box::new(Gen)), Box::new(|_| Box::new(Tr))).run_on::<netanvil_core::worker_rt::TokioLocal>().unwrap(); show(name, rps, r);
}
fn main() {
    // server in its own multi-thread runtime
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap().block_on(async move {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); tx.send(l.local_addr().unwrap()).unwrap();
        axum::serve(l, axum::Router::new().route("/", axum::routing::get(|| async { "ok" }))).await.unwrap(); }));
    let url = format!("http://{}/", rx.recv().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let comp = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let call = { let (c, u) = (client.clone(), url.clone()); move || { let (c, u) = (c.clone(), u.clone()); async move { c.get(&u).send().await.map_err(|e| e.to_string())?.bytes().await.map(|_| ()).map_err(|e| e.to_string()) } } };
    let rates: Vec<f64> = std::env::args().skip(1).map(|a| a.parse().unwrap()).collect();
    run("naive-no-context", 50., call.clone());
    for r in rates {
        run("noop on compio worker", r, || async { Ok(()) });
        run_tk("noop on tokio worker", r, || async { Ok(()) });
        // client built lazily per worker thread, i.e. inside its own runtime
        { let u = url.clone(); run_tk("d) tokio worker, per-core client", r, move || { thread_local!(static C: std::cell::OnceCell<reqwest::Client> = const { std::cell::OnceCell::new() });
            let c = C.with(|c| c.get_or_init(|| reqwest::Client::builder().no_proxy().build().unwrap()).clone()); let u = u.clone();
            async move { c.get(&u).send().await.map_err(|e| e.to_string())?.bytes().await.map(|_| ()).map_err(|e| e.to_string()) } }); }
        // compio-native reference
        let u2 = url.clone();
        let c2 = TestConfig { targets: vec![u2], ..cfg(r) };
        show("ref: compio HttpExecutor", r, netanvil_core::TestBuilder::new(c2, |_| netanvil_http::HttpExecutor::with_timeout(Duration::from_secs(5))).run().unwrap());
        let (h, k) = (comp.handle().clone(), call.clone());
        run("b) enter-context", r, move || InCtx { h: h.clone(), f: Box::pin(k()) });
        let (h, k) = (comp.handle().clone(), call.clone());
        run("c) offload+oneshot", r, move || { let j = h.spawn(k()); async move { j.await.map_err(|e| e.to_string())? } });
    }
    let h = comp.handle().clone();
    run("b) tokio::time::sleep(5ms)", 1000., move || InCtx { h: h.clone(), f: Box::pin(async { tokio::time::sleep(Duration::from_millis(5)).await; Ok(()) }) });
    run_tk("d) tokio::time::sleep(5ms)", 1000., || async { tokio::time::sleep(Duration::from_millis(5)).await; Ok(()) });
    run_tk("d) spawn_local inside", 50., || async { tokio::task::spawn_local(async {}).await.map_err(|e| e.to_string()) });
    run_tk("d) compio fn on tokio worker", 50., || async { compio::time::sleep(Duration::from_millis(1)).await; Ok(()) });
    let h = comp.handle().clone();
    run("b) spawn_local inside", 50., move || InCtx { h: h.clone(), f: Box::pin(async { tokio::task::spawn_local(async {}).await.map_err(|e| e.to_string()) }) });
}
