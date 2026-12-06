//! The Windows "HTML Format" header.

use crate::error::{Error, ErrorKind, Result};

const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";
const PREFIX: &str = "<html><body><!--StartFragment-->";
const SUFFIX: &str = "<!--EndFragment--></body></html>";

/// Wraps an HTML fragment in the "HTML Format" header and body.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encode(html: &str) -> Result<Vec<u8>> {
    if html.contains('\0') {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "HTML contains a NUL character",
        ));
    }
    // Every field has a fixed width, so the header length does not depend on the values.
    let header_len = header(0, 0, 0, 0).len();
    let start_fragment = header_len + PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + SUFFIX.len();
    let header = header(header_len, end_html, start_fragment, end_fragment);
    Ok([header.as_str(), PREFIX, html, SUFFIX]
        .concat()
        .into_bytes())
}

/// Returns the fragment of "HTML Format" data.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn decode(data: &[u8]) -> String {
    let data = match data.iter().position(|&b| b == 0) {
        Some(nul) => &data[..nul],
        None => data,
    };
    // The body never starts inside the header, even if StartHTML says so.
    let first_tag = data.iter().position(|&b| b == b'<').unwrap_or(data.len());
    let header_end = match offset(data, "StartHTML") {
        Some(start) if start <= data.len() => start.max(first_tag),
        _ => first_tag,
    };
    // Some writers count characters, not bytes, so offsets that are in range
    // can still be wrong. When the comments exist, the offsets must point at them.
    let has_comments = find(data, START_FRAGMENT.as_bytes()).is_some();
    let fragment = match (offset(data, "StartFragment"), offset(data, "EndFragment")) {
        (Some(start), Some(end))
            if header_end <= start
                && start <= end
                && end <= data.len()
                && (!has_comments
                    || (data[..start].ends_with(START_FRAGMENT.as_bytes())
                        && data[end..].starts_with(END_FRAGMENT.as_bytes()))) =>
        {
            &data[start..end]
        }
        _ => search(&data[header_end..]),
    };
    String::from_utf8_lossy(fragment).into_owned()
}

fn header(
    start_html: usize,
    end_html: usize,
    start_fragment: usize,
    end_fragment: usize,
) -> String {
    format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
    )
}

/// The value of one numeric header field. The header ends at the first `<`.
fn offset(data: &[u8], name: &str) -> Option<usize> {
    let header_end = data.iter().position(|&b| b == b'<').unwrap_or(data.len());
    let header = std::str::from_utf8(&data[..header_end]).ok()?;
    header.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() == name {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

/// The text between the fragment comments, or all of `body` without them.
fn search(body: &[u8]) -> &[u8] {
    let Some(start) = find(body, START_FRAGMENT.as_bytes()) else {
        return body;
    };
    let rest = &body[start + START_FRAGMENT.len()..];
    match rfind(rest, END_FRAGMENT.as_bytes()) {
        Some(end) => &rest[..end],
        None => body,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offsets(data: &[u8]) -> [usize; 4] {
        ["StartHTML", "EndHTML", "StartFragment", "EndFragment"]
            .map(|name| offset(data, name).unwrap())
    }

    #[test]
    fn round_trip_non_ascii_uses_byte_offsets() {
        let html = "<b>héllo wörld ✓ 日本</b>";
        let data = encode(html).unwrap();
        let [start_html, end_html, start_fragment, end_fragment] = offsets(&data);
        assert_eq!(&data[start_html..start_html + 6], b"<html>");
        assert_eq!(end_html, data.len());
        assert_eq!(&data[start_fragment..end_fragment], html.as_bytes());
        assert_eq!(decode(&data), html);
    }

    #[test]
    fn encoded_body_contains_both_fragment_comments() {
        let data = String::from_utf8(encode("<p>x</p>").unwrap()).unwrap();
        assert!(data.starts_with("Version:0.9\r\n"));
        assert!(data.contains("<!--StartFragment--><p>x</p><!--EndFragment-->"));
    }

    #[test]
    fn wrong_offsets_fall_back_to_fragment_comments() {
        let data = "Version:0.9\r\nStartHTML:0000000097\r\nEndHTML:0000009999\r\nStartFragment:0000000500\r\nEndFragment:0000009000\r\n<html><body><!--StartFragment-->ü<i>x</i><!--EndFragment--></body></html>";
        assert_eq!(decode(data.as_bytes()), "ü<i>x</i>");
    }

    #[test]
    fn character_count_offsets_fall_back_to_fragment_comments() {
        let html = "日本語のテキスト<b>x</b>";
        let data = String::from_utf8(encode(html).unwrap()).unwrap();
        let [_, _, start_fragment, _] = offsets(data.as_bytes());
        let wrong_end = format!("EndFragment:{:010}", start_fragment + html.chars().count());
        let right_end = format!("EndFragment:{:010}", start_fragment + html.len());
        let data = data.replace(&right_end, &wrong_end);
        assert_eq!(decode(data.as_bytes()), html);
    }

    #[test]
    fn start_html_inside_the_header_is_ignored() {
        let data = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\n<p>x</p>";
        assert_eq!(decode(data.as_bytes()), "<p>x</p>");
    }

    #[test]
    fn missing_offsets_and_comments_return_everything_after_the_header() {
        let data = "Version:0.9\r\nStartHTML:-1\r\n<p>x</p>";
        assert_eq!(decode(data.as_bytes()), "<p>x</p>");
    }

    #[test]
    fn fragment_with_comments() {
        let html = "<!-- a --><p>x</p><!--EndFragment--><!-- b -->";
        let data = encode(html).unwrap();
        assert_eq!(decode(&data), html);

        let without_offsets = String::from_utf8(data)
            .unwrap()
            .replace("StartFragment:0", "StartFragment:9");
        assert_eq!(decode(without_offsets.as_bytes()), html);
    }

    #[test]
    fn decode_stops_at_trailing_nuls() {
        let mut data = encode("<p>x</p>").unwrap();
        data.extend_from_slice(&[0; 16]);
        assert_eq!(decode(&data), "<p>x</p>");

        let mut bad = b"Version:0.9\r\n<!--StartFragment-->y<!--EndFragment-->".to_vec();
        bad.extend_from_slice(&[0, 0, b'z']);
        assert_eq!(decode(&bad), "y");
    }

    #[test]
    fn interior_nul_is_invalid_input() {
        let error = encode("a\0b").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
}
