//! Parsing tracker URLs entered by the user.

use std::{collections::HashSet, net::IpAddr};

use url::Url;

/// URL schemes of the tracker protocols the engine announces to.
const SCHEMES: [&str; 3] = ["http", "https", "udp"];

/// Why a tracker URL was rejected.
#[derive(Debug, thiserror::Error)]
pub enum TrackerError {
    /// The text was not a URL.
    #[error(transparent)]
    Invalid(#[from] url::ParseError),
    /// The URL is of a protocol other than HTTP(S) or UDP.
    #[error("expected an http, https or udp tracker URL")]
    UnsupportedScheme,
}

/// A line of a tracker list was rejected.
#[derive(Debug, thiserror::Error)]
#[error("line {line}: {source}")]
pub struct TrackerListError {
    /// The one-based input line number.
    pub line: usize,
    /// The reason the line was rejected.
    #[source]
    pub source: TrackerError,
}

/// Parses one tracker announce URL, ignoring surrounding whitespace.
///
/// # Errors
///
/// [`TrackerError`] if the text is not an HTTP(S) or UDP URL.
pub fn parse_tracker(text: &str) -> Result<Url, TrackerError> {
    let url = Url::parse(text.trim())?;
    if !SCHEMES.contains(&url.scheme()) {
        return Err(TrackerError::UnsupportedScheme);
    }
    Ok(url)
}

/// Parses one tracker URL per line, in first-seen order.
///
/// Blank lines and repeated URLs are ignored, so an empty list is valid and means no
/// trackers.
///
/// # Errors
///
/// Returns [`TrackerListError`] for the first invalid line.
pub fn parse_trackers(text: &str) -> Result<Vec<Url>, TrackerListError> {
    let mut seen = HashSet::new();
    let mut trackers = Vec::new();
    for (index, text) in text.lines().enumerate() {
        if text.trim().is_empty() {
            continue;
        }
        let url = parse_tracker(text).map_err(|source| TrackerListError {
            line: index + 1,
            source,
        })?;
        if seen.insert(url.clone()) {
            trackers.push(url);
        }
    }
    Ok(trackers)
}

/// Formats a tracker URL's host for the `Tracker Name` column, matching `BiglyBT`'s
/// `TrackerNameItem` rules.
///
/// - `*.dht` hosts return `"dht"`.
/// - IP literals and `.onion`/`.i2p`/`.loki` hosts are returned verbatim.
/// - Public hostnames walk right-to-left keeping up to 5 dot-separated labels: always the
///   rightmost 2 labels, plus additional labels shorter than 11 characters (trimming long
///   passkey subdomains).
#[must_use]
pub fn tracker_name_from_url(url: &Url) -> String {
    let Some(host) = url.host_str() else {
        return String::new();
    };
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    let tld = trimmed.rsplit_once('.').map(|(_, tail)| tail);
    if tld.is_some_and(|ext| ext.eq_ignore_ascii_case("dht")) {
        return "dht".to_owned();
    }
    if trimmed.parse::<IpAddr>().is_ok()
        || tld.is_some_and(|ext| {
            ext.eq_ignore_ascii_case("onion")
                || ext.eq_ignore_ascii_case("i2p")
                || ext.eq_ignore_ascii_case("loki")
        })
    {
        return trimmed.to_owned();
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    let mut chosen: Vec<&str> = Vec::new();
    for &chunk in parts.iter().rev() {
        if chosen.len() > 4 {
            break;
        }
        if chosen.len() < 2 || chunk.len() < 11 {
            chosen.push(chunk);
        } else {
            break;
        }
    }
    chosen.reverse();
    chosen.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_urls_in_order_without_blanks_or_repeats() {
        let trackers = parse_trackers(concat!(
            " udp://b.example:6969/announce \n\nhttp://a.example/announce\n",
            "udp://b.example:6969/announce\nhttps://c.example/a",
        ))
        .unwrap();

        let urls: Vec<_> = trackers.iter().map(Url::as_str).collect();
        assert_eq!(
            urls,
            [
                "udp://b.example:6969/announce",
                "http://a.example/announce",
                "https://c.example/a"
            ]
        );
    }

    #[test]
    fn tracker_name_matches_biglybt_host_trimming_rules() {
        let name = |s: &str| tracker_name_from_url(&Url::parse(s).unwrap());
        assert_eq!(
            name("https://tracker.example.org:443/announce"),
            "tracker.example.org"
        );
        // Long passkey subdomain (>= 11 chars) is trimmed while keeping tracker + domain.
        assert_eq!(
            name("https://0123456789abcdef.tracker.example.org/announce"),
            "tracker.example.org"
        );
        // Rightmost two labels are always kept even if second label is >= 11 chars.
        assert_eq!(
            name("https://verylongtrackername.org/announce"),
            "verylongtrackername.org"
        );
        assert_eq!(name("http://127.0.0.1:6969/announce"), "127.0.0.1");
        assert_eq!(name("http://[::1]:6969/announce"), "::1");
        assert_eq!(
            name("http://abc1234567890.onion/announce"),
            "abc1234567890.onion"
        );
        assert_eq!(name("dht://foo.dht/announce"), "dht");
    }

    #[test]
    fn an_empty_list_is_valid() {
        assert_eq!(parse_trackers(" \n").unwrap(), Vec::<Url>::new());
    }

    #[test]
    fn reports_the_first_invalid_line_counting_blanks() {
        let error =
            parse_trackers("http://a.example/\n\nnot a url\nftp://x").expect_err("invalid line");

        assert_eq!(error.line, 3);
        assert!(matches!(error.source, TrackerError::Invalid(_)));
        assert_eq!(error.to_string(), "line 3: relative URL without a base");
    }

    #[test]
    fn rejects_other_protocols() {
        let error = parse_tracker("wss://t.example/announce").expect_err("unsupported");

        assert!(matches!(error, TrackerError::UnsupportedScheme));
        assert_eq!(
            error.to_string(),
            "expected an http, https or udp tracker URL"
        );
    }
}
