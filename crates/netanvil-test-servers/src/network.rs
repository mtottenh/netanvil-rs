//! A network for a single test, which can change its settings.

use std::io;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::path::Path;

/// Run `test` in a network that has nothing but a loopback interface, and in
/// which `settings` of `net.ipv4` have these values. Only root can do that; for
/// others, nothing is tested.
///
/// The network belongs to the thread on which `test` runs, and to those that it
/// starts.
pub fn private(settings: &[(&str, &str)], test: impl FnOnce() + Send) {
    let run = || {
        let entered = enter().and_then(|()| settings.iter().try_for_each(|(k, v)| set(k, v)));
        match entered {
            Ok(()) => test(),
            Err(e) => eprintln!("needs to be root, nothing is tested: {e}"),
        }
    };
    let result = std::thread::scope(|scope| scope.spawn(run).join());
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Change a setting of `net.ipv4` in the network of this thread.
pub fn set(name: &str, value: &str) -> io::Result<()> {
    std::fs::write(Path::new("/proc/sys/net/ipv4").join(name), value)
}

fn enter() -> io::Result<()> {
    let check = |result: libc::c_int| match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    let current = || std::fs::read_link("/proc/thread-self/ns/net");
    let before = current()?;
    // SAFETY: only concerns the calling thread.
    check(unsafe { libc::unshare(libc::CLONE_NEWNET) })?;
    // What follows must not change the network of this machine.
    assert_ne!(current()?, before);
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    // SAFETY: a zeroed request is valid, and the pointer is to it.
    check(unsafe {
        let mut up: libc::ifreq = std::mem::zeroed();
        up.ifr_name[0] = b'l' as _;
        up.ifr_name[1] = b'o' as _;
        up.ifr_ifru.ifru_flags = libc::IFF_UP as _;
        libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS, &up)
    })
}
