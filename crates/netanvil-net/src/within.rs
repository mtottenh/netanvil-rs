//! A time limit that does not lose what is done in time.

use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::task::Poll;
use std::time::{Duration, Instant};

/// Run `future` until it is done, or for as long as the limit allows. `None` if
/// that was not enough.
///
/// What is done by then counts, however late it is looked at. If this thread gets
/// no processor for a while, it finds the reply and the end of the limit at the
/// same time. `compio::time::timeout` then picks one of the two at random.
pub async fn within<F: Future>(limit: Duration, mut future: Pin<&mut F>) -> Option<F::Output> {
    let Some(end) = Instant::now().checked_add(limit) else {
        return Some(future.await);
    };
    let mut end = pin!(compio::time::sleep_until(end));
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Some(output)),
        Poll::Pending => end.as_mut().poll(cx).map(|()| None),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[compio::test]
    async fn a_reply_in_time_counts_even_if_it_is_noticed_late() {
        // Each time, the choice could be right by accident.
        for _ in 0..30 {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = socket.local_addr().unwrap();
            let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let socket = compio::net::UdpSocket::from_std(socket).unwrap();
            let late = compio::runtime::spawn(async move {
                compio::time::sleep(MS).await;
                sender.send_to(b"reply", addr).unwrap();
                // Nothing else runs on this thread until the limit is over.
                std::thread::sleep(10 * MS);
            });
            let receive = pin!(socket.recv(Vec::with_capacity(10)));
            let received = within(5 * MS, receive).await;
            assert_eq!(received.expect("it is there").0.unwrap(), 5);
            late.await.unwrap();
        }
    }

    #[compio::test]
    async fn the_limit_applies() {
        let start = Instant::now();
        assert_eq!(
            within(5 * MS, pin!(std::future::pending::<()>())).await,
            None
        );
        assert!(start.elapsed() >= 5 * MS);
        assert_eq!(within(Duration::MAX, pin!(async { 1 })).await, Some(1));
    }
}
