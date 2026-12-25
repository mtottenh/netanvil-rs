//! PROTOTYPE: how many coroutines mlua can hold one by one.
fn main() {
    let lua = mlua::Lua::new();
    let f: mlua::Function = lua.load("return function() coroutine.yield() end").eval().unwrap();
    let mut held = Vec::new();
    for n in 1..=100_000 {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lua.create_thread(f.clone()))) {
            Ok(Ok(thread)) => held.push(thread),
            Ok(Err(e)) => return println!("error at coroutine {n}: {e}"),
            Err(_) => return println!("panic at coroutine {n}"),
        }
    }
    println!("held {} coroutines", held.len());
}
