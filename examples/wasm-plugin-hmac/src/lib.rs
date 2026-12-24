//! Orders that are signed with HMAC-SHA256, as many APIs demand. The point is
//! that a WASM plugin can use ordinary Rust crates, here `hmac` and `sha2`.
//!
//! Everything but `sign` and `generate` is as in `examples/wasm-plugin`.

use std::cell::RefCell;

use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;

/// Part of the module, so whoever has the module has the key. Use a key that
/// is made for tests.
const KEY: &[u8] = b"example-signing-key";

/// The HMAC-SHA256 of the message, in hex.
fn sign(key: &[u8], message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(message);
    let tag = mac.finalize().into_bytes();
    tag.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Serialize)]
struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

struct Plugin {
    input: Vec<u8>,
    output: Vec<u8>,
    base: String,
}

thread_local! {
    static PLUGIN: RefCell<Plugin> = RefCell::new(Plugin {
        input: vec![0; 65536],
        output: Vec::new(),
        base: String::new(),
    });
}

#[no_mangle]
pub extern "C" fn get_input_buf_ptr() -> *mut u8 {
    PLUGIN.with_borrow_mut(|plugin| plugin.input.as_mut_ptr())
}

#[no_mangle]
pub extern "C" fn get_output_buf_ptr() -> *const u8 {
    PLUGIN.with_borrow(|plugin| plugin.output.as_ptr())
}

#[no_mangle]
pub extern "C" fn init(input_len: u32) -> u32 {
    update_targets(input_len)
}

#[no_mangle]
pub extern "C" fn update_targets(input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        let input = &plugin.input[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) if !targets.is_empty() => {
                plugin.base = targets[0].trim_end_matches('/').to_string();
                0
            }
            _ => 1,
        }
    })
}

#[no_mangle]
pub extern "C" fn generate(_input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        let request_id = u64::from_le_bytes(plugin.input[..8].try_into().unwrap());
        let body = format!(r#"{{"order":{request_id}}}"#);
        let request = Request {
            method: "POST".to_string(),
            url: format!("{}/orders", plugin.base),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Signature".to_string(), sign(KEY, body.as_bytes())),
            ],
            body: Some(body.into_bytes()),
        };
        plugin.output = postcard::to_allocvec(&request).expect("a request can be encoded");
        plugin.output.len() as u32
    })
}
