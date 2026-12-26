//! Single-core oneshot channel.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

struct Shared<T> {
    value: Option<T>,
    waker: Option<Waker>,
    sender_gone: bool,
    receiver_gone: bool,
}

/// Sending half. Dropping it without sending resolves the receiver to `None`.
pub struct Sender<T>(Rc<RefCell<Shared<T>>>);

/// Receiving half.
pub struct Receiver<T>(Rc<RefCell<Shared<T>>>);

/// Create a channel that carries one value between tasks of the same core.
pub fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
    let shared = Rc::new(RefCell::new(Shared {
        value: None,
        waker: None,
        sender_gone: false,
        receiver_gone: false,
    }));
    (Sender(shared.clone()), Receiver(shared))
}

impl<T> Sender<T> {
    /// Deliver `value`, or hand it back if the receiver no longer exists.
    pub fn send(self, value: T) -> Result<(), T> {
        let mut shared = self.0.borrow_mut();
        if shared.receiver_gone {
            return Err(value);
        }
        shared.value = Some(value);
        Ok(()) // dropping `self` wakes the receiver
    }

    /// Whether the receiver was dropped.
    pub fn is_abandoned(&self) -> bool {
        self.0.borrow().receiver_gone
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let waker = {
            let mut shared = self.0.borrow_mut();
            shared.sender_gone = true;
            shared.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Receiver<T> {
    /// Take a value that was delivered but not yet awaited.
    pub fn take(&mut self) -> Option<T> {
        self.0.borrow_mut().value.take()
    }

    /// Whether the sender still exists and has not sent anything.
    pub fn is_pending(&self) -> bool {
        !self.0.borrow().sender_gone
    }
}

impl<T> Future for Receiver<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut shared = self.0.borrow_mut();
        if let Some(value) = shared.value.take() {
            return Poll::Ready(Some(value));
        }
        if shared.sender_gone {
            return Poll::Ready(None);
        }
        shared.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.0.borrow_mut().receiver_gone = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_clock::sim;

    #[test]
    fn delivers_across_tasks() {
        sim::run(async {
            let (tx, rx) = oneshot();
            let task = compio::runtime::spawn(rx);
            netanvil_clock::sleep(std::time::Duration::from_millis(1)).await;
            tx.send(7).unwrap();
            assert_eq!(task.await.unwrap(), Some(7));
        });
    }

    #[test]
    fn dropped_sender_resolves_to_none() {
        sim::run(async {
            let (tx, rx) = oneshot::<u8>();
            drop(tx);
            assert_eq!(rx.await, None);
        });
    }

    #[test]
    fn send_to_dropped_receiver_returns_the_value() {
        let (tx, rx) = oneshot();
        drop(rx);
        assert!(tx.is_abandoned());
        assert_eq!(tx.send(7), Err(7));
    }
}
