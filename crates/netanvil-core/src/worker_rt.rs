//! PROTOTYPE: runtime abstraction for the I/O worker loop.
use std::{future::Future, time::Duration};
pub trait WorkerRuntime: 'static {
    fn block_on<F: Future>(f: F) -> F::Output;
    fn spawn_local<F: Future<Output = ()> + 'static>(f: F);
    fn sleep(d: Duration) -> impl Future<Output = ()>;
    fn yield_now() -> impl Future<Output = ()>;
}
pub struct Compio;
impl WorkerRuntime for Compio {
    fn block_on<F: Future>(f: F) -> F::Output { compio::runtime::RuntimeBuilder::new().build().unwrap().block_on(f) }
    fn spawn_local<F: Future<Output = ()> + 'static>(f: F) { compio::runtime::spawn(f).detach() }
    async fn sleep(d: Duration) { compio::time::sleep(d).await }
    async fn yield_now() { compio::time::sleep(Duration::ZERO).await }
}
pub struct TokioLocal;
impl WorkerRuntime for TokioLocal {
    fn block_on<F: Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, f)
    }
    fn spawn_local<F: Future<Output = ()> + 'static>(f: F) { drop(tokio::task::spawn_local(f)) }
    async fn sleep(d: Duration) { tokio::time::sleep(d).await }
    async fn yield_now() { tokio::task::yield_now().await }
}
