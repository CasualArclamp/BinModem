//! Domains this end refuses to fetch.
//!
//! A browser asks for much that nobody asked it for: telemetry, updates,
//! safe-browsing lists, suggestions. On a modem link each of those requests
//! costs a connection and seconds of line time, and many of them cannot be
//! switched off in the browser. The dialling end's proxy sees every request
//! before the link does, so it refuses the blocked ones there.
//!
//! The list is one for the process, since the process has one proxy and the
//! person changes the list from the window while a call is up.

use std::sync::RwLock;

static BLOCKED: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// What a browser gets for a blocked request. 403 and not a closed socket:
/// a browser tries a closed connection again.
pub(crate) const REFUSAL: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// A domain as the list keeps it: lower case, with no scheme, path, port or
/// dots at the ends. `None` if nothing is left.
pub fn tidy(domain: &str) -> Option<String> {
    let host = host_of(domain.trim()).trim_matches('.').to_ascii_lowercase();
    (!host.is_empty() && !host.contains(char::is_whitespace)).then_some(host)
}

/// The host in what a request asked for (see `http::asked_for`), or in an
/// address a person typed.
pub fn host_of(asked: &str) -> &str {
    let rest = asked.split_once("://").map_or(asked, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    // An IPv6 literal has colons of its own, inside brackets.
    match authority.strip_prefix('[').and_then(|a| a.split_once(']')) {
        Some((v6, _)) => v6,
        None => authority.split(':').next().unwrap_or(authority),
    }
}

/// Replace the list.
pub fn set(domains: &[String]) {
    let mut list: Vec<String> = domains.iter().filter_map(|d| tidy(d)).collect();
    list.sort();
    list.dedup();
    if let Ok(mut blocked) = BLOCKED.write() {
        *blocked = list;
    }
}

/// The list as it stands.
pub fn list() -> Vec<String> {
    BLOCKED.read().map(|b| b.clone()).unwrap_or_default()
}

pub fn any() -> bool {
    BLOCKED.read().is_ok_and(|b| !b.is_empty())
}

/// Whether a request for this host is refused: the host is on the list, or
/// is inside a domain on the list.
pub fn refuses(host: &str) -> bool {
    let Some(host) = tidy(host) else { return false };
    BLOCKED.read().is_ok_and(|blocked| covers(&blocked, &host))
}

fn covers(blocked: &[String], host: &str) -> bool {
    blocked.iter().any(|domain| host == domain || host.strip_suffix(domain.as_str()).is_some_and(|front| front.ends_with('.')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_is_found_in_what_was_asked() {
        assert_eq!(host_of("example.invalid:443"), "example.invalid");
        assert_eq!(host_of("example.invalid/a/b?c=d"), "example.invalid");
        assert_eq!(host_of("https://user@Example.invalid:8443/x"), "Example.invalid");
        assert_eq!(host_of("[2001:db8::1]:443"), "2001:db8::1");
        assert_eq!(tidy("  HTTP://Ads.Example.invalid./x "), Some("ads.example.invalid".to_owned()));
        assert_eq!(tidy(" "), None);
    }

    #[test]
    fn a_domain_covers_itself_and_what_is_inside_it() {
        let blocked = vec!["example.invalid".to_owned()];
        assert!(covers(&blocked, "example.invalid"));
        assert!(covers(&blocked, "ads.example.invalid"));
        assert!(!covers(&blocked, "notexample.invalid"));
        assert!(!covers(&blocked, "example.invalid.other"));
        assert!(!covers(&[], "example.invalid"));
    }
}
