//! WASM plugin example with on_response callback for netanvil-rs benchmarks.
//!
//! Demonstrates the response feedback protocol:
//! - `response_config() -> i32`: returns flags (bit 0 = headers, bit 1 = body)
//! - `on_response(input_len: i32) -> i32`: receives RawResult + optional var data
//!
//! Guest memory layout for on_response input:
//!   [RawResult: 40 bytes][optional postcard ResponseVarData: N bytes]
//!
//! RawResult is repr(C); the fields that are needed are read from its bytes.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Input layouts — the host's RawContext (24 bytes) and RawResult (40 bytes).
// Integers are little-endian.
// ---------------------------------------------------------------------------

const RAW_CONTEXT_BYTES: usize = 24;
/// Offset of the core's number in RawContext.
const CORE_ID: usize = 8;

const RAW_RESULT_BYTES: usize = 40;
/// Offset of the flags in RawResult.
const RESULT_FLAGS: usize = 10;
const RAW_RESULT_HAS_VAR_DATA: u8 = 0x02;

// ---------------------------------------------------------------------------
// Variable response data (postcard-encoded after RawResult when present).
// ---------------------------------------------------------------------------

/// The error and the headers. The body follows and is not decoded.
type ResponseVarData = (Option<String>, Vec<(String, String)>);

// ---------------------------------------------------------------------------
// Output spec for generate().
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct HttpRequestSpec {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

// ---------------------------------------------------------------------------
// Guest state.
// ---------------------------------------------------------------------------

struct Guest {
    counter: u64,
    targets: Vec<String>,
    output: Vec<u8>,
    token: Option<String>,
    /// Where the host writes. Never resized, so that its address stays the same.
    input: Vec<u8>,
}

thread_local! {
    static GUEST: RefCell<Guest> = RefCell::new(Guest {
        counter: 0,
        targets: Vec::new(),
        output: Vec::new(),
        token: None,
        input: vec![0; 65536],
    });
}

// ---------------------------------------------------------------------------
// Required exports.
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn get_input_buf_ptr() -> *mut u8 {
    GUEST.with_borrow_mut(|guest| guest.input.as_mut_ptr())
}

#[no_mangle]
pub extern "C" fn get_output_buf_ptr() -> *const u8 {
    GUEST.with_borrow(|guest| guest.output.as_ptr())
}

#[no_mangle]
pub extern "C" fn init(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        let input = &guest.input[..input_len as usize];
        match postcard::from_bytes::<Vec<String>>(input) {
            Ok(targets) => {
                guest.targets = targets;
                guest.counter = 0;
                guest.token = None;
                0
            }
            Err(_) => 1,
        }
    })
}

#[no_mangle]
pub extern "C" fn generate(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        if guest.targets.is_empty() || (input_len as usize) < RAW_CONTEXT_BYTES {
            return 0;
        }
        let core_id = u32::from_le_bytes(guest.input[CORE_ID..CORE_ID + 4].try_into().unwrap());

        let target_idx = (guest.counter as usize) % guest.targets.len();
        let url = format!(
            "{}?seq={}&core={}",
            guest.targets[target_idx], guest.counter, core_id
        );
        guest.counter += 1;

        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if let Some(token) = &guest.token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }

        let spec = HttpRequestSpec {
            method: "GET".to_string(),
            url,
            headers,
            body: None,
        };

        guest.output = postcard::to_allocvec(&spec).unwrap_or_default();
        guest.output.len() as u32
    })
}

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

// ---------------------------------------------------------------------------
// Response callback exports.
// ---------------------------------------------------------------------------

/// Declare what response data we need. Returns flags byte:
/// bit 0 = headers, bit 1 = body.
#[no_mangle]
pub extern "C" fn response_config() -> u32 {
    0x01 // headers only, no body
}

/// Called by the host after each response completes.
///
/// Input buffer contains:
///   [RawResult: 40 bytes][optional postcard ResponseVarData]
///
/// RawResult.flags bit 1 indicates whether var data follows.
#[no_mangle]
pub extern "C" fn on_response(input_len: u32) -> u32 {
    GUEST.with_borrow_mut(|guest| {
        let len = input_len as usize;
        if len < RAW_RESULT_BYTES {
            return 1;
        }

        if guest.input[RESULT_FLAGS] & RAW_RESULT_HAS_VAR_DATA != 0 {
            let var = &guest.input[RAW_RESULT_BYTES..len];
            if let Ok((_, headers)) = postcard::from_bytes::<ResponseVarData>(var) {
                // Extract session token from headers
                for (name, value) in headers {
                    if name.eq_ignore_ascii_case("x-session-token") {
                        guest.token = Some(value);
                    }
                }
            }
        }

        0
    })
}
