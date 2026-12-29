//! Subtitle files to WebVTT for `/api/tracks/{id}/subtitle`.
//!
//! lrc, srt and vtt become WebVTT. ass also becomes WebVTT with only its
//! text. With `format=ass` the route serves the ass file as it is instead,
//! for JASSUB to render over video.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Largest subtitle file read. Real lyric and subtitle files are far below.
pub const MAX_SUBTITLE_BYTES: usize = 4 << 20;
/// Largest WebVTT produced. An lrc line can carry many timestamps and so
/// repeat its text, which must not turn a small file into a huge response.
pub const MAX_WEBVTT_BYTES: usize = 8 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    Lrc,
    Srt,
    Vtt,
    Ass,
}

impl SubtitleFormat {
    /// From a file extension, case-insensitively. `ssa` is read as ass.
    pub fn from_extension(ext: &str) -> Option<Self> {
        if ext.eq_ignore_ascii_case("lrc") {
            Some(Self::Lrc)
        } else if ext.eq_ignore_ascii_case("srt") {
            Some(Self::Srt)
        } else if ext.eq_ignore_ascii_case("vtt") {
            Some(Self::Vtt)
        } else if ext.eq_ignore_ascii_case("ass") || ext.eq_ignore_ascii_case("ssa") {
            Some(Self::Ass)
        } else {
            None
        }
    }
}

/// Decodes subtitle bytes. A BOM wins, then valid UTF-8, then the encoding
/// chardetng guesses, which covers the Shift_JIS and GBK files common in
/// this library.
pub fn decode(bytes: &[u8]) -> String {
    if let Some((encoding, bom)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding
            .decode_without_bom_handling(&bytes[bom..])
            .0
            .into_owned();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    let encoding = detector.guess(None, chardetng::Utf8Detection::Deny);
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

/// Converts decoded subtitle text to WebVTT.
pub fn to_webvtt(format: SubtitleFormat, text: &str) -> String {
    let text: Cow<'_, str> = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    let mut out = String::with_capacity((text.len() + 64).min(MAX_WEBVTT_BYTES));
    out.push_str("WEBVTT\n");
    match format {
        SubtitleFormat::Lrc => lrc_to_webvtt(&text, &mut out),
        SubtitleFormat::Srt | SubtitleFormat::Vtt => srt_or_vtt_to_webvtt(&text, &mut out),
        SubtitleFormat::Ass => ass_to_webvtt(&text, &mut out),
    }
    out
}

/// Appends one cue block to `out`, rolling back and returning `false` if the
/// escaped output exceeds `MAX_WEBVTT_BYTES`.
fn push_cue(out: &mut String, start: u64, end: u64, text: &str) -> bool {
    let saved = out.len();
    out.push('\n');
    write_timestamp(out, start);
    out.push_str(" --> ");
    write_timestamp(out, end);
    out.push('\n');
    write_escaped(out, text, MAX_WEBVTT_BYTES);
    out.push('\n');
    // Measured after escaping, which can make text five times longer.
    if out.len() > MAX_WEBVTT_BYTES {
        out.truncate(saved);
        return false;
    }
    true
}

/// How long the last lrc line stays up, since lrc has no end times.
const LAST_LRC_LINE_MS: u64 = 5000;

fn lrc_to_webvtt(text: &str, out: &mut String) {
    let mut timed: Vec<(u64, &str)> = Vec::new();
    let mut stamps: Vec<u64> = Vec::new();
    let mut offset: i64 = 0;
    for line in text.lines() {
        let mut rest = line.trim();
        stamps.clear();
        while let Some(tag) = rest.strip_prefix('[') {
            let Some(close) = tag.find(']') else { break };
            let inner = &tag[..close];
            if let Some(ms) = lrc_time(inner) {
                stamps.push(ms);
            } else if stamps.is_empty() && is_lrc_tag(inner) {
                if let Some(value) = inner.strip_prefix("offset:") {
                    offset = value.trim().parse().unwrap_or(0);
                }
            } else {
                // Brackets after the timestamps are lyric text, such as a
                // sound cue like `[door opens]`.
                break;
            }
            rest = &tag[close + 1..];
        }
        if stamps.is_empty() {
            continue;
        }
        let body = rest.trim();
        for &stamp in &stamps {
            timed.push((stamp, body));
        }
    }
    // A positive offset shows lyrics earlier.
    let shift = |ms: u64| {
        u64::try_from(i128::from(ms) - i128::from(offset))
            .unwrap_or(0)
            .min(MAX_TIME_MS)
    };
    timed.sort_by_key(|(ms, _)| *ms);
    // Walk equal-timestamp runs in one linear pass so an original and its
    // translation sharing a timestamp both last until the next distinct time.
    let mut i = 0;
    while i < timed.len() {
        let start = timed[i].0;
        let mut j = i + 1;
        while j < timed.len() && timed[j].0 == start {
            j += 1;
        }
        let end = timed
            .get(j)
            .map_or(start + LAST_LRC_LINE_MS, |&(next, _)| next);
        let shifted_start = shift(start);
        let shifted_end = shift(end.max(start));
        for &(_, line) in &timed[i..j] {
            if line.is_empty() {
                continue;
            }
            if !push_cue(out, shifted_start, shifted_end, line) {
                return;
            }
        }
        i = j;
    }
}

/// An ID tag such as `ti:Title` or `offset:500`.
fn is_lrc_tag(inner: &str) -> bool {
    inner
        .split_once(':')
        .is_some_and(|(key, _)| !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphabetic()))
}

/// `mm:ss`, `mm:ss.xx` or `mm:ss.xxx`.
fn lrc_time(text: &str) -> Option<u64> {
    let (minutes, seconds) = text.split_once(':')?;
    let minutes: u64 = minutes.trim().parse().ok()?;
    let (whole, fraction) = seconds.split_once(['.', ':']).unwrap_or((seconds, ""));
    let whole: u64 = whole.trim().parse().ok()?;
    if whole >= 60 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction[..3].parse::<u64>().ok()?,
    };
    within_limit(
        minutes
            .checked_mul(60)?
            .checked_add(whole)?
            .checked_mul(1000)?
            .checked_add(ms)?,
    )
}

/// Longest time accepted in a subtitle, far beyond any real track. Larger
/// values are rejected so later arithmetic cannot overflow.
const MAX_TIME_MS: u64 = 1000 * 3600 * 1000;

fn within_limit(ms: u64) -> Option<u64> {
    (ms <= MAX_TIME_MS).then_some(ms)
}

/// srt and vtt share the `start --> end` line followed by text lines.
/// WebVTT input escapes `&`, `<` and `>`, and srt files often carry the same
/// HTML entities, so entities are decoded first and escaped once on output.
fn srt_or_vtt_to_webvtt(text: &str, out: &mut String) {
    let mut lines = text.lines().peekable();
    let mut joined = String::new();
    while let Some(line) = lines.next() {
        let Some((start, end)) = line.split_once("-->") else {
            continue;
        };
        let (Some(start), Some(end)) = (
            clock(start),
            clock(end.split_whitespace().next().unwrap_or("")),
        ) else {
            continue;
        };
        joined.clear();
        let mut count = 0usize;
        while let Some(next) = lines.peek() {
            if next.trim().is_empty() {
                break;
            }
            let raw = lines.next().unwrap_or_default();
            let stripped = strip_tags(raw);
            let clean = unescape(&stripped);
            if count > 0 {
                joined.push('\n');
            }
            joined.push_str(&clean);
            count += 1;
        }
        if count > 0 && !push_cue(out, start, end.max(start), &joined) {
            return;
        }
    }
}

/// `hh:mm:ss,mmm`, `hh:mm:ss.mmm` or `mm:ss.mmm`.
fn clock(text: &str) -> Option<u64> {
    let s = text.trim();
    let (a, rest) = s.split_once(':')?;
    let (h, m, sec_str) = match rest.split_once(':') {
        Some((b, c)) => {
            if c.contains(':') {
                return None;
            }
            (a.parse::<u64>().ok()?, b.parse::<u64>().ok()?, c)
        }
        None => (0, a.parse::<u64>().ok()?, rest),
    };
    let (whole_str, fraction) = sec_str.split_once(['.', ',']).unwrap_or((sec_str, "0"));
    let whole: u64 = whole_str.parse().ok()?;
    let ms: u64 = if fraction.len() >= 3 {
        let prefix = fraction.get(..3)?;
        if prefix.contains(',') {
            return None;
        }
        prefix.parse::<u64>().ok()?
    } else {
        let mut buf = [b'0'; 3];
        buf[..fraction.len()].copy_from_slice(fraction.as_bytes());
        std::str::from_utf8(&buf).ok()?.parse::<u64>().ok()?
    };
    let minutes = h.checked_mul(60)?.checked_add(m)?;
    within_limit(
        minutes
            .checked_mul(60)?
            .checked_add(whole)?
            .checked_mul(1000)?
            .checked_add(ms)?,
    )
}

/// Removes srt's `<i>`-style tags and WebVTT's cue tags, which the output
/// would read differently. A `<` that starts no tag, as in `1 < 2` or `<3`,
/// is text and is escaped on output like any other.
fn strip_tags(line: &str) -> Cow<'_, str> {
    let Some(first) = line.find('<') else {
        return Cow::Borrowed(line);
    };
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..first]);
    let mut rest = &line[first..];
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find(['<', '>']) {
            Some(end) if after[end..].starts_with('>') && is_tag(&after[..end]) => {
                rest = &after[end + 1..];
            }
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Whether what sits between `<` and `>` is a tag: a name, optionally
/// closing, ending the text or followed by whitespace and attributes, a `/`
/// that closes the tag itself, or a WebVTT class (`i`, `/font`,
/// `font color="red"`, `br/`, `c.yellow`, `v Speaker`). A WebVTT timestamp
/// such as `00:01.500` counts too.
fn is_tag(inner: &str) -> bool {
    if inner.starts_with(|c: char| c.is_ascii_digit()) {
        return inner.contains(':')
            && inner
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b':' || b == b'.');
    }
    let name = inner.strip_prefix('/').unwrap_or(inner);
    let len = name
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(name.len());
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name[len..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == '.' || c == '/')
}

fn ass_to_webvtt(text: &str, out: &mut String) {
    let mut field_count: usize = 0;
    let mut start_idx: Option<usize> = None;
    let mut end_idx: Option<usize> = None;
    let mut text_idx: Option<usize> = None;
    let mut in_events = false;
    let mut arena = String::with_capacity(text.len() / 2);
    let mut entries: Vec<(u64, u64, usize, usize)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(format) = line.strip_prefix("Format:") {
            field_count = 0;
            start_idx = None;
            end_idx = None;
            text_idx = None;
            for (i, field) in format.split(',').enumerate() {
                let f = field.trim();
                if start_idx.is_none() && f.eq_ignore_ascii_case("start") {
                    start_idx = Some(i);
                } else if end_idx.is_none() && f.eq_ignore_ascii_case("end") {
                    end_idx = Some(i);
                } else if text_idx.is_none() && f.eq_ignore_ascii_case("text") {
                    text_idx = Some(i);
                }
                field_count = i + 1;
            }
            continue;
        }
        let Some(dialogue) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let (Some(si), Some(ei), Some(ti)) = (start_idx, end_idx, text_idx) else {
            continue;
        };
        // Text is the last field and may itself contain commas.
        let mut start = None;
        let mut end = None;
        let mut body = None;
        for (i, val) in dialogue.splitn(field_count, ',').enumerate() {
            if i == si {
                start = Some(val.trim());
            } else if i == ei {
                end = Some(val.trim());
            } else if i == ti {
                body = Some(val.trim());
            }
        }
        let (Some(start), Some(end), Some(body)) = (start, end, body) else {
            continue;
        };
        let (Some(start), Some(end)) = (clock(start), clock(end)) else {
            continue;
        };
        let stripped = strip_ass_overrides(body);
        if !stripped.trim().is_empty() {
            let from = arena.len();
            arena.push_str(&stripped);
            let to = arena.len();
            entries.push((start, end.max(start), from, to));
        }
    }
    entries.sort_by_key(|e| e.0);
    for (start, end, from, to) in entries {
        if !push_cue(out, start, end, &arena[from..to]) {
            return;
        }
    }
}

/// Drops `{\...}` override blocks and turns `\N` and `\n` into line breaks.
fn strip_ass_overrides(text: &str) -> Cow<'_, str> {
    let has_brace = text.contains('{');
    let has_slash = text.contains('\\');
    if !has_brace && !has_slash {
        return Cow::Borrowed(text);
    }
    if !has_brace {
        return replace_ass_escapes(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if depth == 0 {
                    out.push_str(&text[start..i]);
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    if depth == 0 {
        out.push_str(&text[start..]);
    }
    if !out.contains('\\') {
        return Cow::Owned(out);
    }
    match replace_ass_escapes(&out) {
        Cow::Borrowed(_) => Cow::Owned(out),
        Cow::Owned(s) => Cow::Owned(s),
    }
}

fn replace_ass_escapes(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut out: Option<String> = None;
    let mut start = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            let repl = match bytes[i + 1] {
                b'N' | b'n' => Some('\n'),
                b'h' => Some(' '),
                _ => None,
            };
            if let Some(ch) = repl {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                buf.push_str(&text[start..i]);
                buf.push(ch);
                i += 2;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[start..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

/// Decodes the character references subtitle files use: the common named
/// ones and decimal or hex numeric ones. Anything else is left as text.
fn unescape(text: &str) -> Cow<'_, str> {
    let Some(first) = text.find('&') else {
        return Cow::Borrowed(text);
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    let mut rest = &text[first..];
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest
            // Only the next few bytes can hold a terminator, so a cue full
            // of bare ampersands stays linear.
            .get(
                1..rest.as_bytes()[..rest.len().min(11)]
                    .iter()
                    .position(|&b| b == b';')
                    .unwrap_or(0),
            )
            .and_then(|name| {
                let ch = match name {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    "lrm" => '\u{200e}',
                    "rlm" => '\u{200f}',
                    _ => {
                        let number = name.strip_prefix('#')?;
                        let code = match number.strip_prefix(['x', 'X']) {
                            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                            None => number.parse().ok()?,
                        };
                        char::from_u32(code)?
                    }
                };
                Some((ch, name.len() + 2))
            });
        match decoded {
            Some((ch, len)) => {
                out.push(ch);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn write_timestamp(out: &mut String, ms: u64) {
    let h = ms / 3_600_000;
    let m = (ms / 60_000) % 60;
    let s = (ms / 1000) % 60;
    let frac = ms % 1000;
    if h < 100 {
        let buf = [
            b'0' + (h / 10) as u8,
            b'0' + (h % 10) as u8,
            b':',
            b'0' + (m / 10) as u8,
            b'0' + (m % 10) as u8,
            b':',
            b'0' + (s / 10) as u8,
            b'0' + (s % 10) as u8,
            b'.',
            b'0' + (frac / 100) as u8,
            b'0' + ((frac / 10) % 10) as u8,
            b'0' + (frac % 10) as u8,
        ];
        out.push_str(std::str::from_utf8(&buf).expect("digits are ASCII"));
    } else {
        let _ = write!(out, "{h:02}:{m:02}:{s:02}.{frac:03}");
    }
}

/// Cue text must not contain `-->` or blank lines, and `<` and `&` start
/// markup in WebVTT. Stops early once `out` exceeds `limit`.
fn write_escaped(out: &mut String, text: &str, limit: usize) {
    let mut first = true;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        let bytes = line.as_bytes();
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            let repl = match b {
                b'&' => "&amp;",
                b'<' => "&lt;",
                b'>' => "&gt;",
                _ => continue,
            };
            out.push_str(&line[start..i]);
            out.push_str(repl);
            start = i + 1;
            if out.len() > limit {
                return;
            }
        }
        out.push_str(&line[start..]);
        if out.len() > limit {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc_lines_become_cues_ending_at_the_next_line() {
        let vtt = to_webvtt(
            SubtitleFormat::Lrc,
            "[ti:title]\n[00:01.50]first\n[00:04.00][01:00.00]second & more\n[00:05.000]\n",
        );
        assert_eq!(
            vtt,
            "WEBVTT\n\n00:00:01.500 --> 00:00:04.000\nfirst\n\n\
             00:00:04.000 --> 00:00:05.000\nsecond &amp; more\n\n\
             00:01:00.000 --> 00:01:05.000\nsecond &amp; more\n"
        );
    }

    #[test]
    fn lrc_offset_shifts_every_line() {
        let vtt = to_webvtt(SubtitleFormat::Lrc, "[offset:500]\n[00:02.00]a\n");
        assert!(vtt.contains("00:00:01.500 --> 00:00:06.500"), "{vtt}");
    }

    #[test]
    fn srt_becomes_vtt_without_tags_or_indices() {
        let vtt = to_webvtt(
            SubtitleFormat::Srt,
            "1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>hello</i>\r\nworld\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\n-->\r\n",
        );
        assert_eq!(
            vtt,
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nhello\nworld\n\n00:00:03.000 --> 00:00:04.000\n--&gt;\n"
        );
    }

    #[test]
    fn a_less_than_sign_that_starts_no_tag_is_kept() {
        let vtt = to_webvtt(
            SubtitleFormat::Srt,
            "1\n00:00:01,000 --> 00:00:02,000\n1 < 2\n<3 <i>文字</i>\na<b, c > d\n",
        );
        assert!(
            vtt.ends_with("\n1 &lt; 2\n&lt;3 文字\na&lt;b, c &gt; d\n"),
            "{vtt}"
        );
        // Attributes may follow a tab as well as a space, and a tag may
        // close itself.
        let vtt = to_webvtt(
            SubtitleFormat::Srt,
            "1\n00:00:01,000 --> 00:00:02,000\n<font\tcolor=\"red\">文字</font><br/>あ<br />\n",
        );
        assert!(vtt.ends_with("\n文字あ\n"), "{vtt}");
        // A WebVTT cue timestamp is a tag too.
        let vtt = to_webvtt(
            SubtitleFormat::Vtt,
            "WEBVTT\n\n00:01.000 --> 00:02.000\none <00:01.500>two\n",
        );
        assert!(vtt.ends_with("\none two\n"), "{vtt}");
    }

    #[test]
    fn vtt_is_normalized_and_settings_are_dropped() {
        let vtt = to_webvtt(
            SubtitleFormat::Vtt,
            "WEBVTT\n\nNOTE x\n\n00:01.000 --> 00:02.000 align:start\nline\n",
        );
        assert_eq!(vtt, "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nline\n");
    }

    #[test]
    fn ass_dialogue_keeps_only_text() {
        let ass_text = "[Script Info]\nTitle: x\n\n[Events]\n\
            Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: 0,0:00:02.00,0:00:03.50,Default,,0,0,0,,{\\b1}Bold, with comma\\Nnext\n\
            Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,hidden\n\
            Dialogue: 0,0:00:00.50,0:00:01.00,Default,,0,0,0,,{\\pos(1,2)}first\n";
        assert_eq!(
            to_webvtt(SubtitleFormat::Ass, ass_text),
            "WEBVTT\n\n00:00:00.500 --> 00:00:01.000\nfirst\n\n00:00:02.000 --> 00:00:03.500\nBold, with comma\nnext\n"
        );
    }

    #[test]
    fn decoding_handles_boms_utf8_and_legacy_encodings() {
        assert_eq!(decode(b"\xEF\xBB\xBFabc"), "abc");
        assert_eq!(decode("日本語".as_bytes()), "日本語");
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("こんにちは、世界。これは字幕です。");
        assert_eq!(decode(&sjis), "こんにちは、世界。これは字幕です。");
        assert_eq!(decode(&[0xFF, 0xFE, b'x', 0, b'y', 0]), "xy");
    }

    #[test]
    fn repeated_lrc_timestamps_cannot_blow_up_the_output() {
        let line = format!("{}{}\n", "[00:01.00]".repeat(50_000), "x".repeat(100_000));
        let vtt = to_webvtt(SubtitleFormat::Lrc, &line);
        assert!(vtt.len() <= MAX_WEBVTT_BYTES + 200, "{}", vtt.len());
    }

    #[test]
    fn lrc_lines_sharing_a_time_both_last_until_the_next_line() {
        let vtt = to_webvtt(
            SubtitleFormat::Lrc,
            "[00:01.00]原文\n[00:01.00]translation\n[00:02.00]next\n",
        );
        assert_eq!(
            vtt.matches("00:00:01.000 --> 00:00:02.000").count(),
            2,
            "{vtt}"
        );
    }

    #[test]
    fn many_lines_sharing_a_time_convert_quickly() {
        let line = format!("{}x\n", "[00:01.00]".repeat(200_000));
        let started = std::time::Instant::now();
        to_webvtt(SubtitleFormat::Lrc, &line);
        // A linear pass takes milliseconds, a quadratic one about 2e10
        // steps, which is minutes. The bound sits far from both, so a
        // heavily loaded machine does not fail it.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bracketed_lyrics_after_a_timestamp_are_kept() {
        let vtt = to_webvtt(
            SubtitleFormat::Lrc,
            "[ar:someone]\n[00:01.00][door opens]\n[00:03.00]line\n",
        );
        assert!(
            vtt.contains("00:00:01.000 --> 00:00:03.000\n[door opens]"),
            "{vtt}"
        );
    }

    #[test]
    fn named_and_numeric_references_decode() {
        assert_eq!(
            unescape("&quot;a&quot; &#39;b&#39; &#x41; &bogus; & x"),
            "\"a\" 'b' A &bogus; & x"
        );
    }

    #[test]
    fn many_bare_ampersands_decode_quickly() {
        let text = "&".repeat(1_000_000);
        let started = std::time::Instant::now();
        assert_eq!(unescape(&text).len(), 1_000_000);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn absurd_times_are_rejected_instead_of_overflowing() {
        let vtt = to_webvtt(
            SubtitleFormat::Lrc,
            "[307445734561826:00]bad\n[00:01.00]ok\n",
        );
        assert!(vtt.contains("ok") && !vtt.contains("bad"), "{vtt}");
        let vtt = to_webvtt(
            SubtitleFormat::Srt,
            "1\n99999999999999999:00:00,000 --> 1:00:00,000\nbad\n",
        );
        assert!(!vtt.contains("bad"), "{vtt}");
        let vtt = to_webvtt(
            SubtitleFormat::Lrc,
            "[offset:-9223372036854775808]\n[00:01.00]x\n",
        );
        assert!(vtt.contains('x'), "{vtt}");
    }

    #[test]
    fn srt_entities_are_not_escaped_twice() {
        let vtt = to_webvtt(
            SubtitleFormat::Srt,
            "1\n00:00:01,000 --> 00:00:02,000\nTom &amp; Jerry\n",
        );
        assert!(vtt.ends_with("\nTom &amp; Jerry\n"), "{vtt}");
    }

    #[test]
    fn vtt_entities_are_not_escaped_twice() {
        let vtt = to_webvtt(
            SubtitleFormat::Vtt,
            "WEBVTT\n\n00:01.000 --> 00:02.000\nTom &amp; Jerry &lt;3\n",
        );
        assert!(vtt.ends_with("\nTom &amp; Jerry &lt;3\n"), "{vtt}");
    }

    #[test]
    fn the_cap_counts_escaped_bytes() {
        let line = format!("[00:01.00]{}\n", "&".repeat(2_000_000));
        assert!(to_webvtt(SubtitleFormat::Lrc, &line).len() <= MAX_WEBVTT_BYTES);
    }

    #[test]
    fn extensions_map_to_formats() {
        assert_eq!(
            SubtitleFormat::from_extension("LRC"),
            Some(SubtitleFormat::Lrc)
        );
        assert_eq!(
            SubtitleFormat::from_extension("ssa"),
            Some(SubtitleFormat::Ass)
        );
        assert_eq!(SubtitleFormat::from_extension("txt"), None);
    }
}
