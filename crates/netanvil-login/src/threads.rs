//! Threads for whatever could hold up everybody else: a disk that does not answer, and the
//! code of methods.

use std::sync::Arc;

use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

use crate::{Binding, BoxFuture, Exchange, Step, Unproven};

/// Some of the threads that the runtime has for such things. Nobody but the one who waits for
/// a result notices how long it takes, or that there was an error in the program.
#[derive(Clone)]
pub(crate) struct Threads(Arc<Semaphore>);

impl Threads {
    /// This many at the same time. Everybody else waits for one. A thread cannot be stopped, so
    /// one whose work never ends is gone.
    pub fn new(most: usize) -> Self {
        Self(Arc::new(Semaphore::new(most)))
    }

    /// Do something on one of them. It goes on if nobody waits for the result any more.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        let thread = self.0.clone().acquire_owned().await;
        let thread = thread.map_err(|e| e.to_string())?;
        let done = tokio::task::spawn_blocking(move || {
            let _thread = thread;
            work()
        });
        done.await
            .map_err(|_| "there was an error in the program, which the log describes".into())
    }

    /// Keep the rest of a login, which is code of a method as well.
    pub fn keep(&self, step: Step) -> Step {
        match step {
            Step::Ask {
                reply,
                not_before,
                then,
            } => Step::Ask {
                reply,
                not_before,
                then: Box::new(Rest {
                    then: Some(then),
                    threads: self.clone(),
                }),
            },
            Step::Proven(subject) => Step::Proven(subject),
        }
    }
}

/// The rest of a login whose client may never come back.
struct Rest {
    then: Option<Box<dyn Exchange>>,
    threads: Threads,
}

impl Exchange for Rest {
    fn next(
        mut self: Box<Self>,
        message: Value,
        to: Binding,
    ) -> BoxFuture<'static, Result<Step, Unproven>> {
        let then = self.then.take().expect("only this takes it");
        then.next(message, to)
    }
}

/// What a method does at the end of a login can take its time, too.
impl Drop for Rest {
    fn drop(&mut self) {
        let (Some(then), Ok(runtime)) = (self.then.take(), Handle::try_current()) else {
            return;
        };
        let threads = self.threads.clone();
        runtime.spawn(async move { threads.run(move || drop(then)).await });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// The clock only goes on when a test wants it to, or when nobody does anything.
    #[tokio::test(start_paused = true)]
    async fn there_are_only_so_many() {
        let threads = Threads::new(2);
        let (end, wait) = mpsc::channel::<()>();
        let endless = |threads: Threads, wait: mpsc::Receiver<()>| async move {
            threads.run(move || wait.recv().is_err()).await
        };
        let first = tokio::spawn(endless(threads.clone(), wait));
        while threads.0.available_permits() == 2 {
            tokio::task::yield_now().await;
        }
        // One is left, and is there again after each piece of work, whatever happens to that.
        assert_eq!(threads.run(|| 1).await, Ok(1));
        let error = threads.run(|| -> u8 { panic!("expected") }).await;
        assert!(error.unwrap_err().contains("an error in the program"));
        assert_eq!(threads.run(|| 2).await, Ok(2));

        // Now both are gone.
        let (end_second, wait) = mpsc::channel::<()>();
        let second = tokio::spawn(endless(threads.clone(), wait));
        while threads.0.available_permits() == 1 {
            tokio::task::yield_now().await;
        }
        let mut third = std::pin::pin!(threads.run(|| 3));
        tokio::select! {
            biased;
            _ = &mut third => panic!("there was no thread"),
            () = tokio::time::advance(Duration::from_secs(1000)) => {}
        }
        drop(end_second);
        assert_eq!(third.await, Ok(3));
        drop(end);
        for thread in [first, second] {
            assert_eq!(thread.await.unwrap(), Ok(true));
        }
    }
}
