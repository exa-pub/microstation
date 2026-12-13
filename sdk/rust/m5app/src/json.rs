//! Pick values out of JSON text without a parser in the app: the host does the work.
//!
//! Paths: `"main.temp"`, `"list[0].name"`, `"weather[0].description"`.

use crate::{raw, utf8_prefix};

/// Extracts the value at `path` into `out`. Strings are unescaped; numbers and booleans come as
/// text; objects/arrays as raw JSON. `None` if the path does not exist.
pub fn get<'a>(json: &str, path: &str, out: &'a mut [u8]) -> Option<&'a str> {
    let n = unsafe {
        raw::json_get(
            json.as_ptr(),
            json.len(),
            path.as_ptr(),
            path.len(),
            out.as_mut_ptr(),
            out.len(),
        )
    };
    if n < 0 {
        return None;
    }
    Some(utf8_prefix(&out[..(n as usize).min(out.len())]))
}

/// An integer value (a fractional part is dropped).
pub fn get_i32(json: &str, path: &str) -> Option<i32> {
    get_f32(json, path).map(|v| v as i32)
}

/// A number.
pub fn get_f32(json: &str, path: &str) -> Option<f32> {
    let mut b = [0u8; 32];
    crate::math::parse_f32(get(json, path, &mut b)?)
}

/// A boolean.
pub fn get_bool(json: &str, path: &str) -> Option<bool> {
    let mut b = [0u8; 8];
    match get(json, path, &mut b)? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
