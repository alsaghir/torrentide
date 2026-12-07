//! BitTorrent magnet links identify torrents before their metadata is available.

use std::{collections::HashSet, net::SocketAddr, str::FromStr};

use url::Url;

use crate::TorrentId;

const BTIH_PREFIX: &str = "urn:btih:";
const MAGNET_SCHEME: &str = "magnet";
const MAGNET_PREFIX: &str = "magnet:";

/// A magnet link (BEP 9) to a torrent whose metadata is fetched from peers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Magnet {
    uri: String,
    id: TorrentId,
    name: Option<String>,
    trackers: Vec<Url>,
    peers: Vec<SocketAddr>,
}

/// Why a string could not be parsed as a BitTorrent magnet link.
#[derive(Debug, thiserror::Error)]
pub enum MagnetError {
    /// The input is not a valid URL.
    #[error("invalid magnet URI")]
    Invalid(#[from] url::ParseError),
    /// The URL uses a different scheme.
    #[error("expected the magnet scheme")]
    NotMagnet,
    /// No v1 exact topic was provided.
    #[error("a v1 info hash (btih) is required")]
    MissingInfoHash,
    /// The v1 exact topic has an invalid hash encoding.
    #[error("invalid v1 info hash in exact topic {0:?}")]
    InvalidInfoHash(String),
    /// The v1 exact topics refer to different torrents.
    #[error("conflicting v1 info hashes")]
    ConflictingInfoHashes,
}

/// Why a list of magnet links could not be submitted.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// There were no nonblank lines.
    #[error("no links entered")]
    Empty,
    /// A line was neither a magnet URI nor a bare v1 info hash.
    #[error("line {line}: expected a magnet link or v1 info hash")]
    NotLink {
        /// The one-based input line number.
        line: usize,
    },
    /// A magnet URI failed validation.
    #[error("line {line}: {source}")]
    Invalid {
        /// The one-based input line number.
        line: usize,
        /// The reason the link was rejected.
        source: MagnetError,
    },
}

/// Parses one magnet URI or bare v1 info hash per line, in first-seen order.
///
/// Surrounding whitespace, blank lines, and repeated trimmed lines are ignored.
///
/// # Errors
///
/// Returns [`LinkError`] for the first invalid line, or if there are no links.
pub fn parse_links(text: &str) -> Result<Vec<Magnet>, LinkError> {
    let mut seen = HashSet::new();
    let mut magnets = Vec::new();
    let lines = text.lines().map(str::trim).enumerate();
    for (index, text) in lines {
        if text.is_empty() || !seen.insert(text) {
            continue;
        }
        let line = index + 1;
        let magnet = if has_magnet_prefix(text) {
            text.parse()
        } else if decode_hash(text).is_some() {
            format!("{MAGNET_PREFIX}?xt={BTIH_PREFIX}{text}").parse()
        } else {
            return Err(LinkError::NotLink { line });
        };
        magnets.push(magnet.map_err(|source| LinkError::Invalid { line, source })?);
    }
    if magnets.is_empty() {
        return Err(LinkError::Empty);
    }
    Ok(magnets)
}

/// Selects magnet-looking lines and bare v1 info hashes from clipboard text.
///
/// Selected lines are trimmed and retained in original order, including duplicates.
/// Each ends with a newline. Magnet URIs are validated only on submission.
#[must_use]
pub fn prefill_links(text: &str) -> String {
    let mut prefill = String::new();
    let lines = text.lines().map(str::trim);
    for line in lines {
        if has_magnet_prefix(line) || decode_hash(line).is_some() {
            prefill.push_str(line);
            prefill.push('\n');
        }
    }
    prefill
}

/// Builds a canonical BEP 9 magnet URI for a torrent.
#[must_use]
pub fn magnet_uri(id: TorrentId, name: Option<&str>, trackers: &[Url]) -> String {
    use std::fmt::Write;
    let mut uri = format!("{MAGNET_PREFIX}?xt={BTIH_PREFIX}{id}");
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        let _ = write!(uri, "&dn={encoded}");
    }
    for tracker in trackers {
        let encoded: String =
            url::form_urlencoded::byte_serialize(tracker.as_str().as_bytes()).collect();
        let _ = write!(uri, "&tr={encoded}");
    }
    uri
}

pub(crate) fn has_magnet_prefix(text: &str) -> bool {
    text.get(..MAGNET_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(MAGNET_PREFIX))
}

impl FromStr for Magnet {
    type Err = MagnetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let uri = s.trim();
        let url = Url::parse(uri)?;
        if url.scheme() != MAGNET_SCHEME {
            return Err(MagnetError::NotMagnet);
        }

        let mut id = None;
        let mut name = None;
        let mut trackers = Vec::new();
        let mut peers = Vec::new();
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" if value
                    .get(..BTIH_PREFIX.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(BTIH_PREFIX)) =>
                {
                    let hash = &value[BTIH_PREFIX.len()..];
                    let next_id = decode_hash(hash)
                        .map(TorrentId::from_info_hash)
                        .ok_or_else(|| MagnetError::InvalidInfoHash(value.into_owned()))?;

                    if id.is_some_and(|previous| previous != next_id) {
                        return Err(MagnetError::ConflictingInfoHashes);
                    }
                    id = Some(next_id);
                }
                "dn" if name.is_none() => name = Some(value),
                "tr" => match Url::parse(&value) {
                    Ok(tracker) if !trackers.contains(&tracker) => trackers.push(tracker),
                    Ok(_) => {}
                    Err(_) => tracing::debug!(%value, "ignoring tr without a valid URL"),
                },
                "x.pe" => match value.parse::<SocketAddr>() {
                    Ok(peer) if !peers.contains(&peer) => peers.push(peer),
                    Ok(_) => {}
                    // BEP 9 permits hostnames, but parsing does not resolve them.
                    Err(_) => tracing::debug!(%value, "ignoring x.pe without a socket address"),
                },
                _ => {}
            }
        }

        Ok(Self {
            uri: uri.to_owned(),
            id: id.ok_or(MagnetError::MissingInfoHash)?,
            name: name
                .filter(|name| !name.is_empty())
                .map(std::borrow::Cow::into_owned),
            trackers,
            peers,
        })
    }
}

impl Magnet {
    /// The link exactly as given, apart from surrounding whitespace.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The torrent ID from the v1 info hash.
    #[must_use]
    pub const fn id(&self) -> TorrentId {
        self.id
    }

    /// The display name (`dn`), if the link has one.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Tracker URLs (`tr`) to announce to.
    #[must_use]
    pub fn trackers(&self) -> &[Url] {
        &self.trackers
    }

    /// Peer addresses (`x.pe`) to ask for metadata directly.
    #[must_use]
    pub fn peers(&self) -> &[SocketAddr] {
        &self.peers
    }
}

fn decode_hash(hash: &str) -> Option<[u8; 20]> {
    match hash.len() {
        40 => decode_hex(hash),
        32 => decode_base32(hash),
        _ => None,
    }
}

pub(crate) fn decode_hex(hash: &str) -> Option<[u8; 20]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte.to_ascii_lowercase() {
            b'0'..=b'9' => Some(byte - b'0'),
            lower @ b'a'..=b'f' => Some(lower - b'a' + 10),
            _ => None,
        }
    }

    let mut bytes = [0; 20];
    for (out, &[high, low]) in bytes.iter_mut().zip(hash.as_bytes().as_chunks::<2>().0) {
        *out = (nibble(high)? << 4) | nibble(low)?;
    }
    Some(bytes)
}

fn decode_base32(hash: &str) -> Option<[u8; 20]> {
    let mut bytes = [0; 20];
    let mut out = bytes.iter_mut();
    // Five bits per RFC 4648 symbol; fewer than eight bits carry into the next symbol.
    let mut buffer = 0u16;
    let mut bits = 0;
    for byte in hash.bytes() {
        let symbol = match byte.to_ascii_uppercase() {
            upper @ b'A'..=b'Z' => upper - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | u16::from(symbol);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            *out.next()? = (buffer >> bits).to_le_bytes()[0];
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_links_accepts_both_prefix_cases_and_bare_hash_encodings() {
        let hex = "0101010101010101010101010101010101010101";
        let base32 = "aeaqcaibaeaqcaibaeaqcaibaeaqcaib";
        let lower = format!("magnet:?xt=urn:btih:{hex}&dn=lower");
        let upper = format!("MAGNET:?xt=urn:btih:{hex}&dn=upper");
        let links = parse_links(&format!(
            "  {lower} \r\n\n{upper}\n{hex}\n{base32}\n\t{lower}"
        ))
        .expect("links parse");
        let uris: Vec<_> = links.iter().map(Magnet::uri).collect();
        assert_eq!(
            uris,
            [
                lower,
                upper,
                format!("magnet:?xt=urn:btih:{hex}"),
                format!("magnet:?xt=urn:btih:{base32}"),
            ]
        );
        assert!(
            links
                .iter()
                .all(|link| link.id() == TorrentId::from_info_hash([1; 20]))
        );
    }

    #[test]
    fn parse_links_reports_first_invalid_line_counting_blanks() {
        let error = parse_links("0101010101010101010101010101010101010101\n\nbad\nmagnet:")
            .expect_err("invalid line");
        assert!(matches!(error, LinkError::NotLink { line: 3 }));
        assert_eq!(
            error.to_string(),
            "line 3: expected a magnet link or v1 info hash"
        );
    }

    #[test]
    fn parse_links_reports_the_magnet_error() {
        let error = parse_links("\nMAGNET:?dn=missing").expect_err("missing exact topic");
        assert!(matches!(
            error,
            LinkError::Invalid {
                line: 2,
                source: MagnetError::MissingInfoHash
            }
        ));
        assert_eq!(
            error.to_string(),
            "line 2: a v1 info hash (btih) is required"
        );
    }

    #[test]
    fn parse_links_rejects_empty_input() {
        let error = parse_links(" \n\t").expect_err("no links in whitespace");
        assert!(matches!(error, LinkError::Empty));
        assert_eq!(error.to_string(), "no links entered");
    }

    #[test]
    fn prefill_links_selects_candidates_in_clipboard_order() {
        let hex = "0101010101010101010101010101010101010101";
        let base32 = "AEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIB";
        let clipboard = format!(
            " heading \n  {hex} \r\n\n MAGNET:?dn=check-me \n{base32}\n{hex}\n{hex}g\nhttps://example.com"
        );
        assert_eq!(
            prefill_links(&clipboard),
            format!("{hex}\nMAGNET:?dn=check-me\n{base32}\n{hex}\n")
        );
        assert_eq!(prefill_links("not a link\n\n"), "");
    }

    const HEX: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE32: &str = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";

    fn link(query: &str) -> String {
        format!("magnet:?xt=urn:btih:{HEX}{query}")
    }

    #[test]
    fn parses_hex_in_either_case() {
        let lower: Magnet = link("").parse().unwrap();
        let upper: Magnet = format!("MAGNET:?xt=URN:BTIH:{}", HEX.to_ascii_uppercase())
            .parse()
            .unwrap();
        assert_eq!(lower.id().to_string(), HEX);
        assert_eq!(upper.id(), lower.id());
    }

    #[test]
    fn parses_base32_in_either_case() {
        for hash in [BASE32.to_owned(), BASE32.to_ascii_lowercase()] {
            let magnet: Magnet = format!("magnet:?xt=urn:btih:{hash}").parse().unwrap();
            assert_eq!(magnet.id().to_string(), HEX);
        }
    }

    #[test]
    fn decodes_first_display_name() {
        let magnet: Magnet = link("&dn=My%20File&dn=Other+Name").parse().unwrap();
        assert_eq!(magnet.name(), Some("My File"));
    }

    #[test]
    fn missing_display_name_is_none() {
        let magnet: Magnet = link("").parse().unwrap();
        assert_eq!(magnet.name(), None);
    }

    #[test]
    fn empty_first_display_name_is_none() {
        let magnet: Magnet = link("&dn=&dn=Other").parse().unwrap();
        assert_eq!(magnet.name(), None);
    }

    #[test]
    fn parses_trackers_in_order() {
        let magnet: Magnet = link("&tr=http%3A%2F%2Ft.example%2Fannounce&tr=udp://a.example:80")
            .parse()
            .unwrap();
        assert_eq!(
            magnet
                .trackers()
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            ["http://t.example/announce", "udp://a.example:80"]
        );
    }

    #[test]
    fn skips_invalid_trackers() {
        let magnet: Magnet = link("&tr=not-a-url&tr=http://t.example/announce")
            .parse()
            .unwrap();
        assert_eq!(
            magnet.trackers(),
            [Url::parse("http://t.example/announce").unwrap()]
        );
    }

    #[test]
    fn drops_duplicate_trackers() {
        let magnet: Magnet =
            link("&tr=http://t.example/announce&tr=http%3A%2F%2Ft.example%2Fannounce")
                .parse()
                .unwrap();
        assert_eq!(
            magnet.trackers(),
            [Url::parse("http://t.example/announce").unwrap()]
        );
    }

    #[test]
    fn parses_ipv4_and_ipv6_peers_in_order() {
        let magnet: Magnet = link("&x.pe=1.2.3.4:6881&x.pe=%5B::1%5D:6881")
            .parse()
            .unwrap();
        assert_eq!(
            magnet.peers(),
            [
                SocketAddr::from(([1, 2, 3, 4], 6881)),
                "[::1]:6881".parse().unwrap()
            ]
        );
    }

    #[test]
    fn skips_hostname_peers() {
        let magnet: Magnet = link("&x.pe=example.org:6881").parse().unwrap();
        assert_eq!(magnet.peers(), []);
    }

    #[test]
    fn drops_duplicate_peers() {
        let magnet: Magnet = link("&x.pe=[::1]:6881&x.pe=[0:0:0:0:0:0:0:1]:6881")
            .parse()
            .unwrap();
        assert_eq!(
            magnet.peers(),
            ["[::1]:6881".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn rejects_other_schemes() {
        assert!(matches!(
            "https://example.org".parse::<Magnet>(),
            Err(MagnetError::NotMagnet)
        ));
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(matches!(
            "not a URL".parse::<Magnet>(),
            Err(MagnetError::Invalid(
                url::ParseError::RelativeUrlWithoutBase
            ))
        ));
    }

    #[test]
    fn requires_a_v1_info_hash() {
        assert!(matches!(
            format!("magnet:?xt=urn:btmh:1220{}", "ab".repeat(32)).parse::<Magnet>(),
            Err(MagnetError::MissingInfoHash)
        ));
    }

    #[test]
    fn rejects_invalid_hash_length() {
        assert!(matches!(
            "magnet:?xt=urn:btih:0123".parse::<Magnet>(),
            Err(MagnetError::InvalidInfoHash(value)) if value == "urn:btih:0123"
        ));
    }

    #[test]
    fn rejects_invalid_hash_characters() {
        for hash in [
            "g".repeat(40),
            "0".repeat(32),
            format!("{}=", &BASE32[..31]),
        ] {
            let topic = format!("urn:btih:{hash}");
            assert!(matches!(
                format!("magnet:?xt={topic}").parse::<Magnet>(),
                Err(MagnetError::InvalidInfoHash(value)) if value == topic
            ));
        }
    }

    #[test]
    fn rejects_conflicting_info_hashes() {
        assert!(matches!(
            link(&format!("&xt=urn:btih:{}", "ab".repeat(20))).parse::<Magnet>(),
            Err(MagnetError::ConflictingInfoHashes)
        ));
    }

    #[test]
    fn accepts_equivalent_info_hashes() {
        let magnet: Magnet = link(&format!("&xt=urn:btih:{BASE32}")).parse().unwrap();
        assert_eq!(magnet.id().to_string(), HEX);
    }

    #[test]
    fn preserves_uri_except_for_surrounding_whitespace() {
        let uri =
            format!("MAGNET:?xt=urn:btmh:ignored&xt=URN%3Abtih%3A{HEX}&dn=My+File&tr=ignored");
        let magnet: Magnet = format!(" \t{uri}\n ").parse().unwrap();
        assert_eq!(magnet.uri(), uri);
    }

    #[test]
    fn magnet_uri_round_trips_name_and_trackers() {
        let id = TorrentId::from_info_hash([0xab; 20]);
        let trackers: Vec<Url> = vec![
            "http://tracker.example/announce".parse().unwrap(),
            "udp://tracker.example:6969/announce".parse().unwrap(),
        ];

        let uri = magnet_uri(id, Some("Ubuntu 24.04 & ISO"), &trackers);
        let parsed: Magnet = uri.parse().unwrap();

        assert_eq!(parsed.id(), id);
        assert_eq!(parsed.name(), Some("Ubuntu 24.04 & ISO"));
        assert_eq!(parsed.trackers(), trackers.as_slice());
    }
}
