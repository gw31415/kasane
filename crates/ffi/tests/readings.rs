//! Kana readings of the items' kanji: every prefix of a word's romaji reaches
//! the word, and the highlight covers the whole word.
#![cfg(feature = "reading")]
#![allow(unsafe_code)]

use std::collections::BTreeMap;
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

struct Fixture {
    engine: *mut KasaneEngine,
    sub: *mut KasaneSubscription,
    source: *mut KasaneSource,
    lines: Vec<&'static str>,
    /// KASANE_QUERY_* flags of every search.
    flags: u32,
}

impl Fixture {
    unsafe fn new(options: *mut KasaneOptions, lines: &[&'static str]) -> Self {
        let mut err = ptr::null_mut();
        unsafe {
            check(kasane_options_set_worker_count(options, 2, &mut err), err);
            let mut engine = ptr::null_mut();
            check(kasane_engine_new(options, &mut engine, &mut err), err);
            let mut sub = ptr::null_mut();
            check(kasane_engine_subscribe(engine, &mut sub, &mut err), err);
            let mut source = ptr::null_mut();
            let (id, idl) = s("lines");
            check(
                kasane_engine_create_source(engine, id, idl, &mut source, &mut err),
                err,
            );
            let batch = kasane_batch_new();
            for (index, line) in lines.iter().enumerate() {
                let key = index.to_string();
                let (k, kl) = s(&key);
                check(kasane_batch_upsert(batch, k, kl, &mut err), err);
                let (f, fl) = s("text");
                let (v, vl) = s(line);
                check(kasane_batch_field(batch, f, fl, v, vl, &mut err), err);
            }
            let mut store = 0;
            check(
                kasane_source_apply(source, batch, &mut store, &mut err),
                err,
            );
            kasane_batch_free(batch);
            Self {
                engine,
                sub,
                source,
                lines: lines.to_vec(),
                flags: 0,
            }
        }
    }

    /// The highlighted text of every matching line, by line.
    fn search(&self, query: &str) -> BTreeMap<&'static str, Vec<String>> {
        let mut err = ptr::null_mut();
        let mut revision = 0;
        let (q, ql) = s(query);
        let mut found = BTreeMap::new();
        unsafe {
            check(
                kasane_engine_set_query(self.engine, q, ql, self.flags, &mut revision, &mut err),
                err,
            );
            let mut snapshot = ptr::null_mut();
            check(
                kasane_engine_latest_snapshot(self.engine, &mut snapshot, &mut err),
                err,
            );
            loop {
                let mut info = std::mem::MaybeUninit::<KasaneSnapshotInfo>::uninit();
                assert!(kasane_snapshot_info(snapshot, info.as_mut_ptr()));
                let info = info.assume_init();
                if info.query_revision == revision && info.complete {
                    break;
                }
                kasane_snapshot_free(snapshot);
                snapshot = ptr::null_mut();
                let code = kasane_subscription_recv(self.sub, 5_000, &mut snapshot, &mut err);
                check(code, err);
                assert_eq!(code, KASANE_OK, "no snapshot within 5s");
            }
            let mut index = 0;
            loop {
                let mut result = std::mem::MaybeUninit::<KasaneResult>::uninit();
                if !kasane_snapshot_result(snapshot, index, result.as_mut_ptr()) {
                    break;
                }
                let result = result.assume_init();
                let key = std::slice::from_raw_parts(result.key, result.key_len);
                let line = self.lines[std::str::from_utf8(key).unwrap().parse::<usize>().unwrap()];
                let mut highlights = Vec::new();
                let mut h = 0;
                loop {
                    let mut highlight = std::mem::MaybeUninit::<KasaneHighlight>::uninit();
                    if !kasane_snapshot_highlight(snapshot, index, h, highlight.as_mut_ptr()) {
                        break;
                    }
                    let highlight = highlight.assume_init();
                    highlights.push(line[highlight.start..highlight.end].to_owned());
                    h += 1;
                }
                found.insert(line, highlights);
                index += 1;
            }
            kasane_snapshot_free(snapshot);
        }
        found
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        unsafe {
            kasane_source_free(self.source);
            kasane_subscription_free(self.sub);
            kasane_engine_free(self.engine);
        }
    }
}

const HISTORY: &str = "漢字の検索と日本語の歴史";
const HANDLE: &str = "扱い";
const SAVE: &str = "保存";

unsafe fn with_readings() -> *mut KasaneOptions {
    let options = kasane_options_new();
    let mut err = ptr::null_mut();
    let (d, dl) = s("embedded://ipadic");
    unsafe { check(kasane_options_use_readings(options, d, dl, &mut err), err) };
    options
}

fn fixture() -> Fixture {
    unsafe {
        let options = with_readings();
        let fixture = Fixture::new(options, &[HISTORY, HANDLE, SAVE]);
        kasane_options_free(options);
        fixture
    }
}

#[track_caller]
fn assert_highlights(fixture: &Fixture, query: &str, line: &str, expected: &[&str]) {
    let found = fixture.search(query);
    let Some(highlights) = found.get(line) else {
        panic!("{query:?} does not match {line:?}; it matches {found:?}");
    };
    assert_eq!(highlights, expected, "highlights of {query:?} in {line:?}");
}

#[test]
fn every_prefix_of_a_reading_reaches_the_word() {
    let fixture = fixture();
    for query in ["ke", "ken", "kens", "kensa", "kensak", "kensaku"] {
        assert_highlights(&fixture, query, HISTORY, &["検索"]);
    }
    for query in ["ni", "nih", "niho", "nihon", "nihong", "nihongo"] {
        assert_highlights(&fixture, query, HISTORY, &["日本語"]);
    }
    for query in ["ka", "kan", "kanj", "kanji"] {
        assert_highlights(&fixture, query, HISTORY, &["漢字"]);
    }
    for query in ["re", "rek", "reki", "rekis", "rekishi", "rekisi"] {
        assert_highlights(&fixture, query, HISTORY, &["歴史"]);
    }
    for query in ["ho", "hoz", "hozo", "hozon"] {
        assert_highlights(&fixture, query, SAVE, &["保存"]);
    }
}

#[test]
fn a_word_with_okurigana_is_highlighted_whole() {
    let fixture = fixture();
    for query in ["atukai", "atsukai", "atuka", "あつかい"] {
        assert_highlights(&fixture, query, HANDLE, &["扱い"]);
    }
}

#[test]
fn readings_are_off_unless_given_a_dictionary() {
    unsafe {
        let options = with_readings();
        let mut err = ptr::null_mut();
        check(
            kasane_options_use_readings(options, ptr::null(), 0, &mut err),
            err,
        );
        let fixture = Fixture::new(options, &[HISTORY]);
        kasane_options_free(options);
        assert!(fixture.search("kensa").is_empty());
    }
}

#[test]
fn all_occurrences_highlights_every_occurrence() {
    let mut fixture = unsafe {
        let options = with_readings();
        let fixture = Fixture::new(
            options,
            &[
                "検索と検索とけんさく",
                "かんたんな foo かんたんに bar かんたん",
                "kantan and kantan",
            ],
        );
        kasane_options_free(options);
        fixture
    };
    // Off by default: the best match of a term only.
    assert_eq!(fixture.search("kensa")["検索と検索とけんさく"].len(), 1);

    fixture.flags = KASANE_QUERY_ALL_OCCURRENCES;
    // けんさく is matched (and highlighted) as far as the query goes.
    assert_highlights(
        &fixture,
        "kensa",
        "検索と検索とけんさく",
        &["検索", "検索", "けんさ"],
    );
    assert_highlights(
        &fixture,
        "kantan",
        "かんたんな foo かんたんに bar かんたん",
        &["かんたん", "かんたん", "かんたん"],
    );
    assert_highlights(
        &fixture,
        "kantan",
        "kantan and kantan",
        &["kantan", "kantan"],
    );
}

/// The rules of a Dvorak JP table (skkeleton), as Replace edits.
const DVORAK: &[(&str, &str)] = &[
    ("ca", "か"),
    ("ci", "き"),
    ("cu", "く"),
    ("ce", "け"),
    ("co", "こ"),
    ("cna", "きゃ"),
    ("cnu", "きゅ"),
    ("cno", "きょ"),
    ("gna", "ぎゃ"),
    ("gnu", "ぎゅ"),
    ("gno", "ぎょ"),
    ("hna", "ひゃ"),
    ("hnu", "ひゅ"),
    ("hno", "ひょ"),
    ("nha", "にゃ"),
    ("nhu", "にゅ"),
    ("nho", "にょ"),
    ("sha", "しゃ"),
    ("shu", "しゅ"),
    ("sho", "しょ"),
    ("zha", "じゃ"),
    ("zhu", "じゅ"),
    ("zho", "じょ"),
];

#[test]
fn ascii_followed_by_a_kanji_word_is_highlighted_whole() {
    let lines = ["GNU形式", "Go標準", "形式", "標準"];
    let standard = fixture_of(&lines, &[]);
    for query in ["gnuk", "gnukei", "gnukeisiki", "gnuけいしき"] {
        assert_highlights(&standard, query, "GNU形式", &["GNU形式"]);
    }
    for query in ["goh", "gohyou", "gohyoujun", "gohyoujunn"] {
        assert_highlights(&standard, query, "Go標準", &["Go標準"]);
    }
    assert_highlights(&standard, "gnu", "GNU形式", &["GNU"]);

    // gnu is ぎゅ in this table, and still the ASCII of GNU.
    let dvorak = fixture_of(&lines, DVORAK);
    for query in ["gnuc", "gnuce", "gnucei", "gnuceisici"] {
        assert_highlights(&dvorak, query, "GNU形式", &["GNU形式"]);
    }
    for query in ["goh", "gohn", "gohnou", "gohnouzhun"] {
        assert_highlights(&dvorak, query, "Go標準", &["Go標準"]);
    }
}

fn fixture_of(lines: &[&'static str], rules: &[(&str, &str)]) -> Fixture {
    unsafe {
        let options = with_readings();
        let mut err = ptr::null_mut();
        for (key, kana) in rules {
            let (k, kl) = s(key);
            let (v, vl) = s(kana);
            check(
                kasane_options_romaji_rule(options, 1, k, kl, v, vl, &mut err),
                err,
            );
        }
        let fixture = Fixture::new(options, lines);
        kasane_options_free(options);
        fixture
    }
}
