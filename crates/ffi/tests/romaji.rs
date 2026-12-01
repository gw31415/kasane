//! Romaji rules of an input method on top of the standard table.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char};
use std::ptr;

use kasane_ffi::*;

fn s(text: &str) -> (*const u8, usize) {
    (text.as_ptr(), text.len())
}

/// The error message of a failed call, or None.
unsafe fn error(code: i32, err: *mut c_char) -> Option<String> {
    if code != KASANE_ERROR {
        return None;
    }
    let message = unsafe { CStr::from_ptr(err) }
        .to_string_lossy()
        .into_owned();
    unsafe { kasane_string_free(err) };
    Some(message)
}

unsafe fn rule(options: *mut KasaneOptions, op: i32, key: &str, kana: &str) -> Option<String> {
    let mut err = ptr::null_mut();
    let (k, kl) = s(key);
    let (v, vl) = s(kana);
    unsafe {
        error(
            kasane_options_romaji_rule(options, op, k, kl, v, vl, &mut err),
            err,
        )
    }
}

#[test]
fn rules_are_checked_when_given_and_the_engine_starts_with_them() {
    unsafe {
        let options = kasane_options_new();
        assert_eq!(rule(options, 1, "ca", "か"), None);
        assert_eq!(rule(options, 0, "cna", "きゃ"), None);
        assert_eq!(rule(options, 2, "z/", ""), None);
        assert!(rule(options, 1, "", "か").is_some(), "an empty key");
        assert!(rule(options, 0, "ca", "").is_some(), "no kana to add");
        assert!(rule(options, 7, "ca", "か").is_some(), "an unknown op");
        let mut engine = ptr::null_mut();
        let mut err = ptr::null_mut();
        assert_eq!(
            error(kasane_engine_new(options, &mut engine, &mut err), err),
            None
        );
        kasane_engine_free(engine);
        kasane_options_free(options);
    }
}
