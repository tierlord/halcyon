//! Reading the text of a message the way it was meant, also when the sender's
//! program described it wrongly: missing or false charsets, soft line breaks
//! and references to embedded images.

use std::borrow::Cow;
use std::sync::LazyLock;

use mail_parser::{Charset, MessagePart, PartKind};
use regex::Regex;

/// How far into an HTML part a `<meta charset>` is looked for.
const META_SCAN_BYTES: usize = 4096;

static RE_META_CHARSET: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r#"(?i)<meta\s[^>]*charset\s*=\s*["']?\s*([a-z0-9_:.-]+)"#).unwrap()
});

/// The decoded text of a text or HTML part.
pub(crate) fn part_text(part: &MessagePart<'_>) -> Option<String> {
    if !part.is_text() {
        return None;
    }
    let content_type = part.content_type();
    let label = content_type.as_ref().and_then(|ct| ct.attribute("charset"));
    let bytes = part.decoded();
    let is_html = matches!(part.kind(), PartKind::Html);
    let text = decode(&bytes, label, is_html);

    let parameter_is = |name: &str, value: &str| {
        content_type
            .as_ref()
            .and_then(|ct| ct.attribute(name))
            .is_some_and(|v| v.eq_ignore_ascii_case(value))
    };
    Some(if !is_html && parameter_is("format", "flowed") {
        join_flowed(&text, parameter_is("delsp", "yes"))
    } else {
        text
    })
}

/// Converts `bytes` to text. The declared charset counts unless the bytes
/// themselves contradict it.
fn decode(bytes: &[u8], label: Option<&str>, is_html: bool) -> String {
    if bytes.is_ascii() && label.is_none() {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let declared = label
        // Plain ASCII cannot be what non-ASCII bytes are in.
        .filter(|l| bytes.is_ascii() || !is_ascii_label(l))
        .and_then(|l| Charset::from_label(l.as_bytes()))
        .or_else(|| {
            let head = &bytes[..bytes.len().min(META_SCAN_BYTES)];
            let caps = is_html.then(|| RE_META_CHARSET.captures(head)).flatten()?;
            // Whoever could read the tag as ASCII is not looking at UTF-16.
            Charset::from_label(&caps[1])
                .filter(|c| !matches!(c, Charset::Utf16 | Charset::Utf16Le | Charset::Utf16Be))
        });
    match declared {
        // Text in a Western charset is practically never valid UTF-8 by
        // accident, so valid UTF-8 is what it really is.
        Some(charset) if is_western(charset) => match std::str::from_utf8(bytes) {
            Ok(text) => text.to_string(),
            Err(_) => charset.decode(bytes).into_owned(),
        },
        Some(charset) if charset != Charset::Utf8 => charset.decode(bytes).into_owned(),
        _ => utf8_or_western(bytes),
    }
}

/// UTF-8, or Windows-1252 if not one non-ASCII character is valid UTF-8. A
/// mail that is UTF-8 with a single damaged character stays UTF-8.
fn utf8_or_western(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let damaged = matches!(text, Cow::Owned(_));
    let any_valid = text
        .chars()
        .any(|c| !c.is_ascii() && c != char::REPLACEMENT_CHARACTER);
    if damaged && !any_valid {
        western().decode(bytes).into_owned()
    } else {
        text.into_owned()
    }
}

fn western() -> Charset {
    Charset::from_label(b"windows-1252").unwrap_or_default()
}

fn is_western(charset: Charset) -> bool {
    [&b"iso-8859-1"[..], b"iso-8859-15", b"windows-1252"]
        .iter()
        .any(|l| Charset::from_label(l) == Some(charset))
}

fn is_ascii_label(label: &str) -> bool {
    ["us-ascii", "ascii", "ansi_x3.4-1968"]
        .iter()
        .any(|l| label.trim().eq_ignore_ascii_case(l))
}

/// Raw 8-bit header lines without any encoding (old scripts and devices send
/// them) as UTF-8, so the header parser does not turn umlauts into `�`.
pub(crate) fn repair_header_bytes(raw: &[u8]) -> Cow<'_, [u8]> {
    if std::str::from_utf8(raw).is_ok() {
        return Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len() + 64);
    for line in raw.split_inclusive(|b| *b == b'\n') {
        out.extend_from_slice(utf8_or_western(line).as_bytes());
    }
    Cow::Owned(out)
}

/// Undoes the soft line breaks of `format=flowed` (RFC 3676): a line ending
/// in a space continues on the next one of the same quote depth.
fn join_flowed(text: &str, delete_space: bool) -> String {
    let mut out = String::with_capacity(text.len());
    // Quote depth of the paragraph that is still open.
    let mut open: Option<usize> = None;
    for line in text.lines() {
        let depth = line.bytes().take_while(|b| *b == b'>').count();
        let rest = &line[depth..];
        // "Space stuffing" protects lines that start with a space or `>`.
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        let signature = rest == "-- ";

        if open != Some(depth) || signature {
            if open.is_some() {
                out.push('\n');
            }
            out.extend(std::iter::repeat_n('>', depth));
            if depth > 0 || rest.starts_with('>') {
                out.push(' ');
            }
        }
        let flowed = rest.ends_with(' ') && !signature;
        if flowed && delete_space {
            out.push_str(&rest[..rest.len() - 1]);
        } else {
            out.push_str(rest);
        }
        if flowed {
            open = Some(depth);
        } else {
            out.push('\n');
            open = None;
        }
    }
    out
}

/// A `Content-ID` or `cid:` reference in the form both are compared in.
/// Some programs percent-encode the `@` in one place but not the other.
pub(crate) fn cid_key(cid: &str) -> String {
    let cid = cid.trim().trim_matches(['<', '>']);
    percent_encoding::percent_decode_str(cid)
        .decode_utf8_lossy()
        .to_lowercase()
}

/// Rewrites `src="<location>"` to `src="cid:<cid>"`: images can be embedded
/// by address (`Content-Location`) instead of by `Content-ID`.
pub(crate) fn link_location(html: &str, location: &str, cid: &str) -> Option<String> {
    let pattern = format!(
        r#"(?i)(\ssrc\s*=\s*)(?:"\s*{0}\s*"|'\s*{0}\s*'|{0}([\s>]))"#,
        regex::escape(location)
    );
    let re = Regex::new(&pattern).ok()?;
    match re.replace_all(html, |c: &regex::Captures<'_>| {
        let end = c.get(2).map_or("", |m| m.as_str());
        format!("{}\"cid:{cid}\"{end}", &c[1])
    }) {
        Cow::Owned(linked) => Some(linked),
        Cow::Borrowed(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charsets_are_corrected_only_when_the_bytes_contradict_them() {
        let western = b"Gr\xfc\xdfe aus K\xf6ln";
        let utf8 = "Grüße aus Köln".as_bytes();
        for label in [None, Some("us-ascii"), Some("utf-8"), Some("x-unknown")] {
            assert_eq!(decode(western, label, false), "Grüße aus Köln", "{label:?}");
            assert_eq!(decode(utf8, label, false), "Grüße aus Köln", "{label:?}");
        }
        assert_eq!(decode(utf8, Some("iso-8859-1"), false), "Grüße aus Köln");
        assert_eq!(decode(western, Some("iso-8859-1"), false), "Grüße aus Köln");
        // Declared correctly, so not mistaken for a Western charset.
        assert_eq!(decode(b"\xb1\xe6\xea", Some("iso-8859-2"), false), "ąćę");
        // One damaged character does not change the charset of the rest.
        let damaged = [utf8, b" \xc3"].concat();
        assert_eq!(
            decode(&damaged, Some("utf-8"), false),
            "Grüße aus Köln \u{fffd}"
        );
    }

    #[test]
    fn html_may_name_its_charset_itself() {
        let html =
            b"<META http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-2\">\xb1";
        assert!(decode(html, None, true).ends_with('ą'));
        // The mail header wins over the tag.
        assert!(decode(html, Some("windows-1252"), true).ends_with('±'));
        // The tag was readable, so this cannot be UTF-16.
        let html = b"<meta charset=\"utf-16\">\xc3\xbc";
        assert!(decode(html, None, true).ends_with('ü'));
    }

    #[test]
    fn raw_header_bytes_become_utf8_line_by_line() {
        let raw = [
            b"Subject: Gr\xfc\xdfe\r\n".as_slice(),
            "To: Jörg\r\n".as_bytes(),
        ]
        .concat();
        assert_eq!(
            repair_header_bytes(&raw).as_ref(),
            "Subject: Grüße\r\nTo: Jörg\r\n".as_bytes()
        );
        assert!(matches!(
            repair_header_bytes(b"Subject: x\r\n"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn flowed_paragraphs_are_joined() {
        assert_eq!(
            join_flowed(
                "Ein langer \r\nAbsatz.\r\n\r\n> zitiert \r\n> weiter\r\n>> tiefer \r\nneu\r\n-- \r\nMax \r\nMuster",
                false
            ),
            "Ein langer Absatz.\n\n> zitiert weiter\n>> tiefer \nneu\n-- \nMax Muster\n"
        );
        assert_eq!(join_flowed("Wort \r\nteil", true), "Wortteil\n");
        // Stuffed lines keep their meaning.
        assert_eq!(
            join_flowed(" >kein Zitat\r\n  eingerückt", false),
            " >kein Zitat\n eingerückt\n"
        );
    }

    #[test]
    fn image_references_match_in_every_spelling() {
        assert_eq!(cid_key("<Logo@X>"), cid_key("logo%40x"));
        let html = r#"<img src="https://x.example/a.png"><img alt=x src=a.png><a href="a.png">"#;
        let html = link_location(html, "https://x.example/a.png", "l1").unwrap();
        let html = link_location(&html, "a.png", "l2").unwrap();
        assert_eq!(
            html,
            r#"<img src="cid:l1"><img alt=x src="cid:l2"><a href="a.png">"#
        );
        assert!(link_location(&html, "b.png", "l3").is_none());
    }
}
