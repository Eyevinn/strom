//! Mask the secrets of URLs and properties before they reach a log line.
//!
//! SRT URIs have their rules in [`strom_types::srt_relay::redact_srt_uri`];
//! [`url`] hands them over to it. Every other URL is masked here.
//!
//! These functions take a URL or a property, not free text: a URL inside a
//! longer string masks the whole string.

use std::borrow::Cow;

use strom_types::flow::FlowProperties;
use strom_types::srt_relay::{host_start_before_path_at, redact_srt_uri};
use strom_types::{Flow, PropertyValue};

#[cfg(test)]
pub(crate) mod test_logs;
#[cfg(test)]
mod tests;

/// What a masked part is replaced with.
pub const MASK: &str = "***";

/// Endings of a property name whose value is a secret, compared with the name
/// in lower case without `-`, `_` and other separators.
const SECRET_NAME_ENDINGS: &[&str] = &[
    "passphrase",
    "password",
    "passwd",
    "pwd",
    "pw",
    "token",
    "secret",
    "streamid",
    "streamkey",
    "apikey",
    "credential",
    "credentials",
    "authorization",
    "cookie",
    "cookies",
];

/// `name` in lower case, letters and digits only.
fn plain_name(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether a property name says that its value is a secret.
pub fn is_secret_name(name: &str) -> bool {
    let name = plain_name(name);
    name == "key" || SECRET_NAME_ENDINGS.iter().any(|end| name.ends_with(end))
}

/// `scheme://rest`, if `raw` starts with a scheme.
fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = raw.split_once("://")?;
    let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then_some((scheme, rest))
}

/// Split the userinfo off what follows `scheme://`: what to show for it, and
/// the rest. It runs to the last `@`, so that a password with a raw `/` or
/// `@` is covered. `None` when no part is safe to show.
fn split_userinfo(rest: &str) -> Option<(&'static str, &str)> {
    let Some(at) = rest.rfind('@') else {
        return Some(("", rest));
    };
    let (before, after) = rest.split_at(at);
    // An `@` behind a `?` or `#` is in a query value, or the password holds
    // that character. Either way what follows the `@` may be secret.
    if before.contains(['?', '#']) {
        return None;
    }
    // A `/` before the last `@` and none behind it: more likely a key with an
    // `@` in it than a password with a `/`.
    if before.contains('/') && !after.contains('/') {
        return None;
    }
    Some(("***@", &after[1..]))
}

/// The query or fragment that `tail` starts with, masked.
fn masked_tail(tail: &str) -> &'static str {
    match tail.chars().next() {
        Some('?') => "?***",
        Some(_) => "#***",
        None => "",
    }
}

/// A URL fit for a log line.
///
/// `srt://` and `srt+relay://` URIs are masked by [`redact_srt_uri`], `rtmp*`
/// URLs by [`rtmp_url`]. Of any other URL, userinfo, the whole query and the
/// fragment are masked, and the path is kept: use [`origin`] where the path
/// may be a key. A local `file:///` URL is kept. Text without a scheme is kept
/// unless it looks like `user:…@…`, holds a `key=value` behind a `?`, or holds
/// a `://`: then all of it is masked.
pub fn url(raw: &str) -> String {
    let raw = raw.trim();
    let Some((scheme, rest)) = split_scheme(raw) else {
        let credentials = raw.rfind('@').is_some_and(|at| raw[..at].contains(':'));
        let query = raw.split_once('?').is_some_and(|(_, q)| q.contains('='));
        return if credentials || query || raw.contains("://") {
            MASK.to_string()
        } else {
            raw.to_string()
        };
    };
    let lower = scheme.to_ascii_lowercase();
    if lower == "srt" || lower == "srt+relay" {
        return redact_srt_uri(raw);
    }
    if lower.starts_with("rtmp") {
        return rtmp_url(raw);
    }
    // `?`, `#` and `@` are file name characters here.
    if lower == "file" && rest.starts_with('/') {
        return raw.to_string();
    }
    // An `@` in the path behind a plain host is part of the path: userinfo is
    // then only what the authority holds. Not for RTMP, whose path is a key.
    let split = match host_start_before_path_at(rest) {
        Some(0) => Some(("", rest)),
        Some(host) => Some(("***@", &rest[host..])),
        None => split_userinfo(rest),
    };
    let Some((user, rest)) = split else {
        return format!("{scheme}://{MASK}");
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (location, tail) = rest.split_at(end);
    format!("{scheme}://{user}{location}{}", masked_tail(tail))
}

/// An RTMP URL fit for a log line.
///
/// The stream key is, for most servers, the whole authorisation. Masked are the
/// userinfo, everything behind the application (the first path segment), a
/// path of one segment, and the query. The host and application stay, so that
/// a line still says which output it is about. Text without a scheme is masked
/// whole.
pub fn rtmp_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Some((scheme, rest)) = split_scheme(raw) else {
        return MASK.to_string();
    };
    let Some((user, rest)) = split_userinfo(rest) else {
        return format!("{scheme}://{MASK}");
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (location, tail) = rest.split_at(end);
    let location = location.trim_end_matches('/');
    let (host, path) = match location.split_once('/') {
        Some((host, path)) => {
            let path = match path.split_once('/') {
                Some((app, _key)) => format!("/{app}/{MASK}"),
                None => format!("/{MASK}"),
            };
            (host, path)
        }
        None => (location, String::new()),
    };
    format!("{scheme}://{user}{host}{path}{}", masked_tail(tail))
}

/// Only where a URL goes: `scheme://host[:port]`, the rest masked.
///
/// For WHIP and WHEP endpoints, whose path may be the whole credential.
pub fn origin(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Some((scheme, rest)) = split_scheme(raw) else {
        return MASK.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    // The authority ended early: a password with a raw `/`, `?` or `#`.
    if tail.contains('@') {
        return format!("{scheme}://{MASK}");
    }
    let (user, host) = match authority.rsplit_once('@') {
        Some((_, host)) => ("***@", host),
        None => ("", authority),
    };
    let tail = if tail.is_empty() || tail == "/" {
        tail
    } else {
        "/***"
    };
    format!("{scheme}://{user}{host}{tail}")
}

/// `text`, the value of the property `name`, masked. `None` if there is
/// nothing to mask.
fn masked_string(name: &str, text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    if is_secret_name(name) {
        return Some(MASK.to_string());
    }
    if !text.contains("://") {
        return None;
    }
    // A list, such as a media player's playlist: each entry on its own.
    if let Ok(entries) = serde_json::from_str::<Vec<String>>(text) {
        let shown: Vec<String> = entries
            .iter()
            .map(|entry| masked_string(name, entry).unwrap_or_else(|| entry.clone()))
            .collect();
        return (shown != entries).then(|| serde_json::Value::from(shown).to_string());
    }
    let trimmed = text.trim();
    let shown = if trimmed.matches("://").count() > 1 {
        MASK.to_string()
    } else if plain_name(name).ends_with("endpoint") {
        origin(trimmed)
    } else {
        url(trimmed)
    };
    (shown != trimmed).then_some(shown)
}

/// A property value fit for a log line: masked whole when `name` says it is a
/// secret, as a URL when it is one (an `…endpoint` property through
/// [`origin`]), otherwise as it is.
pub fn value<'a>(name: &str, value: &'a PropertyValue) -> Cow<'a, PropertyValue> {
    let masked = match value {
        PropertyValue::String(text) => masked_string(name, text),
        _ => is_secret_name(name).then(|| MASK.to_string()),
    };
    match masked {
        Some(masked) => Cow::Owned(PropertyValue::String(masked)),
        None => Cow::Borrowed(value),
    }
}

fn mask_properties<'a>(properties: impl IntoIterator<Item = (&'a String, &'a mut PropertyValue)>) {
    for (name, property) in properties {
        let masked = match value(name, property) {
            Cow::Owned(masked) => Some(masked),
            Cow::Borrowed(_) => None,
        };
        if let Some(masked) = masked {
            *property = masked;
        }
    }
}

/// Flow properties fit for a log line.
pub fn flow_properties(properties: &FlowProperties) -> FlowProperties {
    let mut properties = properties.clone();
    if let Some(description) = &mut properties.description {
        if let Some(masked) = masked_string("description", description) {
            *description = masked;
        }
    }
    properties
}

/// A copy of a flow fit for a log line: every element, pad and block property
/// through [`value`].
pub fn flow(flow: &Flow) -> Flow {
    let mut flow = flow.clone();
    for element in &mut flow.elements {
        mask_properties(&mut element.properties);
        for pad in element.pad_properties.values_mut() {
            mask_properties(pad);
        }
    }
    for block in &mut flow.blocks {
        mask_properties(&mut block.properties);
    }
    flow.properties = flow_properties(&flow.properties);
    flow
}
