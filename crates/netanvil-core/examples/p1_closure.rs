// Prototype 1: closure -> RequestExecutor on the UNMODIFIED engine (compio worker).
use std::{cell::Cell, future::Future, marker::PhantomData, rc::Rc, time::{Duration, Instant}};
use netanvil_core::GenericTestBuilder;
use netanvil_types::*; use std::result::Result;

#[derive(Debug, Clone)] struct Inv(u64);
impl ProtocolSpec for Inv {}
struct Gen(u64);
impl RequestGenerator for Gen { type Spec = Inv; fn generate(&mut self, _: &RequestContext) -> Inv { self.0 += 1; Inv(self.0) } }
struct Tr; impl RequestTransformer for Tr { type Spec = Inv; fn transform(&self, s: Inv, _: &RequestContext) -> Inv { s } }
struct FnExec<F, Fut>(F, PhantomData<Fut>);
impl<F: Fn(u64) -> Fut, Fut: Future<Output = Result<(), String>>> RequestExecutor for FnExec<F, Fut> {
    type Spec = Inv; type PacketSource = NoopPacketSource;
    async fn execute(&self, s: &Inv, c: &RequestContext) -> ExecutionResult {
        let t = Instant::now(); let r = (self.0)(s.0).await;
        ExecutionResult { request_id: c.request_id, intended_time: c.intended_time, sent_time: c.sent_time, actual_time: c.actual_time,
            dispatch_time: c.dispatch_time, timing: TimingBreakdown { total: t.elapsed(), ..Default::default() }, status: None, bytes_sent: 0,
            response_size: 0, error: r.err().map(ExecutionError::Other), response_headers: None, response_body: None }
    }
}
fn run<F, Fut>(name: &str, rps: f64, secs: u64, f: F) where F: Fn(u64) -> Fut + Clone + Send + 'static, Fut: Future<Output = Result<(), String>> + 'static {
    let cfg = TestConfig { targets: vec![], duration: Duration::from_secs(secs), rate: RateConfig::Static { rps }, num_cores: 1, control_interval: Duration::from_secs(1), ..Default::default() };
    let r = GenericTestBuilder::new(cfg, move |_| FnExec(f.clone(), PhantomData), Box::new(|_| Box::new(Gen(0))), Box::new(|_| Box::new(Tr))).run().unwrap();
    println!("{name}: target={rps} got={:.1}/s n={} err={} p50={:?} p99={:?} max={:?} delay_mean={}us delay_max={}us fire_drops={} >1ms={:.4}", r.request_rate, r.total_requests, r.total_errors,
        r.latency_p50, r.latency_p99, r.latency_max, r.saturation.scheduling_delay_mean_ns/1000, r.saturation.scheduling_delay_max_ns/1000, r.saturation.backpressure_drops, r.saturation.delayed_request_ratio);
}
fn main() {
    run("noop", 20000., 5, |_| async { Ok(()) });
    run("sleep5ms+10%err", 1000., 5, |n| async move { compio::time::sleep(Duration::from_millis(5)).await; if n % 10 == 0 { Err("x".into()) } else { Ok(()) } });
    run("blocking2ms@400", 400., 5, |_| async { std::thread::sleep(Duration::from_millis(2)); Ok(()) });
    run("blocking2ms@1000(over)", 1000., 5, |_| async { std::thread::sleep(Duration::from_millis(2)); Ok(()) });
    run("spawn_blocking2ms@1000", 1000., 5, |_| async { compio::runtime::spawn_blocking(|| std::thread::sleep(Duration::from_millis(2))).await.map_err(|_| "join".to_string()) });
    run("panic1in10", 500., 4, |n| async move { if n % 10 == 0 { panic!("user") } Ok(()) });
    run("slow800ms@100", 100., 4, |_| async { compio::time::sleep(Duration::from_millis(800)).await; Ok(()) });
    let c = Rc::new(Cell::new(0)); drop(c);
}
