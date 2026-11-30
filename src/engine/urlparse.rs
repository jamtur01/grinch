// Auto-split from the former monolithic engine.rs. Child of `engine`, so
// `use super::*;` pulls in the shared types, std imports, and the sibling
// modules' items that `engine` re-exports via `pub(crate) use`.
use super::*;
use std::ops::Range;

pub(crate) fn normalize_wildcard_url(url: &str) -> Option<String> {
    if !url.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    let host = url_authority(url)?.host;
    if !url[host.clone()].bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut normalized = url.to_string();
    normalized[host].make_ascii_lowercase();
    Some(normalized)
}

/// Return the part after an absolute URI's RFC 3986 scheme.
/// Relative inputs must never become browser command-line switches.
pub(crate) fn url_after_scheme(url: &str) -> Option<&str> {
    split_scheme(url).map(|(_, rest)| rest)
}

fn split_scheme(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once(':')?;
    let (first, tail) = scheme.as_bytes().split_first()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    for byte in tail {
        if !byte.is_ascii_alphanumeric() && !b"+-.".contains(byte) {
            return None;
        }
    }
    Some((scheme, rest))
}

pub(crate) struct UrlAuthority<'a> {
    pub(crate) host: Range<usize>,
    pub(crate) tail: &'a str,
    pub(crate) scheme: &'a str,
}

/// Find the host and the start of the path, query or fragment of an absolute URL.
#[inline]
pub(crate) fn url_authority(url: &str) -> Option<UrlAuthority<'_>> {
    // Opaque URIs can contain nested URLs; only this URI's own scheme
    // can introduce an authority. A later `://` belongs to its payload.
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https:") {
        ("https", rest)
    } else if let Some(rest) = url.strip_prefix("http:") {
        ("http", rest)
    } else {
        split_scheme(url)?
    };
    let rest = if let Some(s) = rest.strip_prefix("//") {
        s
    } else if rest.len() >= 2
        && rest.as_bytes()[..2]
            .iter()
            .all(|b| *b == b'/' || *b == b'\\')
        && is_special_scheme(scheme)
    {
        &rest[2..]
    } else {
        return None;
    };
    let end = match rest.find(['/', '?', '#', '\\']) {
        Some(index) if rest.as_bytes()[index] == b'\\' && !is_special_scheme(scheme) => {
            rest.find(['/', '?', '#']).unwrap_or(rest.len())
        }
        Some(index) => index,
        None => rest.len(),
    };
    let (authority, tail) = rest.split_at(end);
    let host_and_port = authority.rsplit('@').next()?;
    let host_len = if host_and_port.starts_with('[') {
        let closing = host_and_port.find(']')?;
        (closing > 1).then_some(closing + 1)?
    } else {
        host_and_port.rfind(':').unwrap_or(host_and_port.len())
    };
    let start = url.len() - tail.len() - host_and_port.len();
    (host_len != 0).then_some(UrlAuthority {
        host: start..start + host_len,
        tail,
        scheme,
    })
}

pub(crate) fn is_special_scheme(scheme: &str) -> bool {
    ["http", "https", "ftp", "file", "ws", "wss"]
        .iter()
        .any(|candidate| scheme.eq_ignore_ascii_case(candidate))
}

/// Return an ASCII-lowercased hostname, keeping brackets around IPv6 literals.
#[inline]
pub(crate) fn quick_host(url: &str) -> Option<Cow<'_, str>> {
    Some(maybe_lowercase(&url[url_authority(url)?.host]))
}

/// Return `s` borrowed when it has no ASCII uppercase bytes, otherwise
/// allocate a lowercased copy. Most URLs in the wild have already-lowercase
/// hostnames, so this skips the `String` allocation on the common path.
pub(crate) fn maybe_lowercase(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

/// Strip query parameters. Returns Some(rebuilt) when at least one param was
/// removed; None when the URL had no query or no matching params (so the
/// caller can avoid an unnecessary String allocation).
pub(crate) fn strip_params(
    url: &str,
    exact: &HashSet<String>,
    prefixes: &[String],
) -> Option<String> {
    let q = url.find(['?', '#'])?;
    if url.as_bytes()[q] != b'?' {
        return None;
    }
    let base = &url[..q];
    let rest = &url[q + 1..];
    let (qs, frag) = if let Some(h) = rest.find('#') {
        (&rest[..h], &rest[h..])
    } else {
        (rest, "")
    };

    // First pass: scan kv pairs, track total + kept-byte count. We bail
    // before allocating if nothing matches — the common case for URLs
    // with a query but no tracking params. When we do allocate, the
    // exact byte count gives `String::with_capacity` no slack.
    let mut total = 0usize;
    let mut stripped = 0usize;
    let mut kept_bytes = 0usize;
    for kv in qs.split('&') {
        if kv.is_empty() {
            continue;
        }
        total += 1;
        let key = kv.split_once('=').map(|(k, _)| k).unwrap_or(kv);
        if exact.contains(key) || prefixes.iter().any(|p| key.starts_with(p)) {
            stripped += 1;
            continue;
        }
        // +1 for the '&' separator we'll prepend before all but the first
        // kept pair. Tracked here so we don't recompute on the write pass.
        kept_bytes += kv.len() + 1;
    }
    if stripped == 0 {
        return None;
    }
    let kept = total - stripped;

    // `kept_bytes` over-counts by exactly one — it adds a separator for
    // every kept pair, but we only emit N-1 separators. The leading '?'
    // we still need to write (when `kept > 0`) cancels that out, so the
    // total we'll write is `base.len() + kept_bytes + frag.len()` minus
    // one byte when no params survive.
    let cap = base.len() + frag.len() + kept_bytes.saturating_sub((kept == 0) as usize);
    let mut out = String::with_capacity(cap);
    out.push_str(base);
    if kept > 0 {
        out.push('?');
        let mut first = true;
        for kv in qs.split('&') {
            if kv.is_empty() {
                continue;
            }
            let key = kv.split_once('=').map(|(k, _)| k).unwrap_or(kv);
            if exact.contains(key) || prefixes.iter().any(|p| key.starts_with(p)) {
                continue;
            }
            if !first {
                out.push('&');
            }
            out.push_str(kv);
            first = false;
        }
    }
    out.push_str(frag);
    Some(out)
}
