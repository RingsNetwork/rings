//! `turn://` / `turns://` URL parsing and `?kem=<Secp256k1MlKem768PublicKey>` formatting (#1403).

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::HYBRID_KEM_PUBLIC_KEY_BYTES;
use rings_core::error::Error;
use rings_core::error::Result;

use super::TurnCredentials;

/// Encode a [`Secp256k1MlKem768PublicKey`] (`1,217` bytes) as a Base58Check string for `turn://`
/// `?kem=` URL parameters and CLI output.
pub fn encode_turn_kem_pubkey(server_kem_pubkey: &Secp256k1MlKem768PublicKey) -> Result<String> {
    base58_monero::encode_check(&server_kem_pubkey.to_bytes()).map_err(|_| Error::Encode)
}

/// Decode a [`Secp256k1MlKem768PublicKey`] from Base58Check or hex (`0x`-prefixed or bare).
pub fn decode_turn_kem_pubkey(encoded: &str) -> Result<Secp256k1MlKem768PublicKey> {
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return Err(Error::Crypto(
            rings_core::crypto::error::CryptoError::PublicKeyBadFormat,
        ));
    }
    let hex_candidate = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"));
    let raw = if let Some(hex_body) = hex_candidate {
        hex::decode(hex_body).map_err(|_| {
            Error::Crypto(rings_core::crypto::error::CryptoError::PublicKeyBadFormat)
        })?
    } else if trimmed.len() == HYBRID_KEM_PUBLIC_KEY_BYTES * 2
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        hex::decode(trimmed).map_err(|_| {
            Error::Crypto(rings_core::crypto::error::CryptoError::PublicKeyBadFormat)
        })?
    } else {
        base58_monero::decode_check(trimmed).map_err(|_| {
            Error::Crypto(rings_core::crypto::error::CryptoError::PublicKeyBadFormat)
        })?
    };
    Ok(Secp256k1MlKem768PublicKey::from_bytes(&raw)?)
}

/// Attach `?kem=<base58check(server_kem_pubkey)>` (or `&kem=...`) to a `turn://`, `turns://`,
/// `turn:`, or `turns:` URL.
pub fn format_turn_server_url(
    raw_url: &str,
    server_kem_pubkey: &Secp256k1MlKem768PublicKey,
) -> Result<String> {
    let kem_b58 = encode_turn_kem_pubkey(server_kem_pubkey)?;
    let trimmed = raw_url.trim();
    if trimmed.contains('?') {
        Ok(format!("{trimmed}&kem={kem_b58}"))
    } else {
        Ok(format!("{trimmed}?kem={kem_b58}"))
    }
}

/// Split a `turn://`, `turns://`, RFC 7065 `turn:`, or `turns:` URI into `(scheme, rest)` (with
/// any leading `//` stripped from `rest`), matching `rings_transport::ice_server::IceServer`'s
/// scheme normalization so validation and credential injection cover the exact same URI space.
pub(super) fn split_turn_scheme_and_rest(raw_url: &str) -> Option<(&str, &str)> {
    let trimmed = raw_url.trim();
    let (scheme, after_colon) = trimmed.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("turn") && !scheme.eq_ignore_ascii_case("turns") {
        return None;
    }
    if let Some(rest) = after_colon.strip_prefix("//") {
        return (!rest.is_empty()).then_some((scheme, rest));
    }
    if !after_colon.is_empty() && !after_colon.starts_with('/') {
        return Some((scheme, after_colon));
    }
    None
}

/// Return `true` if `raw_url` uses a `turn` or `turns` URI scheme and includes query parameter
/// `param_name` (whether valid, empty, or malformed).
fn has_turn_query_param_named(raw_url: &str, param_name: &str) -> bool {
    let trimmed = raw_url.trim();
    let Some((scheme, after_colon)) = trimmed.split_once(':') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("turn") && !scheme.eq_ignore_ascii_case("turns") {
        return false;
    }
    let Some((_, query_and_frag)) = after_colon.split_once('?') else {
        return false;
    };
    let query = query_and_frag
        .split_once('#')
        .map_or(query_and_frag, |(q, _)| q);
    query.split('&').any(|pair| {
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        key.eq_ignore_ascii_case(param_name)
    })
}

/// Return `true` if `raw_url` uses a `turn` or `turns` URI scheme and includes a `kem` query
/// parameter (whether valid, empty, or malformed).
pub fn has_turn_kem_query_param(raw_url: &str) -> bool {
    has_turn_query_param_named(raw_url, "kem")
}

/// Return `true` if `raw_url` uses a `turn` or `turns` URI scheme and carries a removed classical
/// `pubkey` query parameter so callers can fail closed with a clear diagnostic.
pub fn has_legacy_turn_pubkey_query_param(raw_url: &str) -> bool {
    has_turn_query_param_named(raw_url, "pubkey")
}

/// Extract a TURN server's [`Secp256k1MlKem768PublicKey`] from a `turn://`, `turns://`, `turn:`,
/// or `turns:` URL's `?kem=<base58check_or_hex>` query parameter (or `turn://<kem>@host:port`
/// userinfo).
pub fn extract_turn_server_kem_pubkey(raw_url: &str) -> Option<Secp256k1MlKem768PublicKey> {
    let (_scheme, rest) = split_turn_scheme_and_rest(raw_url)?;

    if let Some((_, query_and_frag)) = rest.split_once('?') {
        let query = query_and_frag
            .split_once('#')
            .map_or(query_and_frag, |(q, _)| q);
        let mut found: Option<Secp256k1MlKem768PublicKey> = None;
        for pair in query.split('&') {
            let (key, value_opt) = match pair.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (pair, None),
            };
            if key.eq_ignore_ascii_case("kem") {
                let raw_val = value_opt.filter(|v| !v.is_empty())?;
                let pk = decode_turn_kem_pubkey(raw_val).ok()?;
                if found.replace(pk).is_some() {
                    return None;
                }
            }
        }
        if let Some(pk) = found {
            return Some(pk);
        }
    }

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end)?;
    let (userinfo, _host_port) = authority.rsplit_once('@')?;
    if !userinfo.contains(':') && !userinfo.is_empty() {
        return decode_turn_kem_pubkey(userinfo).ok();
    }
    None
}

/// Remove any `kem=...` query parameter from a URL suffix while preserving other parameters and fragments.
fn strip_kem_query_param(suffix: &str) -> String {
    let Some((before_q, after_q)) = suffix.split_once('?') else {
        return suffix.to_string();
    };
    let (query, frag) = match after_q.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (after_q, None),
    };
    let remaining_params: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            !pair.is_empty()
                && pair
                    .split_once('=')
                    .is_none_or(|(k, _)| !k.eq_ignore_ascii_case("kem"))
        })
        .collect();
    let mut out = before_q.to_string();
    if !remaining_params.is_empty() {
        out.push('?');
        out.push_str(&remaining_params.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Inject `creds` into a `turn` / `turns` URI unless explicit `username:password@` credentials are
/// already present.
pub(super) fn apply_credentials_to_ice_server_url(
    creds: &TurnCredentials,
    raw_url: &str,
) -> String {
    let trimmed = raw_url.trim();
    let Some((scheme, rest)) = split_turn_scheme_and_rest(trimmed) else {
        return trimmed.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end).unwrap_or(rest);
    let raw_suffix = rest.get(authority_end..).unwrap_or("");
    let clean_suffix = strip_kem_query_param(raw_suffix);
    if let Some((userinfo, host_port)) = authority.rsplit_once('@') {
        let has_explicit_user_pass = userinfo
            .split_once(':')
            .is_some_and(|(u, p)| !u.is_empty() && !p.is_empty());
        if has_explicit_user_pass {
            return trimmed.to_string();
        }
        if !userinfo.trim_matches(':').is_empty() && decode_turn_kem_pubkey(userinfo).is_err() {
            return trimmed.to_string();
        }
        if host_port.is_empty() {
            return trimmed.to_string();
        }
        return format!(
            "{scheme}://{}:{}@{host_port}{clean_suffix}",
            creds.username, creds.credential
        );
    }
    if authority.is_empty() {
        return trimmed.to_string();
    }
    format!(
        "{scheme}://{}:{}@{authority}{clean_suffix}",
        creds.username, creds.credential
    )
}
