//! Policy layer: decides whether a query is blocked, allowed, or whether the list is
//! unavailable.
//!
//! This layer is kept separate from resolution. What breaks if you change it: policy decisions must not leak into the resolution path,
//! or a change to resolution silently changes what gets blocked.

use std::path::Path;
use std::sync::{Arc, RwLock};

pub mod allowlist;
pub mod attached;
pub mod blocklist;
pub mod clients;
pub mod lists;
pub mod local_zone;
pub mod ratelimit;
pub mod rebinding;

pub use allowlist::Allowlist;
pub use attached::AttachedNetworks;
pub use blocklist::{Blocklist, Verdict, held_entries, held_path};
pub use clients::ServedNetworks;
pub use lists::Lists;
pub use ratelimit::{Admit, RateLimit};
pub use rebinding::{RebindGuard, Rebinding};

/// A value every query reads and a reload swaps whole. Cloning is cheap; clones share it.
///
/// What breaks if you change it: every query takes this lock, so [`Shared::get`] clones the
/// inner `Arc` and releases at once. Handing out the guard instead would let a slow reader
/// hold up a reload and then every query behind it, and returning the value itself would copy
/// a million entries per query.
#[derive(Debug, Default)]
struct Shared<T>(Arc<RwLock<Arc<T>>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Shared<T> {
    fn get(&self) -> Arc<T> {
        match self.0.read() {
            Ok(guard) => Arc::clone(&guard),
            // A poisoned lock means a writer panicked. The value is only ever swapped whole,
            // so the one there is still good.
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    fn replace(&self, value: T) {
        let value = Arc::new(value);
        match self.0.write() {
            Ok(mut guard) => *guard = value,
            Err(poisoned) => *poisoned.into_inner() = value,
        }
    }
}

/// The text of a list file the user keeps with `phylode allow` or `phylode block`. A missing
/// file reads as empty: that is the normal state before the command has ever been used.
pub(crate) fn read_own_list(path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        read => read,
    }
}

/// Whether a lowercase entry can match a query name: at least two labels, each 1–63
/// characters of ASCII letters, digits, `-` or `_`, 253 at most in all. The blocklist, the
/// allowlist and the `allow`/`block` commands all go through this.
///
/// What breaks if you change it: an entry the lists accept but no query can match (a `*.`
/// wildcard, a URL, Unicode instead of `xn--`) is reported as allowed or blocked and silently
/// does nothing.
pub(crate) fn is_list_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || !domain.contains('.') {
        return false;
    }
    domain
        .split('.')
        .all(|label| !label.is_empty() && label.len() <= 63)
        && domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// Every entry of a list file as Phylode reads it: comments and blank lines skipped, the
/// address of a hosts-format line (`0.0.0.0 ads.example.com`) dropped, a trailing dot
/// removed, lowercased, and only names [`is_list_domain`] accepts. The blocklist, the
/// allowlist and the `allow`/`block` commands all read list files through this.
///
/// What breaks if you change it: read one file two ways and an entry one reader sees, the
/// other misses; `phylode block` then says a domain is blocked while the allowlist still
/// holds it.
pub(crate) fn list_domains(text: &str) -> impl Iterator<Item = String> + '_ {
    list_entries(text).filter(|domain| is_list_domain(domain))
}

/// Every domain-like entry in a list file, lowercased, without a trailing dot, before
/// [`is_list_domain`] filters out those that can never match.
pub(crate) fn list_entries(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().flat_map(|line| {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut fields = line.split_whitespace();
        let first = fields.next();
        // In the hosts format the first field is an address and the domains follow; in a
        // plain list the first field is already the domain.
        let candidates: Vec<&str> = match first {
            Some(address) if address.parse::<std::net::IpAddr>().is_ok() => fields.collect(),
            Some(domain) => vec![domain],
            None => Vec::new(),
        };
        candidates
            .into_iter()
            .map(|candidate| candidate.trim_end_matches('.').to_ascii_lowercase())
            .collect::<Vec<_>>()
    })
}

/// Matches if `hit` holds for the name itself or any of its parents (`ads.example.com` tries
/// `ads.example.com`, then `example.com`, then `com`). Lowercases and strips the trailing
/// dot first; an empty name never matches.
///
/// What breaks if you change it: the blocklist, allowlist, Apple hard rules, internal-domain
/// exemptions and local zones all depend on this one function. Narrow it to exact names and
/// every subdomain stops matching.
pub(crate) fn any_suffix(name: &str, hit: impl Fn(&str) -> bool) -> bool {
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() {
        return false;
    }
    // Names from the wire are already lowercase (`dns::Name`), so the common case borrows.
    let name: std::borrow::Cow<'_, str> = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        name.to_ascii_lowercase().into()
    } else {
        name.into()
    };
    let mut rest = name.as_ref();
    loop {
        if hit(rest) {
            return true;
        }
        match rest.split_once('.') {
            Some((_, parent)) if !parent.is_empty() => rest = parent,
            _ => return false,
        }
    }
}
