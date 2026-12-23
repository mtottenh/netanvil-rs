// PROTOTYPE 4: same binary = leader + agents; named scenario; tokio worker; 2-step scenario; fingerprint mismatch.
use std::{cell::RefCell, collections::BTreeMap, future::Future, marker::PhantomData, sync::{Arc, Mutex}, time::{Duration, Instant}};
use netanvil_api::{AgentServer, Registry, RunHooks, ScenarioRunner};
use netanvil_core::{worker_rt::TokioLocal, GenericTestBuilder};
use netanvil_distributed::*; use netanvil_types::*; use std::result::Result;
#[derive(Debug, Clone)] pub struct Inv(u64); impl ProtocolSpec for Inv {}
struct Gen(u64); impl RequestGenerator for Gen { type Spec = Inv; fn generate(&mut self, _: &RequestContext) -> Inv { self.0 += 1; Inv(self.0) } }
struct Tr; impl RequestTransformer for Tr { type Spec = Inv; fn transform(&self, s: Inv, _: &RequestContext) -> Inv { s } }
thread_local!(static STEPS: RefCell<BTreeMap<&'static str, (u64, u64, Duration)>> = const { RefCell::new(BTreeMap::new()) });
static ALL: Mutex<BTreeMap<&'static str, (u64, u64, Duration)>> = Mutex::new(BTreeMap::new());
async fn tx<T, E>(name: &'static str, f: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let t = Instant::now(); let r = f.await; let d = t.elapsed();
    STEPS.with_borrow_mut(|m| { let e = m.entry(name).or_default(); e.0 += 1; e.1 += r.is_err() as u64; e.2 += d; }); r
}
struct Exec<S, F, Fut>(S, F, PhantomData<Fut>);
impl<S, F, Fut> Drop for Exec<S, F, Fut> { fn drop(&mut self) { STEPS.with_borrow_mut(|m| { let mut a = ALL.lock().unwrap(); for (k, v) in std::mem::take(m) { let e = a.entry(k).or_default(); e.0 += v.0; e.1 += v.1; e.2 += v.2; } }) } }
impl<S: Clone + 'static, F: Fn(S, u64) -> Fut, Fut: Future<Output = Result<(), String>>> RequestExecutor for Exec<S, F, Fut> { type Spec = Inv; type PacketSource = NoopPacketSource;
    async fn execute(&self, s: &Inv, c: &RequestContext) -> ExecutionResult { let t = Instant::now(); let r = (self.1)(self.0.clone(), s.0).await;
        ExecutionResult { request_id: c.request_id, intended_time: c.intended_time, sent_time: c.sent_time, actual_time: c.actual_time, dispatch_time: c.dispatch_time,
            timing: TimingBreakdown { total: t.elapsed(), ..Default::default() }, status: None, bytes_sent: 0, response_size: 0, error: r.err().map(ExecutionError::Other), response_headers: None, response_body: None } } }
#[derive(Clone)] struct St { c: reqwest::Client, url: Arc<str> }
async fn checkout(s: St, n: u64) -> Result<(), String> {
    tx("login", async { s.c.get(&*s.url).send().await?.bytes().await }).await.map_err(|e: reqwest::Error| e.to_string())?;
    tx("pay", async { tokio::time::sleep(Duration::from_millis(3)).await; if n % 20 == 0 { Err("declined") } else { Ok(()) } }).await.map_err(|e| e.to_string())
}
fn runner() -> ScenarioRunner { Arc::new(|cfg, params, h: RunHooks| {
    let url: Arc<str> = params["url"].as_str().unwrap().into(); let st = h.state.clone();
    GenericTestBuilder::new(cfg, move |_| Exec(St { c: reqwest::Client::builder().no_proxy().build().unwrap(), url: url.clone() }, checkout, PhantomData), Box::new(|_| Box::new(Gen(0))), Box::new(|_| Box::new(Tr)))
        .on_progress(move |u| st.update_from_progress(u)).external_commands(h.commands).ready_signal(h.ready).run_on::<TokioLocal>() }) }
fn exe_hash() -> String { use std::hash::{Hash, Hasher}; let mut h = std::collections::hash_map::DefaultHasher::new(); std::fs::read(std::env::current_exe().unwrap()).unwrap().hash(&mut h); format!("{:016x}", h.finish()) }
fn agent(port: u16, fp: String) { std::thread::spawn(move || { let s = AgentServer::new(&format!("127.0.0.1:{port}"), 1, Some(format!("agent{port}"))).unwrap();
    s.set_registry(Registry { fingerprint: fp, scenarios: [("checkout".to_string(), runner())].into() }); s.run() }); }
fn main() {
    tracing_subscriber::fmt().with_env_filter("warn").init();
    let t = Instant::now(); let fp = exe_hash(); println!("fingerprint {fp} computed in {:?}", t.elapsed());
    let (txa, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap().block_on(async move {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); txa.send(l.local_addr().unwrap()).unwrap();
        axum::serve(l, axum::Router::new().route("/", axum::routing::get(|| async { "ok" }))).await.unwrap(); }));
    let url = format!("http://{}/", rx.recv().unwrap());
    agent(19701, fp.clone()); agent(19702, fp.clone()); agent(19703, "stale-build".into()); std::thread::sleep(Duration::from_millis(500));
    let rt = tokio::runtime::Runtime::new().unwrap();
    for (label, ports, name) in [("two matching agents", vec![19701, 19702], "checkout"), ("one of three has a stale build", vec![19701, 19702, 19703], "checkout"), ("unknown scenario", vec![19701], "nope")] {
        ALL.lock().unwrap().clear();
        let cfg = TestConfig { targets: vec![], duration: Duration::from_secs(8), num_cores: 1, control_interval: Duration::from_secs(1), rate: RateConfig::Static { rps: 600. },
            protocol: Some(ProtocolConfig::Scenario { name: name.into(), params: serde_json::json!({"url": url}), fingerprint: Some(fp.clone()) }), ..Default::default() };
        let c = reqwest::Client::builder().no_proxy().build().unwrap();
        let r = rt.block_on(async { let resp = c.post(format!("http://127.0.0.1:{}/test/start", ports.last().unwrap())).json(&cfg).send().await.unwrap(); let s = (resp.status(), resp.text().await.unwrap());
            println!("\n== {label}: direct POST to last agent -> {s:?}"); let _ = c.post(format!("http://127.0.0.1:{}/stop", ports.last().unwrap())).send().await; tokio::time::sleep(Duration::from_secs(3)).await;
            ALL.lock().unwrap().clear();
            let d = StaticDiscovery::new(ports.iter().map(|p| format!("127.0.0.1:{p}")).collect()).await;
            DistributedCoordinator::new(d, HttpMetricsFetcher::new(Duration::from_secs(5)), HttpNodeCommander::new(Duration::from_secs(10)), cfg, Box::new(netanvil_core::StaticRateController::new(600.))).run().await });
        println!("leader: total={} err={} dur={:.1}s nodes={}", r.total_requests, r.total_errors, r.duration.as_secs_f64(), r.nodes.len());
        for (id, m) in &r.nodes { println!("  {id}: total={} rps={:.0} target={:.0} err_rate={:.3} p50={:.2}ms", m.total_requests, m.current_rps, m.target_rps, m.error_rate, m.latency_p50_ms) }
        std::thread::sleep(Duration::from_secs(3));
        for (k, (n, e, d)) in ALL.lock().unwrap().iter() { println!("  step {k}: n={n} err={e} mean={:?}", *d / (*n).max(1) as u32) }
    }
}
