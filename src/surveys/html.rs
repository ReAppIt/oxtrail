//! Adapted from PostHog's survey HTML allow list (`nh3_clean_with_allow_list`, `products/surveys/backend/api/survey.py`,
//! MIT), see THIRD_PARTY_NOTICES.md. PostHog removes what the list doesn't allow; Oxtrail refuses it.

const TAGS: &[&str] = &[
    "a",
    "abbr",
    "acronym",
    "area",
    "article",
    "aside",
    "b",
    "bdi",
    "bdo",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "dd",
    "del",
    "details",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "map",
    "mark",
    "nav",
    "ol",
    "p",
    "pre",
    "q",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "samp",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "time",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
];

/// Attributes every allowed tag may have.
const ANY: &[&str] = &["style", "lang", "title", "width", "height"];

const ATTRIBUTES: &[(&str, &[&str])] = &[
    ("a", &["href", "hreflang", "target"]),
    ("bdo", &["dir"]),
    ("blockquote", &["cite"]),
    ("col", &["align", "char", "charoff", "span"]),
    ("colgroup", &["align", "char", "charoff", "span"]),
    ("del", &["cite", "datetime"]),
    ("hr", &["align", "size", "width"]),
    ("img", &["align", "alt", "height", "src", "width"]),
    ("ins", &["cite", "datetime"]),
    ("ol", &["start", "type"]),
    ("q", &["cite"]),
    (
        "table",
        &[
            "align",
            "bgcolor",
            "border",
            "cellpadding",
            "cellspacing",
            "frame",
            "rules",
            "summary",
            "width",
        ],
    ),
    ("tbody", &["align", "char", "charoff", "valign"]),
    (
        "td",
        &[
            "abbr", "align", "axis", "bgcolor", "char", "charoff", "colspan", "headers", "height",
            "nowrap", "rowspan", "scope", "valign", "width",
        ],
    ),
    ("tfoot", &["align", "char", "charoff", "valign"]),
    (
        "th",
        &[
            "abbr", "align", "axis", "bgcolor", "char", "charoff", "colspan", "headers", "height",
            "nowrap", "rowspan", "scope", "valign", "width",
        ],
    ),
    ("thead", &["align", "char", "charoff", "valign"]),
    ("tr", &["align", "bgcolor", "char", "charoff", "valign"]),
];

/// Attributes holding a URL.
const URLS: &[&str] = &["href", "src", "cite"];

/// Why `text` holds markup outside the allow list, as a browser parses it; `None` when it holds none.
pub fn refused(text: &str) -> Option<String> {
    scan(text).err()
}

/// Walks `text` tag by tag.
fn scan(text: &str) -> Result<(), String> {
    let mut at = 0;
    while let Some(offset) = text[at..].find('<') {
        let open = at + offset + 1;
        let rest = &text[open..];
        at = open
            + match rest.bytes().next() {
                Some(byte) if byte.is_ascii_alphabetic() => start_tag(rest)?,
                Some(b'/') if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()) => {
                    end_tag(&rest[1..])? + 1
                }
                Some(b'!' | b'?') => {
                    return Err("HTML comments and declarations aren't allowed".into());
                }
                Some(b'/') => return Err("a tag must have a name".into()),
                _ => 0,
            };
    }
    Ok(())
}

/// A run of `allowed` bytes at the start of `text`.
fn run(text: &str, allowed: impl Fn(u8) -> bool) -> &str {
    let end = text
        .bytes()
        .position(|byte| !allowed(byte))
        .unwrap_or(text.len());
    &text[..end]
}

fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

fn skip_space(text: &str) -> usize {
    run(text, space).len()
}

/// Checks the tag after `<`; returns its length.
fn start_tag(text: &str) -> Result<usize, String> {
    let name = run(text, |byte| byte.is_ascii_alphanumeric());
    let tag = name.to_ascii_lowercase();
    if !TAGS.contains(&tag.as_str()) {
        return Err(format!("the tag <{tag}> isn't allowed"));
    }
    let mut at = name.len();
    loop {
        at += skip_space(&text[at..]);
        let rest = &text[at..];
        if rest.starts_with('>') {
            return Ok(at + 1);
        }
        if rest.starts_with("/>") {
            return Ok(at + 2);
        }
        let attribute = run(rest, |byte| {
            !space(byte) && !matches!(byte, b'/' | b'>' | b'=' | b'"' | b'\'' | b'<')
        });
        if attribute.is_empty() {
            return Err(format!("the tag <{tag}> isn't closed"));
        }
        let attribute = attribute.to_ascii_lowercase();
        let allowed = ANY.contains(&attribute.as_str())
            || ATTRIBUTES
                .iter()
                .any(|(name, names)| *name == tag && names.contains(&attribute.as_str()));
        if !allowed {
            return Err(format!(
                "the attribute {attribute} of <{tag}> isn't allowed"
            ));
        }
        at += attribute.len();
        let after = skip_space(&text[at..]);
        if !text[at + after..].starts_with('=') {
            continue;
        }
        at += after + 1;
        at += skip_space(&text[at..]);
        let rest = &text[at..];
        let Some(quote) = rest
            .chars()
            .next()
            .filter(|quote| matches!(quote, '"' | '\''))
        else {
            return Err(format!(
                "the attribute {attribute} of <{tag}> must be quoted"
            ));
        };
        let Some(length) = rest[1..].find(quote) else {
            return Err(format!("the tag <{tag}> isn't closed"));
        };
        value(&tag, &attribute, &rest[1..1 + length])?;
        at += length + 2;
    }
}

/// Checks the end tag after `</`; returns its length.
fn end_tag(text: &str) -> Result<usize, String> {
    let name = run(text, |byte| byte.is_ascii_alphanumeric());
    let tag = name.to_ascii_lowercase();
    if !TAGS.contains(&tag.as_str()) {
        return Err(format!("the tag </{tag}> isn't allowed"));
    }
    let at = name.len() + skip_space(&text[name.len()..]);
    if text[at..].starts_with('>') {
        Ok(at + 1)
    } else {
        Err(format!("the tag </{tag}> may have nothing but its name"))
    }
}

fn value(tag: &str, attribute: &str, value: &str) -> Result<(), String> {
    let lower = value.to_ascii_lowercase();
    if URLS.contains(&attribute) {
        let absolute = ["https://", "http://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme));
        let relative =
            !lower.contains([':', '&']) && !lower.starts_with(|c: char| c.is_ascii_control());
        if !absolute && !relative {
            return Err(format!(
                "the {attribute} of <{tag}> must be an https, http or mailto link, or a relative one"
            ));
        }
    }
    if attribute == "style"
        && ["url(", "expression", "@import", "\\", "&"]
            .iter()
            .any(|part| lower.contains(part))
    {
        return Err(format!(
            "the style of <{tag}> may not load anything or use escapes"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_what_posthog_keeps() {
        for text in [
            "How was it?",
            "3 < 5 and 7 > 2",
            "<b>Bold</b> and <i>italic</i><br><br/>",
            "<a href=\"https://example.com/?a=1&b=2\" target=\"_blank\">link</a>",
            "<a href='/pricing'>pricing</a>",
            "<p style=\"color: red\" title='t'>x</p>",
            "<img src=\"https://example.com/x.png\" alt=\"x\">",
            "<td nowrap colspan=\"2\">cell</td>",
            "&amp; &lt;script&gt;",
        ] {
            assert_eq!(refused(text), None, "{text}");
        }
    }

    #[test]
    fn refuses_what_could_run() {
        for (text, why) in [
            (
                "<script>alert(1)</script>",
                "the tag <script> isn't allowed",
            ),
            (
                "<img src=x onerror=alert(1)>",
                "the attribute src of <img> must be quoted",
            ),
            (
                "<img src=\"x\" onerror=\"alert(1)\">",
                "the attribute onerror of <img> isn't allowed",
            ),
            (
                "<a href=\"javascript:alert(1)\">x</a>",
                "the href of <a> must be an https, http or mailto link, or a relative one",
            ),
            (
                "<a href=\"java&#115;cript:alert(1)\">x</a>",
                "the href of <a> must be an https, http or mailto link, or a relative one",
            ),
            (
                "<a href=\" javascript:alert(1)\">x</a>",
                "the href of <a> must be an https, http or mailto link, or a relative one",
            ),
            (
                "<p style=\"background:url(https://x)\">",
                "the style of <p> may not load anything or use escapes",
            ),
            (
                "<!-- x -->",
                "HTML comments and declarations aren't allowed",
            ),
            ("<svg onload=alert(1)>", "the tag <svg> isn't allowed"),
            ("<b", "the tag <b> isn't closed"),
            ("</script>", "the tag </script> isn't allowed"),
            (
                "<iframe src=\"https://x\">",
                "the tag <iframe> isn't allowed",
            ),
        ] {
            assert_eq!(refused(text).as_deref(), Some(why), "{text}");
        }
    }
}
