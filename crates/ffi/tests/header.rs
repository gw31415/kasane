//! `include/kasane.h` is generated from `src/lib.rs` by cbindgen. This test
//! regenerates it and fails when the committed header differs, so the C
//! declarations cannot drift from the Rust ones. Run it with
//! `KASANE_BLESS_HEADER=1` to rewrite the header after changing the ABI.

use std::env;
use std::fs;
use std::path::PathBuf;

#[test]
fn committed_header_matches_cbindgen_output() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config = cbindgen::Config::from_file(crate_dir.join("cbindgen.toml"))
        .expect("cbindgen.toml should parse");
    let bindings = cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .expect("cbindgen should generate the header");
    let mut generated = Vec::new();
    bindings.write(&mut generated);
    let generated = String::from_utf8(generated).expect("the header is UTF-8");

    let header = crate_dir.join("include/kasane.h");
    if env::var_os("KASANE_BLESS_HEADER").is_some() {
        fs::write(&header, &generated).expect("include/kasane.h should be writable");
        return;
    }
    let committed = fs::read_to_string(&header).expect("include/kasane.h should exist");
    assert!(
        committed == generated,
        "include/kasane.h is out of date; rerun this test with KASANE_BLESS_HEADER=1"
    );
}
