//! Background tasks that end with the executor.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use compio::driver::{SharedFd, ToSharedFd};
use compio::net::TcpStream;
use compio::runtime::Runtime;
use slab::Slab;

/// Cancelling an operation that waits takes one turn; leave some room.
const CONFIRM_TURNS: usize = 3;
/// One that is being carried out, such as the shutdown of a socket, cannot be
/// cancelled. The kernel does that on another thread, which may have to wait
/// for a CPU.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(1);
/// Dropping a future cancels its few operations. compio queues that, but the
/// queue has 1024 places, and what does not fit is lost: the operation then
/// keeps its socket. So the queue is emptied after this many futures.
const DROPS_PER_TURN: usize = 128;

type Work = Pin<Box<dyn Future<Output = ()>>>;

/// Owns the futures of the tasks it spawns.
///
/// An operation in progress keeps compio's runtime alive, and the runtime
/// keeps the task that waits for it. A connection waiting for data when the
/// runtime is dropped would therefore stay forever, along with its socket and
/// the runtime's ring. So the futures are kept here, and dropped with this.
#[derive(Default)]
pub(crate) struct Tasks(RefCell<Slab<Option<Work>>>, Rc<Sockets>);

/// The sockets that were let go while the tasks were being dropped.
///
/// Before that, nobody has to wait for them: the runtime goes on, and learns of
/// the end of all their operations.
#[derive(Default)]
pub(crate) struct Sockets {
    is_closing: Cell<bool>,
    released: RefCell<Vec<SharedFd<socket2::Socket>>>,
}

impl Sockets {
    /// To be called once per socket, by whoever drops it while it may have an
    /// operation in progress.
    pub(crate) fn release(&self, socket: &TcpStream) {
        if self.is_closing.get() {
            self.released.borrow_mut().push(socket.to_shared_fd());
        }
    }

    /// How many sockets are released when this is dropped during the end.
    #[cfg(test)]
    pub(crate) fn released_by<T>(&self, dropped: T) -> usize {
        self.is_closing.set(true);
        drop(dropped);
        self.is_closing.set(false);
        self.released.take().len()
    }

    /// Close those that no operation refers to. Returns how many are left.
    fn close_unused(&self) -> usize {
        let mut released = self.released.borrow_mut();
        *released = std::mem::take(&mut *released)
            .into_iter()
            .filter_map(|socket| socket.try_unwrap().err())
            .collect();
        released.len()
    }
}

impl Tasks {
    pub(crate) fn spawn(self: &Rc<Self>, work: impl Future<Output = ()> + 'static) {
        let key = self.0.borrow_mut().insert(Some(Box::pin(work)));
        let task = Task {
            tasks: Rc::downgrade(self),
            key,
        };
        compio::runtime::spawn(task).detach();
    }

    pub(crate) fn sockets(&self) -> Rc<Sockets> {
        self.1.clone()
    }

    /// Drop all futures, and with them their sockets.
    pub(crate) fn close(&self) {
        self.1.is_closing.set(true);
        // Something may have been queued before.
        take_turns();
        self.drop_all();
        // The operations they were waiting for are cancelled, but own a
        // reference to their socket until the kernel has confirmed that. The
        // runtime may not run again, so give it the chance here.
        take_turns();
        #[allow(
            clippy::disallowed_methods,
            reason = "the wait is for the kernel, which takes real time"
        )]
        let _ = Runtime::try_with_current(|runtime| {
            let deadline = Instant::now() + CONFIRM_TIMEOUT;
            loop {
                let open = self.1.close_unused();
                let left = deadline.saturating_duration_since(Instant::now());
                if open == 0 {
                    return;
                }
                if left.is_zero() {
                    tracing::warn!(open, "the kernel still uses sockets of a finished test");
                    return;
                }
                runtime.poll_with(Some(left));
            }
        });
        self.1.is_closing.set(false);
    }

    fn drop_all(&self) {
        let mut dropped = 0;
        loop {
            let works: Vec<Work> = {
                let mut tasks = self.0.borrow_mut();
                tasks
                    .iter_mut()
                    .filter_map(|(_, work)| work.take())
                    .collect()
            };
            if works.is_empty() {
                return;
            }
            // Outside the borrow, as they may spawn or end others.
            for work in works {
                drop(work);
                dropped += 1;
                if dropped % DROPS_PER_TURN == 0 {
                    take_turns();
                }
            }
        }
    }
}

/// Let the runtime submit what is queued and take what is complete. It does only
/// one of the two per turn. No other task runs meanwhile.
fn take_turns() {
    let _ = Runtime::try_with_current(|runtime| {
        for _ in 0..CONFIRM_TURNS {
            runtime.poll_with(Some(Duration::ZERO));
        }
    });
}

struct Task {
    tasks: Weak<Tasks>,
    key: usize,
}

impl Future for Task {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(tasks) = self.tasks.upgrade() else {
            return Poll::Ready(());
        };
        // Not borrowed while polling, because the work may spawn more.
        let Some(mut work) = tasks.0.borrow_mut()[self.key].take() else {
            return Poll::Ready(());
        };
        let result = work.as_mut().poll(cx);
        if result.is_pending() {
            tasks.0.borrow_mut()[self.key] = Some(work);
        }
        result
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if let Some(tasks) = self.tasks.upgrade() {
            let work = tasks.0.borrow_mut().remove(self.key);
            drop(work);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::driver::{OpCode, OpEntry};
    use compio::io::AsyncRead;
    use io_uring::{opcode, squeue, types};
    use std::fs::File;
    use std::io::Read;
    use std::net::TcpListener;
    use std::os::fd::{AsRawFd, FromRawFd};

    const MIB: usize = 1 << 20;

    /// An operation that holds a socket, takes its time, and cannot be
    /// cancelled once it runs: a thread of the kernel reads a large file of
    /// zeros. In reality, it is the shutdown of the socket that is not done
    /// yet, but that cannot be slowed down.
    struct Slow {
        _socket: SharedFd<socket2::Socket>,
        file: File,
        /// All parts go to the same place.
        _buffer: Vec<u8>,
        parts: Vec<libc::iovec>,
    }

    impl Slow {
        fn new(socket: &TcpStream, size: usize) -> Self {
            // SAFETY: a new file, which nobody else owns.
            let file = unsafe { File::from_raw_fd(libc::memfd_create(c"zeros".as_ptr(), 0)) };
            file.set_len(size as u64).unwrap();
            let mut buffer = vec![0u8; MIB];
            let part = libc::iovec {
                iov_base: buffer.as_mut_ptr().cast(),
                iov_len: MIB,
            };
            Self {
                _socket: socket.to_shared_fd(),
                file,
                _buffer: buffer,
                parts: vec![part; size / MIB],
            }
        }
    }

    // SAFETY: the entry points to what the operation owns on the heap.
    unsafe impl OpCode for Slow {
        fn create_entry(self: Pin<&mut Self>) -> OpEntry {
            let file = types::Fd(self.file.as_raw_fd());
            opcode::Readv::new(file, self.parts.as_ptr(), self.parts.len() as u32)
                .build()
                .flags(squeue::Flags::ASYNC)
                .into()
        }
    }

    /// What `SocketIo` does.
    struct Released(TcpStream, Rc<Sockets>);

    impl Drop for Released {
        fn drop(&mut self) {
            self.1.release(&self.0);
        }
    }

    /// Drop a task during such an operation. Returns whether the peer then sees
    /// the end of the connection.
    fn close_during_operation(size: usize) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let runtime = compio::runtime::RuntimeBuilder::new().build().unwrap();
        runtime.block_on(async {
            let tasks = Rc::<Tasks>::default();
            let socket = Released(TcpStream::connect(addr).await.unwrap(), tasks.sockets());
            tasks.spawn(async move {
                let _ = compio::runtime::submit(Slow::new(&socket.0, size)).await;
            });
            compio::time::sleep(Duration::from_millis(5)).await;
            tasks.close();
        });
        drop(runtime);
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut is_closed = false;
        while !is_closed && Instant::now() < deadline {
            is_closed = matches!(peer.read(&mut [0]), Ok(0));
            std::thread::sleep(Duration::from_millis(5));
        }
        is_closed
    }

    #[test]
    fn sockets_are_closed_even_if_an_operation_cannot_be_cancelled() {
        assert!(close_during_operation(1000 * MIB));
    }

    /// More than fit in the runtime's queue at once.
    #[test]
    fn any_number_of_operations_can_be_cancelled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let runtime = compio::runtime::RuntimeBuilder::new().build().unwrap();
        let took = runtime.block_on(async {
            let tasks = Rc::<Tasks>::default();
            // One socket is enough, and does not need a high limit on files.
            let socket = TcpStream::connect(addr).await.unwrap();
            for _ in 0..5_000 {
                let mut socket = socket.clone();
                tasks.spawn(async move {
                    let _ = socket.read(Vec::with_capacity(1)).await;
                });
            }
            let socket = Released(socket, tasks.sockets());
            tasks.spawn(async move {
                let _socket = socket;
                std::future::pending().await
            });
            compio::time::sleep(Duration::from_millis(100)).await;
            let start = Instant::now();
            tasks.close();
            start.elapsed()
        });
        drop(runtime);
        assert!(took < CONFIRM_TIMEOUT, "{took:?}");
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[compio::test]
    async fn closing_does_not_wait_forever() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).await;
        let socket = socket.unwrap();
        let tasks = Rc::<Tasks>::default();
        let _in_use = socket.clone();
        let released = Released(socket, tasks.sockets());
        tasks.spawn(async move {
            let _released = released;
            std::future::pending().await
        });
        let start = Instant::now();
        tasks.close();
        assert!(start.elapsed() >= CONFIRM_TIMEOUT);
        assert!(start.elapsed() < 10 * CONFIRM_TIMEOUT);
    }
}
