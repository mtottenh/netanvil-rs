//! The host functions that WASM plugins can import.
//!
//! Compilers for `wasm32-wasip1` make modules import WASI functions even if
//! the program does no I/O. This provides what such programs need: clocks,
//! random numbers, and empty arguments and environment. Output is discarded.
//! There are no files, no network and nothing that waits.

use std::time::{Instant, SystemTime};

use rand::RngCore;
use wasmtime::*;

const MODULE: &str = "wasi_snapshot_preview1";

/// Functions defined below. All others only return an error.
const PROVIDED: [&str; 10] = [
    "args_get",
    "args_sizes_get",
    "clock_res_get",
    "clock_time_get",
    "environ_get",
    "environ_sizes_get",
    "fd_write",
    "proc_exit",
    "random_get",
    "sched_yield",
];

type Errno = i32;
const SUCCESS: Errno = 0;
const BAD_FILE: Errno = 8;
const FAULT: Errno = 21;
const INVALID: Errno = 28;
const NOT_SUPPORTED: Errno = 52;

/// Define the WASI functions. Imports from other modules are not defined, so
/// that instantiation reports them.
pub(crate) fn link<T: 'static>(linker: &mut Linker<T>, module: &Module) -> Result<()> {
    let start = Instant::now();

    for name in ["args_get", "environ_get"] {
        linker.func_wrap(MODULE, name, |_: i32, _: i32| SUCCESS)?;
    }
    for name in ["args_sizes_get", "environ_sizes_get"] {
        linker.func_wrap(
            MODULE,
            name,
            |mut caller: Caller<'_, T>, count: i32, size: i32| {
                let none = 0u32.to_le_bytes();
                errno(
                    write(&mut caller, count, &none).and_then(|_| write(&mut caller, size, &none)),
                )
            },
        )?;
    }
    linker.func_wrap(
        MODULE,
        "clock_res_get",
        |mut caller: Caller<'_, T>, clock: i32, out: i32| match clock {
            0 | 1 => errno(write(&mut caller, out, &1u64.to_le_bytes())),
            _ => INVALID,
        },
    )?;
    linker.func_wrap(
        MODULE,
        "clock_time_get",
        move |mut caller: Caller<'_, T>, clock: i32, _precision: i64, out: i32| {
            let time = match clock {
                0 => SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default(),
                1 => start.elapsed(),
                _ => return INVALID,
            };
            errno(write(
                &mut caller,
                out,
                &(time.as_nanos() as u64).to_le_bytes(),
            ))
        },
    )?;
    linker.func_wrap(
        MODULE,
        "random_get",
        |mut caller: Caller<'_, T>, out: i32, len: i32| {
            errno(slice(&mut caller, out, len as u32 as usize).map(|out| {
                rand::thread_rng().fill_bytes(out);
            }))
        },
    )?;
    linker.func_wrap(MODULE, "fd_write", discard_output::<T>)?;
    linker.func_wrap(MODULE, "sched_yield", || SUCCESS)?;
    linker.func_wrap(MODULE, "proc_exit", |code: i32| -> Result<()> {
        Err(Error::msg(format!("the plugin exited with code {code}")))
    })?;

    for import in module.imports() {
        let ExternType::Func(ty) = import.ty() else {
            continue;
        };
        let returns_errno = ty.results().len() == 1 && ty.results().all(|r| r.is_i32());
        if import.module() != MODULE || PROVIDED.contains(&import.name()) || !returns_errno {
            continue;
        }
        // Programs look for open files at startup and expect this answer.
        let errno = if import.name().starts_with("fd_") {
            BAD_FILE
        } else {
            NOT_SUPPORTED
        };
        linker.allow_shadowing(true);
        linker.func_new(MODULE, import.name(), ty, move |_, _, results| {
            results[0] = Val::I32(errno);
            Ok(())
        })?;
        linker.allow_shadowing(false);
    }
    Ok(())
}

/// Report everything as written to stdout or stderr.
fn discard_output<T>(
    mut caller: Caller<'_, T>,
    file: i32,
    buffers: i32,
    count: i32,
    written: i32,
) -> Errno {
    if !matches!(file, 1 | 2) {
        return BAD_FILE;
    }
    // Pointer and length, four bytes each.
    let total = slice(&mut caller, buffers, count as u32 as usize * 8).map(|buffers| {
        let lengths = buffers
            .chunks_exact(8)
            .map(|b| u32::from_le_bytes(b[4..].try_into().expect("four bytes")));
        lengths.fold(0, u32::wrapping_add)
    });
    errno(total.and_then(|total| write(&mut caller, written, &total.to_le_bytes())))
}

fn errno(result: Result<(), Errno>) -> Errno {
    result.map_or_else(|errno| errno, |()| SUCCESS)
}

fn write<T>(caller: &mut Caller<'_, T>, at: i32, data: &[u8]) -> Result<(), Errno> {
    slice(caller, at, data.len()).map(|out| out.copy_from_slice(data))
}

/// Part of the plugin's memory.
fn slice<'a, T>(caller: &'a mut Caller<'_, T>, at: i32, len: usize) -> Result<&'a mut [u8], Errno> {
    let at = at as u32 as usize;
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .and_then(|memory| memory.data_mut(caller).get_mut(at..at.checked_add(len)?))
        .ok_or(FAULT)
}
