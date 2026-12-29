//! What the scanner derives from a raw path: the work code in a directory
//! name, display text, a natural sort key and the track kind.

use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

/// The first `RJ`, `BJ` or `VJ` code with 6 to 8 digits in a directory
/// name, normalized the way DLsite writes it: numbers from 1000000 on have
/// 8 digits, older ones 6. So `RJ0123456` and `rj123456` are both
/// `RJ123456`, the code the import derives from the old work ID.
pub fn work_code(name: &str) -> Option<String> {
    work_codes(name).next()
}

/// Every code in `name`, in order and normalized like [`work_code`].
pub fn work_codes(name: &str) -> impl Iterator<Item = String> + '_ {
    let bytes = name.as_bytes();
    (0..bytes.len().saturating_sub(7)).filter_map(move |i| {
        let first = bytes[i];
        let prefix = match first {
            b'R' | b'r' => 'R',
            b'B' | b'b' => 'B',
            b'V' | b'v' => 'V',
            _ => return None,
        };
        if !matches!(bytes[i + 1], b'J' | b'j') {
            return None;
        }
        // A letter before the prefix makes it part of a longer word.
        if i > 0 && bytes[i - 1].is_ascii_alphabetic() {
            return None;
        }
        let mut digits = 0usize;
        let mut n = 0u64;
        for &b in &bytes[i + 2..] {
            if !b.is_ascii_digit() {
                break;
            }
            digits += 1;
            if digits <= 8 {
                n = n * 10 + u64::from(b - b'0');
            } else {
                return None;
            }
        }
        if !(6..=8).contains(&digits) || n == 0 {
            return None;
        }
        let width = if n >= 1_000_000 { 8 } else { 6 };
        let mut out = String::with_capacity(2 + width);
        out.push(prefix);
        out.push('J');
        use std::fmt::Write;
        let _ = write!(out, "{n:0width$}");
        Some(out)
    })
}

/// Text for showing and searching a raw path. Valid UTF-8 is kept as is.
/// Anything else is decoded with a guessed legacy encoding (old works use
/// GBK or Shift_JIS), which only affects display: files are always opened
/// by their raw bytes. NFC makes visually equal names search equally.
///
/// Each `/`-separated component is decoded on its own: a GBK file name in
/// a UTF-8 directory must not drag the directory name into GBK too, or the
/// file would show up under a different directory than its siblings.
pub fn display_text(raw: &[u8]) -> String {
    // ASCII is valid UTF-8 and already NFC, avoiding component splits and
    // Unicode normalization tables on the dominant fast path.
    if raw.is_ascii() {
        // SAFETY: ASCII bytes are always valid UTF-8.
        return unsafe { String::from_utf8_unchecked(raw.to_vec()) };
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        if is_nfc_quick(s.chars()) == IsNormalized::Yes {
            return s.to_owned();
        }
        return s.nfc().collect();
    }
    raw.split(|b| *b == b'/')
        .map(decode_component)
        .collect::<Vec<_>>()
        .join("/")
        .nfc()
        .collect()
}

fn decode_component(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => {
            let mut detector =
                chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
            detector.feed(raw, true);
            let encoding = detector.guess(None, chardetng::Utf8Detection::Deny);
            encoding.decode_without_bom_handling(raw).0.into_owned()
        }
    }
}

/// A key that sorts `Tr2` before `Tr10` under plain byte comparison, so
/// SQLite can order tracks without a custom collation. Each run of digits
/// becomes its length (two digits) followed by the digits without leading
/// zeros, and letters are lowercased. Files in one directory share its
/// prefix, so they stay together.
pub fn sort_key(display: &str) -> String {
    let bytes = display.as_bytes();
    let mut key = String::with_capacity(bytes.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            // Strip leading ASCII zeros, keeping a single '0' if all zeros.
            let mut nz = start;
            while nz < i && bytes[nz] == b'0' {
                nz += 1;
            }
            let trimmed = if nz == i { "0" } else { &display[nz..i] };
            // Runs longer than 99 digits are not track numbers; cap the
            // length field so the key stays well formed.
            let len = trimmed.len().min(99);
            key.push((b'0' + (len / 10) as u8) as char);
            key.push((b'0' + (len % 10) as u8) as char);
            key.push_str(trimmed);
        } else if b < 0x80 {
            key.push(b.to_ascii_lowercase() as char);
            i += 1;
        } else {
            let ch = display[i..].chars().next().expect("valid UTF-8");
            i += ch.len_utf8();
            if ch.is_lowercase() {
                key.push(ch);
            } else {
                key.extend(ch.to_lowercase());
            }
        }
    }
    key
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Video,
    Subtitle,
    Image,
    Text,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Subtitle => "subtitle",
            Self::Image => "image",
            Self::Text => "text",
            Self::Other => "other",
        }
    }

    /// Decided by extension only. ffprobe confirms the codec later.
    pub fn of(name: &str) -> Self {
        Self::of_bytes(name.as_bytes())
    }

    /// Extension classification directly on raw path bytes, avoiding display
    /// text decoding when only the kind is needed.
    pub fn of_bytes(raw: &[u8]) -> Self {
        let Some(dot) = raw.iter().rposition(|&b| b == b'.') else {
            return Self::Other;
        };
        let ext = &raw[dot + 1..];
        if ext.is_empty() || ext.len() > 4 {
            return Self::Other;
        }
        let mut lower = [0u8; 4];
        for (dst, &src) in lower.iter_mut().zip(ext) {
            *dst = src.to_ascii_lowercase();
        }
        match &lower[..ext.len()] {
            b"mp3" | b"wav" | b"flac" | b"m4a" | b"aac" | b"ogg" | b"oga" | b"opus" | b"wma"
            | b"ape" | b"aif" | b"aiff" | b"alac" | b"dsf" | b"tta" | b"wv" => Self::Audio,
            b"mp4" | b"m4v" | b"mkv" | b"webm" | b"avi" | b"mov" | b"wmv" | b"flv" | b"ts"
            | b"mpg" | b"mpeg" => Self::Video,
            b"lrc" | b"srt" | b"vtt" | b"ass" | b"ssa" => Self::Subtitle,
            b"jpg" | b"jpeg" | b"png" | b"gif" | b"webp" | b"bmp" => Self::Image,
            b"txt" | b"md" | b"html" | b"htm" | b"pdf" => Self::Text,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_in_directory_names() {
        assert_eq!(work_code("RJ123456").as_deref(), Some("RJ123456"));
        assert_eq!(
            work_code("[circle] rj01234567 title").as_deref(),
            Some("RJ01234567")
        );
        assert_eq!(work_code("RJ0123456-folder").as_deref(), Some("RJ123456"));
        assert_eq!(work_code("VJ01246802").as_deref(), Some("VJ01246802"));
        assert_eq!(work_code("BJ000123").as_deref(), Some("BJ000123"));
        assert_eq!(work_code("音声RJ"), None);
        assert_eq!(work_code("RJ12345"), None, "too few digits");
        assert_eq!(work_code("RJ123456789"), None, "too many digits");
        assert_eq!(work_code("CRJ123456"), None, "part of a longer word");
        let codes: Vec<String> = work_codes("RJ0123456_img_main rj01000001 xVJ123456").collect();
        assert_eq!(codes, ["RJ123456", "RJ01000001"]);
        assert_eq!(work_code("RJ000000"), None);
        assert_eq!(
            work_code("x RJ12 then BJ654321").as_deref(),
            Some("BJ654321")
        );
    }

    #[test]
    fn display_text_decodes_legacy_encodings() {
        assert_eq!(display_text("mp3/01.mp3".as_bytes()), "mp3/01.mp3");
        // "测试" in GBK.
        assert_eq!(display_text(b"\xb2\xe2\xca\xd4.mp3"), "测试.mp3");
        // A GBK name inside a UTF-8 directory keeps the directory intact.
        let mut mixed = "音声/".as_bytes().to_vec();
        mixed.extend_from_slice(b"\xb2\xe2\xca\xd4.mp3");
        assert_eq!(display_text(&mixed), "音声/测试.mp3");
        // NFD "が" becomes NFC.
        assert_eq!(display_text("か\u{3099}".as_bytes()), "が");
    }

    #[test]
    fn natural_order() {
        let mut names = [
            "Tr10.mp3",
            "tr2.mp3",
            "Tr1.mp3",
            "Tr02b.mp3",
            "a/x.mp3",
            "a.mp3",
        ];
        names.sort_by_key(|n| sort_key(n));
        assert_eq!(
            names,
            [
                "a.mp3",
                "a/x.mp3",
                "Tr1.mp3",
                "tr2.mp3",
                "Tr02b.mp3",
                "Tr10.mp3"
            ]
        );
        assert_eq!(sort_key("x007"), sort_key("X7"));
    }

    #[test]
    fn kinds() {
        assert_eq!(Kind::of("a/01.MP3"), Kind::Audio);
        assert_eq!(Kind::of("v.mp4"), Kind::Video);
        assert_eq!(Kind::of("01.lrc"), Kind::Subtitle);
        assert_eq!(Kind::of("cover.JPG"), Kind::Image);
        assert_eq!(Kind::of("readme.txt"), Kind::Text);
        assert_eq!(Kind::of("noext"), Kind::Other);
        assert_eq!(Kind::of("font.ttf"), Kind::Other);
    }
}
