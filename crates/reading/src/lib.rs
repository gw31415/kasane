//! Kana readings of Japanese text, attached to candidates as derived
//! representations so that a kana or romaji query reaches kanji.
//!
//! Query-side expansion (romaji to kana, Migemo) cannot know which words a
//! text contains, so a short or unfinished query either misses the word it is
//! heading for or expands to more dictionary words than the engine admits.
//! Reading the candidate instead turns `漢字の検索` into `かんじのけんさく`, and
//! an ordinary kana prefix such as `けんさ` then matches it like any other text.
//!
//! [`TextReadingProvider`] works on arbitrary text such as a line of a buffer:
//! every field is read, a kanji word maps back to its whole token (so `扱い`
//! is one origin for `あつかい`), and kana and other characters map back one
//! by one so highlights stay as narrow as the text allows.

use std::ops::Range;
use std::sync::Mutex;

use kasane_engine::{
    CandidateText, Confidence, OriginSpan, ProviderIdentity, RepresentationError,
    RepresentationInput, RepresentationKind, RepresentationLimits, RepresentationProvider,
};
use lindera::dictionary::load_dictionary;
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use lindera::worker::SegmentWorker;

const PROVIDER_NAME: &str = "lindera-ipadic-text";
const DICTIONARY_VERSION: &str = "ipadic-6.0.0";
const READING_RULES_VERSION: &str = "text-kana-v1";

/// Every kanji word was found in the dictionary.
const KANA_CONFIDENCE_PERCENT: u8 = 90;
const KANA_COST: u32 = 180;
/// Some kanji stayed as written because the dictionary did not know them.
const MIXED_CONFIDENCE_PERCENT: u8 = 80;
const MIXED_COST: u32 = 320;

/// Derives the kana reading of any text field that contains kanji.
pub struct TextReadingProvider {
    identity: ProviderIdentity,
    worker: Mutex<SegmentWorker>,
}

impl std::fmt::Debug for TextReadingProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextReadingProvider")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Piece {
    source: Range<usize>,
    reading: String,
    /// A kanji token maps back as one unit; anything else per character.
    whole: bool,
}

impl TextReadingProvider {
    /// Loads a Lindera IPADIC dictionary: the directory of an unpacked
    /// `lindera-ipadic-*.zip` release, or `embedded://ipadic` when the
    /// `embed-ipadic` feature built it in.
    pub fn load(dictionary: &str) -> Result<Self, String> {
        let dictionary = load_dictionary(dictionary)
            .map_err(|error| format!("cannot load IPADIC from {dictionary}: {error}"))?;
        let segmenter = Segmenter::new(Mode::Normal, dictionary, None).keep_whitespace(true);
        let identity = ProviderIdentity::new(
            PROVIDER_NAME,
            format!(
                "lindera-{}-{DICTIONARY_VERSION}-{READING_RULES_VERSION}",
                lindera::get_version()
            ),
            1,
        )
        .map_err(|error| format!("invalid reading provider identity: {error}"))?;
        Ok(Self {
            identity,
            worker: Mutex::new(segmenter.into_worker()),
        })
    }

    /// Splits TEXT into pieces covering it from start to end, or `None` when
    /// the analyzer's tokens do not line up with the text.
    fn pieces(&self, text: &str) -> Result<Option<(Vec<Piece>, bool)>, RepresentationError> {
        let mut worker = self
            .worker
            .lock()
            .map_err(|error| provider_error(error.to_string()))?;
        let mut tokens = worker
            .segment(text)
            .map_err(|error| provider_error(error.to_string()))?;
        let mut pieces = Vec::with_capacity(tokens.len());
        let mut covered = 0;
        let mut all_known = true;
        for token in &mut tokens {
            let range = token.byte_start..token.byte_end;
            if range.start != covered {
                return Ok(None);
            }
            let Some(surface) = text.get(range.clone()) else {
                return Ok(None);
            };
            covered = range.end;
            if contains_han(surface) {
                let reading = if token.word_id.is_unknown() {
                    None
                } else {
                    token
                        .get("reading")
                        .filter(|reading| credible_kana_reading(reading))
                        .map(katakana_to_hiragana)
                };
                match reading {
                    Some(reading) => pieces.push(Piece {
                        source: range,
                        reading,
                        whole: true,
                    }),
                    None => {
                        all_known = false;
                        push_characters(&mut pieces, surface, range.start);
                    }
                }
            } else {
                push_characters(&mut pieces, surface, range.start);
            }
        }
        if covered != text.len() {
            return Ok(None);
        }
        Ok(Some((pieces, all_known)))
    }
}

/// One piece per character, with katakana read as hiragana so that one kana
/// query matches both scripts inside the same reading.
fn push_characters(pieces: &mut Vec<Piece>, surface: &str, offset: usize) {
    for (index, ch) in surface.char_indices() {
        let start = offset + index;
        pieces.push(Piece {
            source: start..start + ch.len_utf8(),
            reading: katakana_to_hiragana_char(ch).to_string(),
            whole: false,
        });
    }
}

/// Joins runs of per-character pieces into one origin each, for text with
/// more characters than a representation may have origins.
fn coarsen(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut result: Vec<Piece> = Vec::new();
    for piece in pieces {
        if let Some(last) = result.last_mut()
            && !last.whole
            && !piece.whole
            && last.source.end == piece.source.start
        {
            last.source.end = piece.source.end;
            last.reading.push_str(&piece.reading);
            continue;
        }
        result.push(piece);
    }
    result
}

impl RepresentationProvider for TextReadingProvider {
    fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let text = candidate.text();
        if text.is_empty() || !contains_han(text) {
            return Ok(Vec::new());
        }
        let Some((mut pieces, all_known)) = self.pieces(text)? else {
            return Ok(Vec::new());
        };
        if !pieces.iter().any(|piece| piece.whole) {
            // No kanji word was read, so the reading would equal the text.
            return Ok(Vec::new());
        }
        let limits = RepresentationLimits::default();
        if pieces.len() > limits.max_origins {
            pieces = coarsen(pieces);
            if pieces.len() > limits.max_origins {
                return Ok(Vec::new());
            }
        }
        let mut reading = String::with_capacity(text.len());
        let mut origins = Vec::with_capacity(pieces.len());
        for piece in &pieces {
            let start = reading.len();
            reading.push_str(&piece.reading);
            origins.push(OriginSpan::new(
                candidate.field_id().clone(),
                candidate.value_index(),
                piece.source.clone(),
                start..reading.len(),
            ));
        }
        let (kind, confidence, cost) = if all_known {
            (
                RepresentationKind::ReadingKana,
                KANA_CONFIDENCE_PERCENT,
                KANA_COST,
            )
        } else {
            (
                RepresentationKind::ReadingMixed,
                MIXED_CONFIDENCE_PERCENT,
                MIXED_COST,
            )
        };
        let representation = RepresentationInput::new(
            kind,
            reading,
            origins,
            self.identity.clone(),
            Confidence::from_percent(confidence)?,
            cost,
        );
        if representation.validate(candidate, limits).is_err() {
            return Ok(Vec::new());
        }
        Ok(vec![representation])
    }
}

fn provider_error(message: String) -> RepresentationError {
    RepresentationError::ProviderFailure {
        provider: PROVIDER_NAME.to_owned(),
        message,
    }
}

/// Whether TEXT has a kanji (CJK ideograph or 〇).
#[must_use]
pub fn contains_han(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
        )
    })
}

fn credible_kana_reading(reading: &str) -> bool {
    !reading.is_empty()
        && reading
            .chars()
            .all(|ch| matches!(ch as u32, 0x3041..=0x3096 | 0x30A1..=0x30FA | 0x30FC))
}

fn katakana_to_hiragana_char(ch: char) -> char {
    match ch as u32 {
        0x30A1..=0x30F6 => char::from_u32(ch as u32 - 0x60).unwrap_or(ch),
        _ => ch,
    }
}

fn katakana_to_hiragana(text: &str) -> String {
    text.chars().map(katakana_to_hiragana_char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kasane_engine::FieldId;

    fn read(text: &str) -> Vec<RepresentationInput> {
        let provider = TextReadingProvider::load("embedded://ipadic").expect("embedded dictionary");
        let field = FieldId::new("text");
        provider
            .representations(CandidateText::new(&field, 0, text))
            .expect("reading")
    }

    fn source_of<'a>(text: &'a str, representation: &RepresentationInput, kana: &str) -> &'a str {
        let at = representation.text().find(kana).expect("kana in reading");
        let range = at..at + kana.len();
        let origin = representation
            .origins()
            .iter()
            .find(|origin| {
                origin.representation_byte_range().start <= range.start
                    && range.end <= origin.representation_byte_range().end
            })
            .expect("origin");
        &text[origin.source_byte_range().clone()]
    }

    #[test]
    fn reads_a_line_with_kanji() {
        let text = "漢字の検索と日本語の歴史";
        let representations = read(text);
        assert_eq!(representations.len(), 1);
        let reading = &representations[0];
        assert_eq!(reading.kind(), RepresentationKind::ReadingKana);
        assert_eq!(reading.text(), "かんじのけんさくとにほんごのれきし");
        assert_eq!(source_of(text, reading, "けんさく"), "検索");
        assert_eq!(source_of(text, reading, "の"), "の");
    }

    #[test]
    fn a_word_with_okurigana_maps_back_whole() {
        let text = "扱い";
        let reading = &read(text)[0];
        assert_eq!(reading.text(), "あつかい");
        assert_eq!(source_of(text, reading, "あつかい"), "扱い");
    }

    #[test]
    fn text_without_kanji_has_no_reading() {
        assert!(read("ひらがなとカタカナ and ASCII").is_empty());
        assert!(read("").is_empty());
    }

    #[test]
    fn katakana_and_ascii_keep_one_origin_per_character() {
        let text = "Go言語のテスト";
        let reading = &read(text)[0];
        assert_eq!(reading.text(), "Goげんごのてすと");
        assert_eq!(source_of(text, reading, "て"), "テ");
        assert_eq!(source_of(text, reading, "o"), "o");
    }
}
