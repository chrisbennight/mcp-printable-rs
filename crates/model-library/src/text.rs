//! Untrusted text from public sites, as plain text.

use url::Url;

/// Site text on one line: runs of whitespace become one space.
pub(crate) fn plain(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A URL slug of ASCII letters, digits and hyphens, or nothing.
pub(crate) fn slug(value: Option<&str>) -> Option<&str> {
    value.filter(|slug| {
        !slug.is_empty()
            && slug
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// An HTTPS link without credentials, or nothing.
pub(crate) fn web_url(value: Option<&str>) -> Option<String> {
    let value = value?;
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some())
    .then(|| url.into())
}

/// [`plain`] for an optional value, treating blank text as absent.
pub(crate) fn optional(value: Option<&str>) -> Option<String> {
    value.map(plain).filter(|value| !value.is_empty())
}

/// Reduce an HTML fragment to plain text. Script and style contents are
/// dropped, and the common character references are decoded.
pub(crate) fn from_html(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        text.push(' ');
        let tag = &rest[start + 1..];
        let Some(end) = tag.find('>') else {
            rest = "";
            break;
        };
        let name = tag[..end]
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        rest = &tag[end + 1..];
        if matches!(name.as_str(), "script" | "style") {
            let closing = format!("</{name}");
            let found = rest
                .as_bytes()
                .windows(closing.len())
                .position(|part| part.eq_ignore_ascii_case(closing.as_bytes()));
            rest = match found {
                Some(position) => rest[position..]
                    .find('>')
                    .map_or("", |close| &rest[position + close + 1..]),
                None => "",
            };
        }
    }
    text.push_str(rest);
    plain(&decode_references(&text))
}

fn decode_references(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        let candidate = &rest[start..];
        // Only as far as a reference can reach, so a long text stays cheap.
        let Some(end) = candidate.bytes().take(11).position(|byte| byte == b';') else {
            decoded.push('&');
            rest = &candidate[1..];
            continue;
        };
        let reference = &candidate[1..end];
        let character = match reference {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => reference
                .strip_prefix("#x")
                .or_else(|| reference.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| reference.strip_prefix('#')?.parse().ok())
                .and_then(char::from_u32),
        };
        match character {
            Some(character) => {
                decoded.push(character);
                rest = &candidate[end + 1..];
            }
            None => {
                decoded.push('&');
                rest = &candidate[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_text_is_whole_and_on_one_line() {
        assert_eq!(plain("  a\n\tb c  "), "a b c");
        assert_eq!(plain(&"d".repeat(5000)).len(), 5000);
        assert_eq!(optional(Some(" \n ")), None);
    }

    #[test]
    fn slugs_and_links_must_be_plain() {
        assert_eq!(slug(Some("low-poly-bowl")), Some("low-poly-bowl"));
        for bad in ["", "a b", "a/b", "line\nbreak"] {
            assert_eq!(slug(Some(bad)), None, "{bad}");
        }
        assert_eq!(
            web_url(Some("https://media.printables.com/a.png")).as_deref(),
            Some("https://media.printables.com/a.png")
        );
        for bad in [
            "http://media.printables.com/a.png",
            "javascript:alert(1)",
            "https://user:pass@example.com/a.png",
            "not a link",
        ] {
            assert_eq!(web_url(Some(bad)), None, "{bad}");
        }
    }

    #[test]
    fn html_is_reduced_to_plain_text_without_scripts() {
        let html = "<p>Print&nbsp;at <b>0.2&nbsp;mm</b> &amp; 15%</p><script>alert('x')</script><style>p{}</style>Done &#8212; &#x2713; &bogus; a & b";
        assert_eq!(
            from_html(html),
            "Print at 0.2 mm & 15% Done — ✓ &bogus; a & b"
        );
        assert_eq!(from_html("<p>unterminated <b"), "unterminated");
        assert_eq!(from_html("x<SCRIPT >y</Script >z"), "x z");
        // Takes minutes if each reference or script searches the whole rest.
        assert_eq!(from_html(&"&".repeat(4 << 20)).len(), 4 << 20);
        assert_eq!(from_html(&"<script></script>".repeat(1 << 18)), "");
    }
}
