// SPDX-License-Identifier: GPL-3.0-or-later

//! Stratum V2 pool URL and authority public key parsing.
//!
//! Accepted URLs are `stratum2+tcp://host:port` and `sv2://host:port`,
//! optionally followed by `/<authority_pubkey>`. The authority public key is
//! the pool's long-term Noise key in Base58Check form; when present, the
//! Noise handshake fails unless the pool proves it holds the matching secret
//! key, which prevents man-in-the-middle attacks.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use secp256k1::XOnlyPublicKey;

/// URL schemes that select Stratum V2.
pub const SV2_SCHEMES: [&str; 2] = ["stratum2+tcp://", "sv2://"];

/// Longest authority public key string accepted (Base58Check of 34 bytes is
/// under 52 characters).
const MAX_AUTHORITY_KEY_LEN: usize = 64;

/// A pool authority public key (x-only secp256k1 key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorityKey(pub XOnlyPublicKey);

/// A parsed Stratum V2 pool URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sv2Url {
    /// `host:port` suitable for `TcpStream::connect`.
    pub address: String,
    /// Authority public key embedded in the URL path, if any.
    pub authority_key: Option<AuthorityKey>,
}

/// Why a URL or authority key was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sv2UrlError {
    NotSv2,
    BadHost,
    BadPort,
    BadAuthorityKey(&'static str),
}

impl fmt::Display for Sv2UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSv2 => write!(f, "URL is not a Stratum V2 URL"),
            Self::BadHost => write!(f, "invalid pool host"),
            Self::BadPort => write!(f, "invalid pool port"),
            Self::BadAuthorityKey(why) => write!(f, "invalid authority public key: {why}"),
        }
    }
}

impl std::error::Error for Sv2UrlError {}

/// Whether `url` selects Stratum V2 by its scheme.
pub fn is_sv2_url(url: &str) -> bool {
    let url = url.trim();
    SV2_SCHEMES.iter().any(|s| url.starts_with(s))
}

/// Decodes a Base58Check authority public key: version `1` (little-endian
/// u16), the 32-byte x-only key, and a 4-byte checksum.
pub fn decode_authority_key(text: &str) -> Result<AuthorityKey, Sv2UrlError> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_AUTHORITY_KEY_LEN {
        return Err(Sv2UrlError::BadAuthorityKey("wrong length"));
    }
    let decoded = bs58::decode(text)
        .with_check(None)
        .into_vec()
        .map_err(|_| Sv2UrlError::BadAuthorityKey("bad Base58Check encoding or checksum"))?;
    if decoded.len() != 34 {
        return Err(Sv2UrlError::BadAuthorityKey("wrong decoded length"));
    }
    if u16::from_le_bytes([decoded[0], decoded[1]]) != 1 {
        return Err(Sv2UrlError::BadAuthorityKey("unsupported key version"));
    }
    let key = XOnlyPublicKey::from_slice(&decoded[2..])
        .map_err(|_| Sv2UrlError::BadAuthorityKey("not a valid secp256k1 key"))?;
    Ok(AuthorityKey(key))
}

/// Encodes an authority public key back to Base58Check (used by tests).
#[cfg(test)]
pub fn encode_authority_key(key: &XOnlyPublicKey) -> String {
    let mut bytes = [0u8; 34];
    bytes[0] = 1;
    bytes[2..].copy_from_slice(&key.serialize());
    bs58::encode(bytes).with_check().into_string()
}

fn valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Parse a Stratum V2 pool URL.
pub fn parse_sv2_url(url: &str) -> Result<Sv2Url, Sv2UrlError> {
    let url = url.trim();
    let rest = SV2_SCHEMES
        .iter()
        .find_map(|s| url.strip_prefix(s))
        .ok_or(Sv2UrlError::NotSv2)?;

    let (authority, key_part) = match rest.split_once('/') {
        Some((a, k)) => (a, Some(k)),
        None => (rest, None),
    };
    let authority_key = match key_part {
        None | Some("") => None,
        Some(k) => Some(decode_authority_key(k)?),
    };

    let (host_ok, port_str, host_for_addr) = if let Some(after) = authority.strip_prefix('[') {
        let (v6, port_part) = after.split_once("]:").ok_or(Sv2UrlError::BadPort)?;
        let ok = Ipv6Addr::from_str(v6).is_ok();
        (ok, port_part, format!("[{v6}]"))
    } else {
        let (host, port_part) = authority.rsplit_once(':').ok_or(Sv2UrlError::BadPort)?;
        let ok = Ipv4Addr::from_str(host).is_ok() || valid_hostname(host);
        (ok, port_part, host.to_string())
    };
    if !host_ok {
        return Err(Sv2UrlError::BadHost);
    }
    let port: u16 = port_str.parse().map_err(|_| Sv2UrlError::BadPort)?;
    if port == 0 {
        return Err(Sv2UrlError::BadPort);
    }

    Ok(Sv2Url {
        address: format!("{host_for_addr}:{port}"),
        authority_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> (String, XOnlyPublicKey) {
        let secp = secp256k1::Secp256k1::new();
        let sk = secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap();
        let (xonly, _) = sk.x_only_public_key(&secp);
        (encode_authority_key(&xonly), xonly)
    }

    #[test]
    fn parses_schemes_hosts_and_ipv6() {
        assert!(is_sv2_url("stratum2+tcp://pool.example:3333"));
        assert!(is_sv2_url("sv2://pool.example:3333"));
        assert!(!is_sv2_url("stratum+tcp://pool.example:3333"));

        let u = parse_sv2_url("stratum2+tcp://pool.example.com:3333").unwrap();
        assert_eq!(u.address, "pool.example.com:3333");
        assert!(u.authority_key.is_none());

        let u = parse_sv2_url("sv2://192.0.2.1:4444").unwrap();
        assert_eq!(u.address, "192.0.2.1:4444");

        let u = parse_sv2_url("sv2://[2001:db8::1]:5555").unwrap();
        assert_eq!(u.address, "[2001:db8::1]:5555");
    }

    #[test]
    fn parses_inline_authority_key() {
        let (key, xonly) = sample_key();
        let u = parse_sv2_url(&format!("stratum2+tcp://pool.example:3333/{key}")).unwrap();
        assert_eq!(u.authority_key, Some(AuthorityKey(xonly)));
        let u = parse_sv2_url("stratum2+tcp://pool.example:3333/").unwrap();
        assert!(u.authority_key.is_none());
    }

    #[test]
    fn rejects_malformed_urls() {
        for url in [
            "stratum+tcp://pool.example:3333",
            "sv2://pool.example",
            "sv2://pool.example:0",
            "sv2://pool.example:99999",
            "sv2://:3333",
            "sv2://bad host:3333",
            "sv2://user@pool.example:3333",
            "sv2://[2001:db8::1]3333",
            "sv2://pool.example:3333/notakey",
            "sv2://pool.example:3333/key/extra",
        ] {
            assert!(parse_sv2_url(url).is_err(), "{url} should be rejected");
        }
    }

    #[test]
    fn authority_key_checks_checksum_version_and_length() {
        let (key, _) = sample_key();
        assert!(decode_authority_key(&key).is_ok());

        // Corrupt one character: checksum fails.
        let mut bad: Vec<char> = key.chars().collect();
        bad[5] = if bad[5] == 'a' { 'b' } else { 'a' };
        let bad: String = bad.into_iter().collect();
        assert!(decode_authority_key(&bad).is_err());

        // Wrong version.
        let decoded = bs58::decode(&key).with_check(None).into_vec().unwrap();
        let mut v = decoded.clone();
        v[0] = 2;
        let wrong_version = bs58::encode(v).with_check().into_string();
        assert_eq!(
            decode_authority_key(&wrong_version),
            Err(Sv2UrlError::BadAuthorityKey("unsupported key version"))
        );

        // Wrong length.
        let short = bs58::encode(&decoded[..30]).with_check().into_string();
        assert_eq!(
            decode_authority_key(&short),
            Err(Sv2UrlError::BadAuthorityKey("wrong decoded length"))
        );

        assert!(decode_authority_key("").is_err());
    }
}
