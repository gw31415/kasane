//! Drives the C ABI the way a C or Go caller does.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char};
use std::ptr;

use kasane_ffi::*;

fn s(text: &str) -> (*const u8, usize) {
    (text.as_ptr(), text.len())
}

unsafe fn check(code: i32, err: *mut c_char) {
    if code == KASANE_ERROR {
        let message = unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { kasane_string_free(err) };
        panic!("kasane error: {message}");
    }
}

unsafe fn add(batch: *mut KasaneBatch, key: &str, text: &str) {
    let mut err = ptr::null_mut();
    let (k, kl) = s(key);
    unsafe { check(kasane_batch_upsert(batch, k, kl, &mut err), err) };
    let (f, fl) = s("text");
    let (v, vl) = s(text);
    unsafe { check(kasane_batch_field(batch, f, fl, v, vl, &mut err), err) };
}

/// Sets QUERY and returns the keys and first highlights of its complete snapshot.
unsafe fn search(
    engine: *mut KasaneEngine,
    sub: *mut KasaneSubscription,
    query: &str,
) -> Vec<(String, Option<(usize, usize)>)> {
    let mut err = ptr::null_mut();
    let mut revision = 0;
    let (q, ql) = s(query);
    unsafe {
        check(
            kasane_engine_set_query(engine, q, ql, false, &mut revision, &mut err),
            err,
        )
    };
    let mut snapshot = ptr::null_mut();
    unsafe {
        check(
            kasane_engine_latest_snapshot(engine, &mut snapshot, &mut err),
            err,
        )
    };
    loop {
        let mut info = std::mem::MaybeUninit::<KasaneSnapshotInfo>::uninit();
        assert!(unsafe { kasane_snapshot_info(snapshot, info.as_mut_ptr()) });
        let info = unsafe { info.assume_init() };
        if info.query_revision == revision && info.complete {
            break;
        }
        unsafe { kasane_snapshot_free(snapshot) };
        snapshot = ptr::null_mut();
        let code = unsafe { kasane_subscription_recv(sub, 5_000, &mut snapshot, &mut err) };
        unsafe { check(code, err) };
        assert_eq!(code, KASANE_OK, "no snapshot within 5s");
    }
    let mut keys = Vec::new();
    let mut index = 0;
    loop {
        let mut result = std::mem::MaybeUninit::<KasaneResult>::uninit();
        if !unsafe { kasane_snapshot_result(snapshot, index, result.as_mut_ptr()) } {
            break;
        }
        let result = unsafe { result.assume_init() };
        let key = unsafe { std::slice::from_raw_parts(result.key, result.key_len) };
        let mut highlight = std::mem::MaybeUninit::<KasaneHighlight>::uninit();
        let first =
            unsafe { kasane_snapshot_highlight(snapshot, index, 0, highlight.as_mut_ptr()) }.then(
                || {
                    let h = unsafe { highlight.assume_init() };
                    (h.start, h.end)
                },
            );
        keys.push((String::from_utf8(key.to_vec()).unwrap(), first));
        index += 1;
    }
    unsafe { kasane_snapshot_free(snapshot) };
    keys
}

#[test]
fn search_update_and_replace_through_the_c_abi() {
    unsafe {
        assert_eq!(kasane_abi_version(), KASANE_ABI_VERSION);
        let mut err = ptr::null_mut();
        let options = kasane_options_new();
        check(kasane_options_set_worker_count(options, 2, &mut err), err);
        let mut engine = ptr::null_mut();
        check(kasane_engine_new(options, &mut engine, &mut err), err);
        kasane_options_free(options);

        let mut sub = ptr::null_mut();
        check(kasane_engine_subscribe(engine, &mut sub, &mut err), err);
        let mut source = ptr::null_mut();
        let (id, idl) = s("words");
        check(
            kasane_engine_create_source(engine, id, idl, &mut source, &mut err),
            err,
        );

        let batch = kasane_batch_new();
        add(batch, "1", "今回の予定");
        add(batch, "2", "かんたん");
        add(batch, "3", "document");
        assert_eq!(kasane_batch_len(batch), 3);
        let mut store = 0;
        check(
            kasane_source_apply(source, batch, &mut store, &mut err),
            err,
        );
        assert!(store > 0);
        assert_eq!(kasane_batch_len(batch), 0);

        let found = search(engine, sub, "kantan");
        assert_eq!(found.first().map(|f| f.0.as_str()), Some("2"));
        assert_eq!(found[0].1, Some((0, "かんたん".len())));

        let found = search(engine, sub, "doc");
        assert_eq!(found.first().map(|f| f.0.as_str()), Some("3"));

        // Remove "3"; replace the source atomically with "2" and a new "4".
        let (k, kl) = s("3");
        check(kasane_batch_remove(batch, k, kl, &mut err), err);
        check(
            kasane_source_apply(source, batch, &mut store, &mut err),
            err,
        );
        assert!(search(engine, sub, "doc").is_empty());

        let mut replace = ptr::null_mut();
        check(
            kasane_source_begin_replace(source, 1, &mut replace, &mut err),
            err,
        );
        add(batch, "2", "かんたん");
        add(batch, "4", "kantan mode");
        check(
            kasane_replace_apply(replace, batch, &mut store, &mut err),
            err,
        );
        check(kasane_replace_commit(replace, &mut store, &mut err), err);
        kasane_replace_free(replace);
        let keys: Vec<_> = search(engine, sub, "kantan")
            .into_iter()
            .map(|f| f.0)
            .collect();
        assert!(keys.contains(&"2".to_owned()) && keys.contains(&"4".to_owned()));
        assert!(search(engine, sub, "yotei").is_empty());

        // Errors come back as a message.
        let code = kasane_batch_field(batch, ptr::null(), 0, ptr::null(), 0, &mut err);
        assert_eq!(code, KASANE_ERROR);
        assert!(!err.is_null());
        kasane_string_free(err);

        kasane_batch_free(batch);
        kasane_source_free(source);
        kasane_subscription_free(sub);
        kasane_engine_free(engine);
    }
}
