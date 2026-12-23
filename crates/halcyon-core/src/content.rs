//! Message content: splitting a raw message into text, HTML and attachments,
//! and turning it into a document that is safe to display.
//!
//! Safety comes in layers, so that one mistake is not enough for an attack:
//!
//! 1. [`render`] cleans HTML with an allow-list (ammonia): no scripts, no
//!    event handlers, no forms, frames, objects or `javascript:` links.
//! 2. The returned document carries a Content-Security-Policy that forbids
//!    scripts entirely and blocks remote resources unless the user allowed
//!    them for this message.
//! 3. The front end shows the document in a sandboxed iframe without
//!    `allow-scripts`.
//!
//! Remote images are blocked by default because tracking pixels tell the
//! sender when and where a message was read.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use base64::Engine;
use mail_parser::{MessageParser, MessageRef, PartId, PartKind};
use regex::Regex;
use serde::Serialize;

use crate::body;

/// Inline images larger than this are not embedded into the document. They
/// are listed as attachments instead, so they can still be seen and saved.
const MAX_INLINE_IMAGE: usize = 5 * 1024 * 1024;

/// What a message consists of, without rendering.
#[derive(Debug, Default)]
pub struct MessageContent {
    /// The plain-text body, if the message has one (or the text derived from
    /// HTML, so search and classification always have text).
    pub text: Option<String>,
    /// The original HTML body, if the message has one. If it has several body
    /// parts (text, an attachment, more text), this is all of them in order.
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
    /// Why there is no text to show although the message has some.
    pub sealed: Option<Sealed>,
    /// The body parts behind `html`. Each is cleaned on its own, so a broken
    /// one (an unclosed comment, say) cannot swallow the next.
    html_parts: Vec<String>,
    /// `cid:` → `data:` URI for images referenced by the HTML body.
    inline_images: HashMap<String, String>,
}

/// A message whose text is wrapped in a format Halcyon cannot open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sealed {
    /// Encrypted with S/MIME or OpenPGP.
    Encrypted,
    /// Readable for everyone, but packed into an S/MIME signature.
    Signed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Attachment {
    /// Index of the MIME part, used to fetch the content later.
    pub part: u32,
    pub name: String,
    pub mime_type: String,
    pub size: usize,
    /// Shown inside the HTML body rather than as a separate file.
    pub inline: bool,
}

/// Splits a raw RFC 5322 message into its parts.
pub fn parse(raw: &[u8]) -> MessageContent {
    let Some(msg) = MessageParser::new().parse(raw) else {
        return MessageContent::default();
    };

    let root = msg.root();
    let (mut html_parts, picture_ids): (Vec<String>, Vec<_>) =
        html_parts(&root).into_iter().unzip();
    // Text is derived from HTML when there is no text part, which is what
    // search and classification want.
    let text = root
        .text_body()
        .filter_map(|p| {
            let text = body::part_text(&p)?;
            Some(match p.kind() {
                PartKind::Html => mail_parser::decoders::html::html_to_text(&text),
                _ => text,
            })
        })
        .reduce(|mut all, next| {
            if !all.ends_with('\n') {
                all.push('\n');
            }
            all.push('\n');
            all.push_str(&next);
            all
        });

    // A picture between two pieces of text belongs to the body and is not
    // among the parser's attachments; it still has to be savable.
    let mut parts: Vec<_> = msg.attachments().collect();
    for part in root.html_body().filter(|p| !p.is_text()) {
        if parts.iter().all(|p| p.id() != part.id()) {
            parts.push(part);
        }
    }
    parts.sort_by_key(|p| p.id());

    // Images embedded by address get a Content-ID of our own.
    let mut location_cids = HashMap::new();
    for part in &parts {
        if let Some(location) = part.content_location().filter(|l| !l.trim().is_empty()) {
            let cid = format!("halcyon-location-{}", part.id());
            for html in &mut html_parts {
                if let Some(linked) = body::link_location(html, location.trim(), &cid) {
                    *html = linked;
                    location_cids.insert(part.id(), cid.clone());
                }
            }
        }
    }

    let referenced_cids: Vec<String> = html_parts
        .iter()
        .flat_map(|h| RE_CID.captures_iter(h))
        .map(|c| body::cid_key(&c[1]))
        .collect();

    // Pictures the HTML places itself must not appear a second time below it.
    let placed: Vec<_> = parts
        .iter()
        .filter(|p| {
            location_cids.contains_key(&p.id())
                || p.content_id()
                    .is_some_and(|c| referenced_cids.contains(&body::cid_key(c)))
        })
        .map(|p| Some(p.id()))
        .collect();
    let mut ids = picture_ids.iter();
    html_parts.retain(|_| {
        ids.next()
            .is_none_or(|id| id.is_none() || !placed.contains(id))
    });

    let mut attachments = Vec::new();
    let mut inline_images = HashMap::new();
    for part in parts {
        let mime_type = part
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".into())
            .to_ascii_lowercase();
        let name = part
            .attachment_name()
            .map(safe_file_name)
            .unwrap_or_else(|| default_name(&mime_type));
        let cid = location_cids
            .remove(&part.id())
            .or_else(|| part.content_id().map(body::cid_key));
        let size = part.decoded_len();
        // Whatever is not embedded must appear in the list of attachments.
        let mut inline = false;
        if size <= MAX_INLINE_IMAGE
            && mime_type.starts_with("image/")
            && let Some(cid) = cid.filter(|c| referenced_cids.contains(c))
        {
            let data = base64::engine::general_purpose::STANDARD.encode(part.decoded());
            inline_images.insert(cid, format!("data:{mime_type};base64,{data}"));
            inline = true;
        }
        attachments.push(Attachment {
            part: part.id(),
            name,
            mime_type,
            size,
            inline,
        });
    }

    let sealed = text
        .as_deref()
        .is_none_or(|t| t.trim().is_empty())
        .then(|| sealed(&root))
        .flatten();
    MessageContent {
        text,
        html: (!html_parts.is_empty()).then(|| html_parts.join("\n")),
        attachments,
        sealed,
        html_parts,
        inline_images,
    }
}

/// The body as HTML, one entry per part, or nothing if it is only text. For
/// pictures between the texts, the part they come from is returned as well.
///
/// Mail programs put attachments between pieces of text, and servers append
/// notices as parts of their own, so showing only the first part would hide
/// text without a trace.
fn html_parts(message: &MessageRef<'_>) -> Vec<(String, Option<PartId>)> {
    let parts: Vec<_> = message.html_body().collect();
    if !parts.iter().any(|p| matches!(p.kind(), PartKind::Html)) {
        return Vec::new();
    }
    parts
        .iter()
        .filter_map(|p| match p.kind() {
            PartKind::Html => Some((body::part_text(p)?, None)),
            PartKind::Text => Some((text_to_html(&body::part_text(p)?), None)),
            _ => {
                let ct = p.content_type()?;
                let mime = format!("{}/{}", ct.ctype(), ct.subtype()?);
                let mime = safe_raster_image_mime(&mime, p.attachment_name().unwrap_or(""))?;
                (p.decoded_len() <= MAX_INLINE_IMAGE).then(|| {
                    let data = base64::engine::general_purpose::STANDARD.encode(p.decoded());
                    let html = format!("<p><img src=\"data:{mime};base64,{data}\"></p>");
                    (html, Some(p.id()))
                })
            }
        })
        .collect()
}

fn sealed(message: &MessageRef<'_>) -> Option<Sealed> {
    message.parts().find_map(|part| {
        if part.is_content_type("multipart", "encrypted") {
            return Some(Sealed::Encrypted);
        }
        if !part.is_content_type("application", "pkcs7-mime")
            && !part.is_content_type("application", "x-pkcs7-mime")
        {
            return None;
        }
        let kind = part.content_type()?.attribute("smime-type")?.to_lowercase();
        match kind.as_str() {
            "signed-data" => Some(Sealed::Signed),
            "enveloped-data" | "authenveloped-data" => Some(Sealed::Encrypted),
            _ => None,
        }
    })
}

/// Returns the decoded bytes of one attachment.
pub fn attachment_data(raw: &[u8], part: u32) -> Option<Vec<u8>> {
    let msg = MessageParser::new().parse(raw)?;
    let part = msg.part(part)?;
    Some(part.decoded().into_owned())
}

/// Returns a `data:<mime>;base64,...` URL for a raster image attachment
/// (JPEG, PNG, GIF, WebP, BMP, AVIF). SVG is excluded so scripts cannot hide
/// inside an image preview.
pub fn image_attachment_data_url(raw: &[u8], part: u32) -> Option<String> {
    let parsed = parse(raw);
    let info = parsed.attachments.iter().find(|a| a.part == part)?;
    let mime = safe_raster_image_mime(&info.mime_type, &info.name)?;
    let bytes = attachment_data(raw, part)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

fn safe_raster_image_mime(mime: &str, name: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/bmp" => Some("image/bmp"),
        "image/avif" => Some("image/avif"),
        "application/octet-stream" => {
            let lower = name.trim().to_ascii_lowercase();
            if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                Some("image/jpeg")
            } else if lower.ends_with(".png") {
                Some("image/png")
            } else if lower.ends_with(".gif") {
                Some("image/gif")
            } else if lower.ends_with(".webp") {
                Some("image/webp")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Makes an attachment name safe to use as a file name: no directories, no
/// control characters, no hidden or empty names, nothing that makes
/// `gpj.exe` read as `exe.jpg`, and short enough for the file system.
pub fn safe_file_name(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = leaf
        .chars()
        .map(|c| match c {
            c if c.is_control() || is_direction_mark(c) => '_',
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    if cleaned.is_empty() {
        "anhang".into()
    } else {
        shorten_file_name(cleaned)
    }
}

/// Invisible characters that change the direction text is displayed in.
fn is_direction_mark(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Cuts the middle, not the extension. File systems limit names to 255 bytes
/// (not characters); some room is left for ` (2)`.
fn shorten_file_name(name: &str) -> String {
    const MAX_BYTES: usize = 200;
    if name.len() <= MAX_BYTES {
        return name.to_string();
    }
    let extension = name
        .rfind('.')
        .map(|dot| &name[dot..])
        .filter(|e| e.len() <= 20)
        .unwrap_or("");
    let stem = &name[..name.len() - extension.len()];
    let end = stem.floor_char_boundary(MAX_BYTES - extension.len());
    format!("{}{extension}", stem[..end].trim_end())
}

fn default_name(mime_type: &str) -> String {
    let ext = mime_type.rsplit('/').next().unwrap_or("bin");
    format!("anhang.{ext}")
}

/// A document ready for a sandboxed iframe (`srcdoc`).
#[derive(Clone, Debug, Serialize)]
pub struct Rendered {
    pub document: String,
    /// Remote images or styles that were blocked.
    pub remote_blocked: usize,
    pub is_html: bool,
    /// The document is shown on a dark page (see [`render`]).
    pub dark: bool,
    pub sealed: Option<Sealed>,
}

/// Renders a message for display. With `allow_remote`, remote images are
/// loaded (HTTPS only; the user explicitly asked for this message).
///
/// With `dark` (the app is in dark mode), plain-text mails and HTML mails
/// that bring their own dark design (`prefers-color-scheme: dark`) are shown
/// dark. All other HTML mails stay on a light page, the way they were
/// designed, and their dark-mode rules are switched off – otherwise a mail
/// may turn its text light while its backgrounds stay light.
pub fn render(content: &MessageContent, allow_remote: bool, dark: bool) -> Rendered {
    match &content.html {
        Some(html) => {
            let dark = dark && supports_dark_mode(html);
            let parts = match content.html_parts.as_slice() {
                [] => std::slice::from_ref(html),
                parts => parts,
            };
            let mut bodies = Vec::new();
            let mut remote_blocked = 0;
            for part in parts {
                let (body, blocked) = sanitize(part, &content.inline_images, allow_remote, !dark);
                let attributes = body_attributes(part, dark);
                bodies.push((attributes, body));
                remote_blocked += blocked;
            }
            // The only part may colour the whole page; several share it.
            let (attributes, body) = if bodies.len() == 1 {
                bodies.remove(0)
            } else {
                let divs = bodies.iter().map(|(a, b)| format!("<div{a}>{b}</div>"));
                (String::new(), divs.collect())
            };
            Rendered {
                document: wrap_document(&body, &attributes, allow_remote, false, dark),
                remote_blocked,
                is_html: true,
                dark,
                sealed: content.sealed,
            }
        }
        None => {
            let body = text_to_html(content.text.as_deref().unwrap_or(""));
            Rendered {
                document: wrap_document(&body, "", false, true, dark),
                remote_blocked: 0,
                is_html: false,
                dark,
                sealed: content.sealed,
            }
        }
    }
}

static RE_DARK_SUPPORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)prefers-color-scheme\s*:\s*dark|light-dark\s*\("#).unwrap());
// The `color-scheme` property (not the media feature): a mail declaring
// `light dark` would otherwise switch `light-dark()` colours to dark.
static RE_COLOR_SCHEME_PROP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[^-\w])color-scheme\s*:\s*[^;}]+").unwrap());
static RE_DARK_QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)prefers-color-scheme\s*:\s*dark").unwrap());
// `class` cannot pass ammonia's generic allow-list, so it travels under a
// private name and is restored afterwards. Mail styles mostly target classes.
static RE_CLASS_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(\s)class(\s*=)").unwrap());
const CLASS_CARRIER: &str = "data-hc";

/// Whether a mail declares its own dark design.
pub fn supports_dark_mode(html: &str) -> bool {
    RE_DARK_SUPPORT.is_match(html)
}

static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static RE_BODY_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<body(\s(?:[^>"']|"[^"]*"|'[^']*')*)>"#).unwrap());
static RE_BODY_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\s([a-z]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#).unwrap()
});
static RE_COLOR_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:#[0-9a-fA-F]{3,8}|[a-zA-Z]+)$").unwrap());

/// The `class` and `style` of the mail's own `<body>` as attributes for the
/// element that takes its place; the clean-up removes the tag itself. Without
/// its background, white text would stand on a white page.
///
/// On a dark page only the class stays: there the mail's own dark rules
/// decide, as with the old colour attributes elsewhere.
fn body_attributes(html: &str, dark: bool) -> String {
    // Newsletters often carry a second <body> for Outlook inside a comment.
    let html = RE_COMMENT.replace_all(html, "");
    let Some(tag) = RE_BODY_TAG.captures(&html) else {
        return String::new();
    };
    let (mut class, mut colors, mut style) = (String::new(), String::new(), String::new());
    for c in RE_BODY_ATTR.captures_iter(&tag[1]) {
        let value = c
            .get(2)
            .or(c.get(3))
            .or(c.get(4))
            .map_or("", |m| m.as_str().trim());
        let is_color = RE_COLOR_VALUE.is_match(value);
        match c[1].to_ascii_lowercase().as_str() {
            "class" => class = value.to_string(),
            "bgcolor" if is_color => colors.push_str(&format!("background-color:{value};")),
            "text" if is_color => colors.push_str(&format!("color:{value};")),
            "style" => style = decode_entities(value),
            _ => {}
        }
    }
    let mut out = String::new();
    if !class.is_empty() {
        out.push_str(&format!(" class=\"{}\"", escape(&decode_entities(&class))));
    }
    if !dark && !(colors.is_empty() && style.is_empty()) {
        // Remote backgrounds are not worth a second way in; nothing is
        // counted here because the page is complete without them.
        let css = clean_css(&style, &HashMap::new(), false, true, &AtomicUsize::new(0));
        out.push_str(&format!(" style=\"{}\"", escape(&format!("{colors}{css}"))));
    }
    out
}

static RE_CID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)cid:([^"'\s>)]+)"#).unwrap());
static RE_CSS_IMPORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)@import[^;{}]*;?").unwrap());
static RE_CSS_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)url\(\s*(?:"([^"]*)"|'([^']*)'|([^)]*))\s*\)"#).unwrap());
static RE_CSS_LEGACY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(expression\s*\(|-moz-binding|behavior\s*:|javascript:|vbscript:)").unwrap()
});
static RE_STYLE_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)(<style[^>]*>)(.*?)(</style>)").unwrap());
// Remote images in attributes the allow-list drops anyway; counted so the
// UI can offer to load them.
static RE_REMOTE_DROPPED_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\s(?:srcset|poster)\s*=\s*["']?[^"'>]*(?:https?:)?//"#).unwrap()
});
static RE_ANY_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
static RE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(/?)([a-zA-Z][a-zA-Z0-9]*)[^>]*?(/?)>").unwrap());

/// Documents nested deeper than this are shown as text: no real mail needs
/// it, and HTML tree building gets very slow on such input (a cheap way to
/// freeze a mail reader).
const MAX_NESTING: usize = 256;
/// HTML larger than this is shown as text for the same reason.
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr", "param",
];

/// Rough maximum nesting depth from a scan of the tags, without parsing.
fn nesting_depth(html: &str) -> usize {
    let (mut depth, mut max) = (0usize, 0usize);
    for cap in RE_TAG.captures_iter(html) {
        let name = cap[2].to_ascii_lowercase();
        if VOID_ELEMENTS.contains(&name.as_str()) || !cap[3].is_empty() {
            continue;
        }
        if cap[1].is_empty() {
            depth += 1;
            max = max.max(depth);
        } else {
            depth = depth.saturating_sub(1);
        }
    }
    max
}

/// Cleans untrusted HTML. Returns the cleaned body and the number of blocked
/// remote resources.
pub fn sanitize_html(
    html: &str,
    inline_images: &HashMap<String, String>,
    allow_remote: bool,
) -> (String, usize) {
    sanitize(html, inline_images, allow_remote, true)
}

fn sanitize(
    html: &str,
    inline_images: &HashMap<String, String>,
    allow_remote: bool,
    force_light: bool,
) -> (String, usize) {
    if html.len() > MAX_HTML_BYTES || nesting_depth(html) > MAX_NESTING {
        // Strip tags without building a tree: building it is the slow part.
        let text = RE_ANY_TAG.replace_all(html, " ");
        return (text_to_html(&decode_entities(&text)), 0);
    }

    let blocked = Arc::new(AtomicUsize::new(0));
    if !allow_remote {
        blocked.fetch_add(
            RE_REMOTE_DROPPED_ATTR.find_iter(html).count(),
            Ordering::Relaxed,
        );
    }

    let html = RE_CLASS_ATTR.replace_all(html, format!("${{1}}{CLASS_CARRIER}${{2}}"));
    let filter_blocked = blocked.clone();
    let inline = Arc::new(inline_images.clone());
    let mut builder = ammonia::Builder::default();
    builder
        .add_tags([
            "style", "font", "center", "big", "section", "main", "address", "picture",
        ])
        .rm_clean_content_tags(["style"])
        .add_clean_content_tags(["title", "noscript", "template", "textarea", "select"])
        .add_generic_attributes([
            "style", "align", "valign", "width", "height", "bgcolor", "color", "dir", "border",
        ])
        .add_tag_attributes("img", ["src", "alt", "width", "height", "border"])
        .add_tag_attributes("font", ["face", "size", "color"])
        .add_tag_attributes(
            "table",
            ["cellpadding", "cellspacing", "border", "background", "role"],
        )
        .add_tag_attributes("td", ["colspan", "rowspan", "nowrap", "background"])
        .add_tag_attributes("th", ["colspan", "rowspan", "nowrap", "background"])
        .url_schemes(["http", "https", "mailto", "cid", "data"].into())
        .url_relative(ammonia::UrlRelative::Deny)
        .add_generic_attribute_prefixes([CLASS_CARRIER])
        .link_rel(Some("noopener noreferrer"))
        .strip_comments(true)
        .attribute_filter(move |element, attribute, value| {
            filter_attribute(
                element,
                attribute,
                value,
                &inline,
                allow_remote,
                force_light,
                &filter_blocked,
            )
        });
    let body = builder.clean(&html).to_string();
    let body = body.replace(&format!(" {CLASS_CARRIER}=\""), " class=\"");
    // <style> blocks pass the allow-list unchanged; clean their CSS the same
    // way as style attributes.
    let body = RE_STYLE_BLOCK
        .replace_all(&body, |c: &regex::Captures<'_>| {
            format!(
                "{}{}{}",
                &c[1],
                clean_css(&c[2], inline_images, allow_remote, force_light, &blocked),
                &c[3]
            )
        })
        .into_owned();
    (keep_image_sizes(&body), blocked.load(Ordering::Relaxed))
}

static RE_IMG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<img((?:\s+[^\s=>"]+="[^"]*")*)>"#).unwrap());
static RE_IMG_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\s(width|height)="\s*([0-9]{1,5})\s*(px|%)?\s*""#).unwrap());

/// Passes the size an image declares on to the style sheet of the document.
///
/// Images shrink to the width of the page, so their height has to follow.
/// Following the *picture* is wrong for stretched one-pixel images, which old
/// mails draw lines and gaps with: 600 × 1 would become 600 × 600. So the
/// height follows the declared proportions. Custom properties leave the
/// mail's own style rules in charge.
fn keep_image_sizes(html: &str) -> String {
    RE_IMG
        .replace_all(html, |c: &regex::Captures<'_>| {
            let attributes = &c[1];
            // Blocked images take no space, whatever size they declare.
            if !attributes.contains(" src=\"") {
                return c[0].to_string();
            }
            let (mut width, mut height) = (None, None);
            for size in RE_IMG_SIZE.captures_iter(attributes) {
                let relative = size.get(3).is_some_and(|u| u.as_str() == "%");
                let pixels = (!relative).then(|| size[2].to_string());
                match &size[1] {
                    "width" => width = pixels,
                    _ => height = pixels,
                }
            }
            let Some(height) = height.filter(|h| h != "0") else {
                return c[0].to_string();
            };
            let size = match width.filter(|w| w != "0") {
                Some(width) => format!("--hc-ratio:{width}/{height};"),
                None => format!("--hc-height:{height}px;"),
            };
            if attributes.contains(" style=\"") {
                let attributes = attributes.replacen(" style=\"", &format!(" style=\"{size}"), 1);
                format!("<img{attributes}>")
            } else {
                format!("<img{attributes} style=\"{size}\">")
            }
        })
        .into_owned()
}

/// Normalises untrusted CSS: comments and escapes are resolved first (so
/// `\75\72\6c(` and `u/**/rl(` cannot hide a `url(`), then imports and
/// legacy script hooks are removed and remote `url()`s are blocked unless
/// allowed. The CSP would stop the loads anyway; this keeps the first layer
/// honest and lets the UI count what was blocked.
fn clean_css(
    css: &str,
    inline: &HashMap<String, String>,
    allow_remote: bool,
    force_light: bool,
    blocked: &AtomicUsize,
) -> String {
    let plain = decode_css_escapes(&strip_css_comments(css));
    // An unknown value makes the media query false, so dark rules never apply.
    let plain = if force_light {
        let plain = RE_DARK_QUERY.replace_all(&plain, "prefers-color-scheme: halcyon-light-page");
        RE_COLOR_SCHEME_PROP
            .replace_all(&plain, "${1}color-scheme: light")
            .into_owned()
    } else {
        plain
    };
    if !allow_remote {
        let imports = RE_CSS_IMPORT
            .find_iter(&plain)
            .filter(|m| m.as_str().contains("//"))
            .count();
        blocked.fetch_add(imports, Ordering::Relaxed);
    }
    // Imports are never allowed, also not with remote content enabled: they
    // pull in whole style sheets nobody checked.
    let plain = RE_CSS_IMPORT.replace_all(&plain, "");
    let plain = RE_CSS_LEGACY.replace_all(&plain, "blocked-");
    let plain = RE_CSS_URL.replace_all(&plain, |c: &regex::Captures<'_>| {
        let target = c
            .get(1)
            .or(c.get(2))
            .or(c.get(3))
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        let lower = target.to_ascii_lowercase();
        if lower.starts_with("data:image/") || (allow_remote && lower.starts_with("https://")) {
            c[0].to_string()
        } else if let Some(image) = lower
            .strip_prefix("cid:")
            .and_then(|cid| inline.get(&body::cid_key(cid)))
        {
            format!("url(\"{image}\")")
        } else {
            if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("//")
            {
                blocked.fetch_add(1, Ordering::Relaxed);
            }
            "none".to_string()
        }
    });
    // Decoded escapes must not be able to close the <style> element.
    plain.replace('<', "\\3c ")
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Resolves CSS escapes: `\75` (hex, optionally followed by one space) and
/// `\x` for any other character.
fn decode_css_escapes(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
            hex.push(chars.next().unwrap());
        }
        if hex.is_empty() {
            match chars.next() {
                Some('\n') | None => {}
                Some(other) => out.push(other),
            }
            continue;
        }
        if chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            Some('\0') | None => out.push('\u{fffd}'),
            Some(ch) => out.push(ch),
        }
    }
    out
}

/// Turns the few entities ammonia's text output contains back into text.
fn decode_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn filter_attribute<'u>(
    element: &str,
    attribute: &str,
    value: &'u str,
    inline: &HashMap<String, String>,
    allow_remote: bool,
    force_light: bool,
    blocked: &AtomicUsize,
) -> Option<Cow<'u, str>> {
    let lower = value.trim().to_ascii_lowercase();
    match (element, attribute) {
        ("img", "src") => {
            if let Some(cid) = lower.strip_prefix("cid:") {
                return inline
                    .get(&body::cid_key(cid))
                    .map(|d| Cow::Owned(d.clone()));
            }
            if lower.starts_with("data:image/") {
                return Some(Cow::Borrowed(value));
            }
            if lower.starts_with("https://") || lower.starts_with("http://") {
                if allow_remote && lower.starts_with("https://") {
                    return Some(Cow::Borrowed(value));
                }
                blocked.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            None
        }
        (_, "background") => {
            if let Some(cid) = lower.strip_prefix("cid:") {
                return inline
                    .get(&body::cid_key(cid))
                    .map(|d| Cow::Owned(d.clone()));
            }
            if !allow_remote && (lower.starts_with("http") || lower.starts_with("//")) {
                blocked.fetch_add(1, Ordering::Relaxed);
            }
            // Old-style background images; CSS covers the same.
            None
        }
        ("a", "href") => {
            if lower.starts_with("https://")
                || lower.starts_with("http://")
                || lower.starts_with("mailto:")
            {
                Some(Cow::Borrowed(value))
            } else {
                None
            }
        }
        // Old `bgcolor` attributes ignore the mail's own dark-mode CSS and leave
        // light bands around dark content; on a dark page that CSS decides.
        (_, "bgcolor") if !force_light => None,
        (_, "style") => {
            let mut css = clean_css(value, inline, allow_remote, force_light, blocked);
            if !force_light && has_white_bg_without_color(&css) {
                if !css.trim_end().ends_with(';') {
                    css.push(';');
                }
                css.push_str("color:#15110e");
            }
            Some(Cow::Owned(css))
        }
        _ => Some(Cow::Borrowed(value)),
    }
}

static RE_WHITE_BG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|;)\s*background(?:-color)?\s*:\s*(?:#fff(?:fff)?|white|rgb\(\s*255\s*,\s*255\s*,\s*255\s*\))\s*(?:!important)?\s*(?:;|$)").unwrap()
});
static RE_TEXT_COLOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|;)\s*color\s*:").unwrap());

fn has_white_bg_without_color(css: &str) -> bool {
    RE_WHITE_BG.is_match(css) && !RE_TEXT_COLOR.is_match(css)
}

static RE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(https?://[^\s<>"']+[^\s<>"'.,;:!?)\]]|mailto:[^\s<>"']+[^\s<>"'.,;:!?)\]])"#,
    )
    .unwrap()
});

/// Plain text as HTML: escaped, links clickable, quoted lines marked.
pub fn text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    out.push_str("<div class=\"plain\">");
    for line in text.lines() {
        let depth = line
            .chars()
            .take_while(|c| *c == '>' || *c == ' ')
            .filter(|c| *c == '>')
            .count();
        let class = match depth {
            0 => "",
            1 => " class=\"q1\"",
            _ => " class=\"q2\"",
        };
        out.push_str(&format!("<div{class}>"));
        let mut last = 0;
        for m in RE_LINK.find_iter(line) {
            out.push_str(&escape(&line[last..m.start()]));
            let url = escape(m.as_str());
            out.push_str(&format!(
                "<a href=\"{url}\" rel=\"noopener noreferrer\">{url}</a>"
            ));
            last = m.end();
        }
        out.push_str(&escape(&line[last..]));
        if line.is_empty() {
            out.push_str("<br>");
        }
        out.push_str("</div>");
    }
    out.push_str("</div>");
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn wrap_document(
    body: &str,
    body_attributes: &str,
    allow_remote: bool,
    plain: bool,
    dark: bool,
) -> String {
    let img_src = if allow_remote {
        "data: https:"
    } else {
        "data:"
    };
    let csp = format!(
        "default-src 'none'; img-src {img_src}; style-src 'unsafe-inline'; font-src data:; \
         script-src 'none'; object-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'"
    );
    let font = if plain {
        "font: 14px/1.5 ui-monospace, 'DejaVu Sans Mono', monospace;"
    } else {
        "font: 14px/1.5 system-ui, sans-serif;"
    };
    // Dark page: Pitch Black lifted a little so mail backgrounds still show.
    let (scheme, fg, bg, link, quote) = if dark {
        ("dark", "#f7f0f0", "#1d1b1a", "#4cb8d4", "#9fb6c0")
    } else {
        ("light", "#15110e", "#ffffff", "#3b5966", "#3b5966")
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         <style>\
         html{{color-scheme:{scheme};}}\
         body{{margin:16px;{font}color:{fg};background:{bg};overflow-wrap:anywhere;}}\
         img{{max-width:100%;height:var(--hc-height,auto);aspect-ratio:var(--hc-ratio,auto);}}\
         a{{color:{link};}}\
         .plain div{{white-space:pre-wrap;}}\
         .q1{{color:{quote};border-left:3px solid #1698b5;padding-left:8px;}}\
         .q2{{color:#6b6460;border-left:3px solid #df7618;padding-left:8px;}}\
         </style></head><body{body_attributes}>{body}</body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(html: &str) -> (String, usize) {
        sanitize_html(html, &HashMap::new(), false)
    }

    #[test]
    fn removes_scripts_handlers_and_dangerous_links() {
        let (out, _) = clean(
            r#"<p onclick="x()">Hi<script>alert(1)</script></p>
               <img src="x" onerror="alert(1)">
               <a href="javascript:alert(1)">a</a>
               <a href="https://example.org/">b</a>
               <iframe src="https://example.org"></iframe>
               <form action="https://evil.example"><input name=pw></form>
               <svg><script>alert(1)</script></svg>
               <object data="x"></object>"#,
        );
        let lower = out.to_lowercase();
        for bad in [
            "<script",
            "onclick",
            "onerror",
            "javascript:",
            "<iframe",
            "<form",
            "<input",
            "<svg",
            "<object",
        ] {
            assert!(!lower.contains(bad), "{bad} survived: {out}");
        }
        assert!(out.contains(r#"href="https://example.org/""#));
    }

    #[test]
    fn blocks_remote_images_but_keeps_inline_ones() {
        let mut inline = HashMap::new();
        inline.insert(
            "logo@x".to_string(),
            "data:image/png;base64,AAAA".to_string(),
        );
        let html = r#"<img src="https://tracker.example/p.gif"><img src="cid:logo@x"><img src="http://x.example/a.png">"#;
        let (out, blocked) = sanitize_html(html, &inline, false);
        assert_eq!(blocked, 2);
        assert!(!out.contains("tracker.example"));
        assert!(out.contains("data:image/png;base64,AAAA"));

        let (out, blocked) = sanitize_html(html, &inline, true);
        assert_eq!(blocked, 1, "plain http stays blocked even when allowed");
        assert!(out.contains("https://tracker.example/p.gif"));
    }

    #[test]
    fn keeps_newsletter_styling_but_counts_remote_css() {
        let (out, blocked) = clean(
            r##"<style>.x{color:red} @import url(https://evil.example/a.css);</style>
               <table bgcolor="#fff" width="600"><tr><td style="background:url('https://t.example/bg.png')">x</td></tr></table>"##,
        );
        assert!(out.contains("<style>"));
        assert!(out.contains(".x{color:red}"));
        assert!(!out.to_lowercase().contains("@import"));
        assert!(out.contains(r#"width="600""#));
        assert_eq!(blocked, 2);
    }

    #[test]
    fn document_forbids_scripts_and_remote_loads() {
        let content = MessageContent {
            html: Some("<p>Hallo</p>".into()),
            ..Default::default()
        };
        let doc = render(&content, false, false).document;
        assert!(doc.contains("script-src 'none'"));
        assert!(doc.contains("img-src data:;"));
        let doc = render(&content, true, false).document;
        assert!(doc.contains("img-src data: https:;"));
    }

    #[test]
    fn plain_text_is_escaped_and_linked() {
        let html = text_to_html(
            "Hallo <b>Max</b>,\nsiehe https://example.org/a?b=1.\n> zitiert\n>> tiefer",
        );
        assert!(html.contains("&lt;b&gt;Max&lt;/b&gt;"));
        assert!(html.contains(r#"<a href="https://example.org/a?b=1""#));
        assert!(html.contains(r#"class="q1""#));
        assert!(html.contains(r#"class="q2""#));
    }

    #[test]
    fn parses_multipart_with_inline_image_and_attachment() {
        let raw = concat!(
            "From: a@example.org\r\nSubject: Test\r\nMIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n",
            "--m\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n",
            "--r\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Hallo <img src=\"cid:logo@x\"></p>\r\n",
            "--r\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n",
            "--r--\r\n",
            "--m\r\nContent-Type: application/pdf; name=\"../../Rechnung 11.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"../../Rechnung 11.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQ=\r\n",
            "--m--\r\n",
        );
        let content = parse(raw.as_bytes());
        assert!(content.html.as_deref().unwrap().contains("Hallo"));
        assert!(content.text.as_deref().unwrap().contains("Hallo"));
        assert_eq!(content.attachments.len(), 2);
        let pdf = content.attachments.iter().find(|a| !a.inline).unwrap();
        assert_eq!(pdf.name, "Rechnung 11.pdf");
        assert_eq!(pdf.mime_type, "application/pdf");
        assert_eq!(
            attachment_data(raw.as_bytes(), pdf.part).unwrap(),
            b"%PDF-1.4"
        );

        let rendered = render(&content, false, false);
        assert!(rendered.document.contains("data:image/png;base64,"));
        assert_eq!(rendered.remote_blocked, 0);
    }

    #[test]
    fn file_names_cannot_escape_or_hide() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("C:\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_file_name(".bashrc"), "bashrc");
        assert_eq!(safe_file_name("a\u{0}b\nc.txt"), "a_b_c.txt");
        assert_eq!(safe_file_name("  "), "anhang");
    }

    #[test]
    fn remote_css_follows_the_users_choice() {
        let html = r#"<div style="background:url('https://cdn.example/bg.png')">a</div><style>p{background:\75\72\6c(http://t.example/x.gif)}</style>"#;
        let (out, blocked) = clean(html);
        assert_eq!(blocked, 2);
        assert!(!out.contains("cdn.example") && !out.contains("t.example"));
        let (out, blocked) = sanitize_html(html, &HashMap::new(), true);
        // HTTPS loads once allowed; plain HTTP never.
        assert!(out.contains("https://cdn.example/bg.png"));
        assert!(!out.contains("t.example"));
        assert_eq!(
            blocked, 1,
            "the plain-HTTP load is still counted as blocked"
        );
    }

    #[test]
    fn absurd_nesting_falls_back_to_escaped_text() {
        let html = format!(
            "{}<b onclick=x>Hallo</b>{}",
            "<div>".repeat(1000),
            "</div>".repeat(1000)
        );
        let (out, _) = clean(&html);
        assert!(out.contains("Hallo"));
        assert!(!out.contains("<b") && !out.contains("onclick"));
    }

    #[test]
    fn mail_classes_survive_for_its_styles() {
        let (out, _) =
            clean(r#"<table class="box wide" onclick="x"><tr><td CLASS='c'>a</td></tr></table>"#);
        assert!(out.contains(r#"class="box wide""#), "{out}");
        assert!(out.contains(r#"class="c""#), "{out}");
        assert!(!out.contains("data-hc") && !out.contains("onclick"));
    }

    #[test]
    fn dark_mode_only_for_mails_that_support_it() {
        let styled = MessageContent {
            html: Some(
                "<style>.box{color:#222;background:#eee}@media (prefers-color-scheme: dark){.box{color:#eee!important;background:#222!important}}</style><table class=\"box\" bgcolor=\"#eeeeee\"><tr><td>Hallo</td></tr></table>".into(),
            ),
            ..Default::default()
        };
        let r = render(&styled, false, true);
        assert!(r.dark);
        assert!(r.document.contains("color-scheme:dark"));
        assert!(r.document.contains("prefers-color-scheme: dark"));

        // In light mode the same mail's dark rules are switched off.
        let r = render(&styled, false, false);
        assert!(!r.dark);
        assert!(!r.document.contains("prefers-color-scheme: dark"));

        let declared = MessageContent {
            html: Some("<style>:root{color-scheme: light dark}p{color:light-dark(#111,#eee)}</style><p>x</p>".into()),
            ..Default::default()
        };
        let r = render(&declared, false, false);
        assert!(
            r.document.contains(":root{color-scheme: light}"),
            "{}",
            r.document
        );

        // A mail without dark design stays on a light page, also in dark mode.
        let plain_html = MessageContent {
            html: Some("<p style=\"color:#333\">Hallo</p>".into()),
            ..Default::default()
        };
        let r = render(&plain_html, false, true);
        assert!(!r.dark);
        assert!(r.document.contains("color-scheme:light"));

        // Boilerplate `<meta name="color-scheme" content="light dark">` alone
        // does not mean the mail supports dark mode.
        let meta_only = MessageContent {
            html: Some(
                "<meta name=\"color-scheme\" content=\"light dark\"><td style=\"background-color:#ffffff\">Hallo</td>"
                    .into(),
            ),
            ..Default::default()
        };
        let r = render(&meta_only, false, true);
        assert!(!r.dark);

        // Dark-mode mail with an inline white container still gets dark text
        // if no explicit color was set on that element.
        let mixed = MessageContent {
            html: Some(
                "<style>@media (prefers-color-scheme: dark){.x{color:#eee}}</style><table><tr><td style=\"background-color:#ffffff\">Hallo</td></tr></table>"
                    .into(),
            ),
            ..Default::default()
        };
        let r = render(&mixed, false, true);
        assert!(r.dark);
        assert!(r.document.contains("color:#15110e"), "{}", r.document);

        // Plain text follows the app.
        let text = MessageContent {
            text: Some("Hallo".into()),
            ..Default::default()
        };
        assert!(render(&text, false, true).dark);
    }

    #[test]
    fn dark_page_drops_legacy_background_colors() {
        let c = MessageContent {
            html: Some("<style>@media (prefers-color-scheme: dark){body{background:#111}}</style><table bgcolor=\"#eaeded\"><tr><td>x</td></tr></table>".into()),
            ..Default::default()
        };
        assert!(!render(&c, false, true).document.contains("bgcolor"));
        assert!(render(&c, false, false).document.contains("bgcolor"));
    }

    /// A `multipart/<kind>` message from complete parts.
    fn multipart(kind: &str, parts: &[&str]) -> Vec<u8> {
        let mut raw = format!(
            "From: a@example.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/{kind}; boundary=b\r\n\r\n"
        );
        for part in parts {
            raw.push_str(&format!("--b\r\n{part}\r\n"));
        }
        raw.push_str("--b--\r\n");
        raw.into_bytes()
    }

    const PDF: &str = "Content-Type: application/pdf; name=a.pdf\r\n\
        Content-Disposition: inline; filename=a.pdf\r\n\r\nx";

    #[test]
    fn text_after_an_attachment_is_shown() {
        let raw = multipart(
            "mixed",
            &[
                "Content-Type: text/html\r\n\r\n<p>Anfang</p><!-- offen",
                PDF,
                "Content-Type: text/html\r\n\r\n<p>Ende</p>",
            ],
        );
        let c = parse(&raw);
        let doc = render(&c, false, false).document;
        assert!(doc.contains("Anfang") && doc.contains("Ende"), "{doc}");
        let text = c.text.unwrap();
        assert!(text.contains("Anfang") && text.contains("Ende"), "{text}");
        assert_eq!(c.attachments.len(), 1);

        let raw = multipart(
            "mixed",
            &[
                "Content-Type: text/plain\r\n\r\nAnfang",
                PDF,
                "Content-Type: text/plain\r\n\r\nEnde",
            ],
        );
        let c = parse(&raw);
        assert_eq!(c.text.as_deref(), Some("Anfang\n\nEnde"));
        let rendered = render(&c, false, true);
        assert!(!rendered.is_html && rendered.dark);
        assert!(rendered.document.contains("Ende"));
    }

    #[test]
    fn text_and_an_appended_html_notice_are_both_shown() {
        let raw = multipart(
            "mixed",
            &[
                "Content-Type: text/plain\r\n\r\nHallo <Max>",
                "Content-Type: text/html\r\n\r\n<p>Hinweis</p>",
            ],
        );
        let doc = render(&parse(&raw), false, false).document;
        assert!(
            doc.contains("Hallo &lt;Max&gt;") && doc.contains("Hinweis"),
            "{doc}"
        );

        // Alternatives stay alternatives.
        let raw = multipart(
            "alternative",
            &[
                "Content-Type: text/plain\r\n\r\nNur Text",
                "Content-Type: text/html\r\n\r\n<p>Schön</p>",
            ],
        );
        let c = parse(&raw);
        assert_eq!(c.text.as_deref(), Some("Nur Text"));
        assert!(!render(&c, false, false).document.contains("Nur Text"));
    }

    #[test]
    fn pictures_between_texts_are_shown_and_can_be_saved() {
        let png = "Content-Type: image/png; name=f.png\r\nContent-Disposition: inline; filename=f.png\r\n\
            Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=";
        let html = "Content-Type: text/html\r\n\r\n<p>Hallo</p>";
        let c = parse(&multipart("mixed", &[html, png, html]));
        assert_eq!(c.attachments.len(), 1);
        assert!(!c.attachments[0].inline);
        let doc = render(&c, false, false).document;
        assert_eq!(doc.matches("data:image/png").count(), 1);

        let text = "Content-Type: text/plain\r\n\r\nHallo";
        let c = parse(&multipart("mixed", &[text, png, text]));
        assert_eq!(c.attachments.len(), 1);
        assert!(c.html.is_none());

        // Placed by the mail itself: once, and not in the list.
        let png = png.replacen("\r\n", "\r\nContent-ID: <f@x>\r\n", 1);
        let html = "Content-Type: text/html\r\n\r\n<img src=\"cid:f%40x\">";
        let c = parse(&multipart("related", &[html, &png]));
        assert!(c.attachments[0].inline);
        let doc = render(&c, false, false).document;
        assert_eq!(doc.matches("data:image/png").count(), 1);
    }

    #[test]
    fn embedded_images_work_by_address_and_as_background() {
        let png = "Content-Type: image/png\r\nContent-Location: https://x.example/a.png\r\n\
            Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=";
        let html = "Content-Type: text/html\r\n\r\n<img src=\"https://x.example/a.png\">";
        let r = render(&parse(&multipart("related", &[html, png])), false, false);
        assert!(r.document.contains("<img src=\"data:image/png"));
        assert_eq!(r.remote_blocked, 0);

        let png = png.replace(
            "Content-Location: https://x.example/a.png",
            "Content-ID: <a@x>",
        );
        let html = "Content-Type: text/html\r\n\r\n<style>.k{background:url(cid:a@x)}</style>\
            <p style=\"background:url('cid:a@x')\">a</p><table background=\"cid:a@x\"><tr><td>b</table>";
        let r = render(&parse(&multipart("related", &[html, &png])), false, false);
        assert_eq!(r.document.matches("data:image/png").count(), 3);
    }

    #[test]
    fn images_too_large_to_embed_are_listed() {
        let data =
            base64::engine::general_purpose::STANDARD.encode(vec![1u8; MAX_INLINE_IMAGE + 1]);
        let jpg = format!(
            "Content-Type: image/jpeg; name=foto.jpg\r\nContent-ID: <f@x>\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{data}"
        );
        let html = "Content-Type: text/html\r\n\r\n<img src=\"cid:f@x\">";
        let c = parse(&multipart("related", &[html, &jpg]));
        assert_eq!(c.attachments.len(), 1);
        assert!(!c.attachments[0].inline);
    }

    #[test]
    fn the_mails_page_colours_are_kept() {
        let doc = |html: &str, dark| {
            let c = MessageContent {
                html: Some(html.into()),
                ..Default::default()
            };
            render(&c, false, dark).document
        };
        let html = "<!--[if mso]><body class=\"mso\"><![endif]--><body class=\"k\" bgcolor=\"#000000\" \
            text=white style='margin:0;background-image:url(https://t.example/x)' onload=\"x()\"><p>a</p></body>";
        let out = doc(html, false);
        assert!(
            out.contains(
                "<body class=\"k\" style=\"background-color:#000000;color:white;margin:0;background-image:none\">"
            ),
            "{out}"
        );
        // Values cannot leave the attribute.
        let out = doc(
            "<body bgcolor='red\"><script>' style='a:\"><script>'>x",
            false,
        );
        assert!(!out.contains("<script>") && !out.contains("red"), "{out}");

        let own_dark = "<style>@media (prefers-color-scheme: dark){.k{background:#111}}</style>\
            <body class=\"k\" bgcolor=\"#ffffff\">a</body>";
        assert!(doc(own_dark, true).contains("<body class=\"k\">"));
    }

    #[test]
    fn stretched_images_keep_their_declared_shape() {
        let (out, _) = clean(
            r#"<img src="data:image/gif;base64,AA" width="600" height="1" alt="a>b"><img src="data:image/gif;base64,AA" width="100%" height="2" style="color:red"><img src="https://t.example/x" width="600" height="400">"#,
        );
        assert!(out.contains(r#"style="--hc-ratio:600/1;""#), "{out}");
        assert!(
            out.contains(r#"style="--hc-height:2px;color:red""#),
            "{out}"
        );
        assert!(!out.contains("600/400"), "blocked images take no space");
    }

    #[test]
    fn long_and_deceptive_file_names_are_repaired() {
        let name = safe_file_name(&format!("{}.pdf", "ä".repeat(210)));
        assert!(name.len() <= 200 && name.ends_with("ä.pdf"), "{name}");
        assert_eq!(safe_file_name(&"a".repeat(300)).len(), 200);
        assert_eq!(
            safe_file_name("Rechnung\u{202e}fdp.exe"),
            "Rechnung_fdp.exe"
        );
    }

    #[test]
    fn sealed_messages_are_recognised() {
        let sealed = |ct: &str| {
            parse(format!("From: a@example.org\r\nContent-Type: {ct}\r\n\r\nMIIB").as_bytes())
                .sealed
        };
        let smime = "application/pkcs7-mime; name=smime.p7m; smime-type=";
        assert_eq!(
            sealed(&format!("{smime}enveloped-data")),
            Some(Sealed::Encrypted)
        );
        assert_eq!(sealed(&format!("{smime}signed-data")), Some(Sealed::Signed));
        assert_eq!(sealed("application/pdf"), None);
        let pgp = multipart(
            "encrypted",
            &[
                "Content-Type: application/pgp-encrypted\r\n\r\nVersion: 1",
                "Content-Type: application/octet-stream\r\n\r\nx",
            ],
        );
        assert_eq!(parse(&pgp).sealed, Some(Sealed::Encrypted));
        // Readable text with an encrypted attachment is not sealed.
        let mixed = multipart(
            "mixed",
            &[
                "Content-Type: text/plain\r\n\r\nHallo",
                "Content-Type: application/pkcs7-mime; smime-type=enveloped-data\r\n\r\nx",
            ],
        );
        assert_eq!(parse(&mixed).sealed, None);
    }
}
