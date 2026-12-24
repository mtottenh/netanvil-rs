//! A first WASM plugin: the users of a small shop.
//!
//! Nine requests in ten look at an item, the tenth orders one. If the server
//! hands out a session token, all further requests carry it.

use std::cell::RefCell;

use serde::Serialize;

/// The request to send. The host reads the fields in this order, as postcard
/// stores no names.
#[derive(Serialize)]
struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

/// What `on_response` reads of the data that follows the 40 fixed bytes of a
/// response: the error and the headers. The body comes after them.
type ErrorAndHeaders = (Option<String>, Vec<(String, String)>);

/// Everything the plugin keeps between calls.
struct Plugin {
    /// The host writes the arguments of a call here.
    input: Vec<u8>,
    /// The host reads the request from here.
    output: Vec<u8>,
    base: String,
    token: Option<String>,
}

thread_local! {
    // A module runs on a single thread, so there is one of these per instance.
    static PLUGIN: RefCell<Plugin> = RefCell::new(Plugin {
        // Never resized, so that its address stays the same.
        input: vec![0; 65536],
        output: Vec::new(),
        base: String::new(),
        token: None,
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

/// Called once, with the values of `--url`. 0 means success.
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

/// Called for every request. Returns the length of the encoded request.
#[no_mangle]
pub extern "C" fn generate(_input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        // The input begins with the number of the request.
        let request_id = u64::from_le_bytes(plugin.input[..8].try_into().unwrap());
        let user = request_id % 1000;
        let item = request_id % 50;

        let mut headers = vec![("X-User".to_string(), format!("user-{user}"))];
        if let Some(token) = &plugin.token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }

        let request = if request_id % 10 == 9 {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
            Request {
                method: "POST".to_string(),
                url: format!("{}/orders", plugin.base),
                headers,
                body: Some(format!(r#"{{"user":{user},"item":{item}}}"#).into_bytes()),
            }
        } else {
            Request {
                method: "GET".to_string(),
                url: format!("{}/items/{item}", plugin.base),
                headers,
                body: None,
            }
        };

        plugin.output = postcard::to_allocvec(&request).expect("a request can be encoded");
        plugin.output.len() as u32
    })
}

/// Optional: what `on_response` wants to see. 1 = headers, 2 = body.
#[no_mangle]
pub extern "C" fn response_config() -> u32 {
    1
}

/// Optional: called with the result of every request.
#[no_mangle]
pub extern "C" fn on_response(input_len: u32) -> u32 {
    PLUGIN.with_borrow_mut(|plugin| {
        let input = &plugin.input[..input_len as usize];
        // Bit 1 of byte 10 says that headers, body or an error follow.
        if input[10] & 2 == 0 {
            return 0;
        }
        let Ok((_, headers)) = postcard::from_bytes::<ErrorAndHeaders>(&input[40..]) else {
            return 1;
        };
        for (name, value) in headers {
            // Names of response headers are in lower case.
            if name == "x-session-token" {
                plugin.token = Some(value);
            }
        }
        0
    })
}
