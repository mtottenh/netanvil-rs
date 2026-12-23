//! How many file descriptors a test may use.

use std::io;

/// Upper bound for [`socket_budget`].
const MAX_SOCKETS: usize = 4096;

/// How many connections each of `workers` I/O workers may hold open: half of
/// the file descriptors this process may use, divided by the workers. The
/// other half is left to files, plugins and the control plane.
///
/// `workers` is a parameter because a worker cannot find out: once it is
/// pinned, it seems to be alone on a machine with one CPU.
pub fn connection_budget(workers: usize) -> usize {
    share(limit().map_or(1024, |limit| limit.rlim_cur), workers)
}

/// Like [`connection_budget`], for UDP sockets that each take one of the local
/// ports of this machine, if it is known how many there are. A tenth of them is
/// left to other programs.
pub fn socket_budget(workers: usize, local_ports: Option<usize>) -> usize {
    let ports = local_ports.map_or(usize::MAX, |n| (n - n / 10) / workers.max(1));
    connection_budget(workers)
        .min(MAX_SOCKETS)
        .min(ports)
        .max(1)
}

fn share(descriptors: libc::rlim_t, workers: usize) -> usize {
    let descriptors = usize::try_from(descriptors).unwrap_or(usize::MAX);
    // Without any connection, a worker could not do anything at all.
    (descriptors / 2 / workers.max(1)).max(1)
}

/// How many file descriptors this process may have, if that is known.
pub fn descriptor_limit() -> Option<u64> {
    limit().ok().map(|limit| limit.rlim_cur)
}

/// Raise the soft limit on file descriptors to the hard limit. Returns the
/// limit that applies from now on.
///
/// The soft limit is often 1024 for the sake of programs that use `select`,
/// which this one does not. Affects the whole process, so call it from `main`.
pub fn raise_descriptor_limit() -> io::Result<u64> {
    let mut limit = limit()?;
    if limit.rlim_cur < limit.rlim_max {
        limit.rlim_cur = limit.rlim_max;
        // SAFETY: the pointer is to a valid struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(limit.rlim_cur)
}

fn limit() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a valid, writable struct.
    match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => Ok(limit),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_together_use_half_of_the_descriptors() {
        assert_eq!(share(1024, 4), 128);
        for (descriptors, workers) in [(1024, 1), (1024, 7), (1024, 128), (1 << 20, 64)] {
            let all = share(descriptors, workers) * workers;
            let half = descriptors as usize / 2;
            assert!(
                all <= half && all > half - workers,
                "{descriptors} {workers}"
            );
        }
        assert_eq!(share(1024, 1024), 1);
        assert!(share(libc::RLIM_INFINITY, 0) > 1 << 40);
    }

    #[test]
    fn budget_does_not_depend_on_the_affinity_of_the_caller() {
        let budgets = || (connection_budget(4), socket_budget(4, None));
        let before = budgets();
        let pinned = std::thread::spawn(move || {
            // SAFETY: a zeroed set is valid, and the pointer is to it.
            unsafe {
                let mut one: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(libc::sched_getcpu() as usize, &mut one);
                assert_eq!(libc::sched_setaffinity(0, size_of_val(&one), &one), 0);
            }
            budgets()
        });
        assert_eq!(pinned.join().unwrap(), before);
        assert!(before.1 <= MAX_SOCKETS);
    }

    #[test]
    fn workers_do_not_use_up_the_local_ports() {
        for (ports, workers, expected) in [(100, 1, 90), (100, 7, 12), (9, 64, 1), (0, 1, 1)] {
            assert_eq!(socket_budget(workers, Some(ports)), expected);
        }
        assert_eq!(socket_budget(4, Some(1 << 30)), socket_budget(4, None));
    }

    #[test]
    fn soft_limit_is_raised_to_the_hard_limit() {
        let raised = raise_descriptor_limit().unwrap();
        let limit = limit().unwrap();
        assert_eq!((limit.rlim_cur, limit.rlim_max), (raised, raised));
    }
}
