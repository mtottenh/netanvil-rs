//! WASM guest module implementing RequestGenerator.
//!
//! This is compiled to wasm32-wasip1 and loaded by WasmGenerator at runtime.
//!
//! ## Binary protocol
//!
//! Context is received as a 24-byte `#[repr(C)]` struct (`RawContext`) — the
//! host writes it directly into WASM linear memory, and the guest reads the
//! fields it needs from there.
//!
//! The spec output is encoded with `postcard` (compact serde binary format),
//! which the host reads directly from linear memory without intermediate
//! allocation.
//!
//! The guest maintains internal state (counter, targets) across calls.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};

/// The fields of the host's 24-byte `RawContext` that are used here.
struct RawContext {
    request_id: u64,
    core_id: u32,
}

const RAW_CONTEXT_BYTES: usize = 24;

impl RawContext {
    fn read(input: &[u8]) -> Self {
        Self {
            request_id: u64::from_le_bytes(input[0..8].try_into().unwrap()),
            core_id: u32::from_le_bytes(input[8..12].try_into().unwrap()),
        }
    }
}

/// Mirrors netanvil_types::HttpRequestSpec (serializable via postcard).
#[derive(Serialize, Deserialize)]
struct HttpRequestSpec {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

// ---------------------------------------------------------------------------
// Guest state (persists across calls)
// ---------------------------------------------------------------------------

struct Guest {
    counter: u64,
    targets: Vec<String>,
    output: Vec<u8>,
    /// Where the host writes. Never resized, so that its address stays the same.
    input: Vec<u8>,
}

thread_local! {
    static GUEST: RefCell<Guest> = RefCell::new(Guest {
        counter: 0,
        targets: Vec::new(),
        output: Vec::new(),
        input: vec![0; 65536],
    });
}

/// Returns pointer to the input buffer where the host writes data.
#[no_mangle]
pub extern "C" fn get_input_buf_ptr() -> *mut u8 {
    GUEST.with_borrow_mut(|guest| guest.input.as_mut_ptr())
}

/// Initialize the generator with a postcard-encoded array of target URLs.
/// Host writes encoded data to input buffer, then calls this with the length.
#[no_mangle]
pub extern "C" fn init(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        let input = &guest.input[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) => {
                guest.targets = targets;
                guest.counter = 0;
                0 // success
            }
            Err(_) => 1, // error
        }
    })
}

/// Generate a request. Host writes 24-byte RawContext to input buffer,
/// calls this function, then reads postcard output.
///
/// Returns: length of postcard output (read from get_output_buf_ptr)
#[no_mangle]
pub extern "C" fn generate(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        if guest.targets.is_empty() || (input_len as usize) < RAW_CONTEXT_BYTES {
            return 0;
        }

        let raw = RawContext::read(&guest.input);
        let request_id = raw.request_id;
        let core_id = raw.core_id;
        let counter = guest.counter;

        let target_idx = (counter as usize) % guest.targets.len();
        let url = format!(
            "{}?seq={}&core={}",
            guest.targets[target_idx], counter, core_id
        );

        let body = format!(
            r#"{{"request_id":{},"seq":{},"core_id":{}}}"#,
            request_id, counter, core_id
        );

        guest.counter += 1;

        let spec = HttpRequestSpec {
            method: "GET".to_string(),
            url,
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Request-ID".to_string(), format!("{}", request_id)),
            ],
            body: Some(body.into_bytes()),
        };

        // Encode with postcard (was: serde_json::to_vec).
        guest.output = postcard::to_allocvec(&spec).unwrap_or_default();
        guest.output.len() as u32
    })
}

/// Returns pointer to the output buffer where the host reads the result.
#[no_mangle]
pub extern "C" fn get_output_buf_ptr() -> *const u8 {
    GUEST.with_borrow(|guest| guest.output.as_ptr())
}

/// Update targets mid-test. Receives postcard-encoded target list.
#[no_mangle]
pub extern "C" fn update_targets(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        let input = &guest.input[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) if !targets.is_empty() => {
                guest.targets = targets;
                guest.counter = 0;
                0
            }
            _ => 1,
        }
    })
}
