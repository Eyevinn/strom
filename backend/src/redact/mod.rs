//! Mask the secrets of URLs and properties before they reach a log line.
//!
//! SRT URIs have their rules in [`strom_types::srt_relay::redact_srt_uri`];
//! [`url`] hands them over to it. Every other URL is masked here.
//!
//! [`url`], [`rtmp_url`] and [`origin`] take one URL. [`text`] takes free
//! text, such as a GStreamer error, and hands each URL in it to [`url`].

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
    "signature",
    "hmac",
];

/// Path segments of a URL that a log line may show, compared ignoring case.
/// Any other word may be a key.
const PATH_WORDS: &[&str] = &[
    "cam",
    "channels",
    "hls",
    "index",
    "live",
    "path",
    "realmonitor",
    "resource",
    "segment",
    "stream",
    "streaming",
    "whep",
    "whip",
];

/// Media file extensions a shown path segment may end in.
const PATH_EXTENSIONS: &[&str] = &["m3u8", "m4s", "mp4", "mpd", "ts"];

/// Query parameters shown when their value is a number of up to three digits.
const SHOWN_QUERY_KEYS: &[&str] = &["channel", "subtype"];

/// RTMP application names, shown when one is the whole path. Any other path of
/// one segment may be the stream key.
const RTMP_APPLICATIONS: &[&str] = &["app", "live", "live2"];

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

/// Whether a path segment can be told not to be a key: empty, or a word of
/// [`PATH_WORDS`] and/or a number (`live`, `101`, `stream0`), also as a media
/// file (`segment_001.ts`). A number has up to 4 digits, or up to 10 (a
/// timestamp) behind a word in a file name.
fn is_plain_segment(segment: &str) -> bool {
    if segment.is_empty() {
        return true;
    }
    let file = segment.rsplit_once('.').filter(|(_, extension)| {
        PATH_EXTENSIONS
            .iter()
            .any(|e| extension.eq_ignore_ascii_case(e))
    });
    let stem = file.map_or(segment, |(stem, _)| stem);
    let letters = stem
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(stem.len());
    let (word, number) = stem.split_at(letters);
    let number = match number.strip_prefix(['-', '_']) {
        Some(rest) if !word.is_empty() && !rest.is_empty() => rest,
        _ => number,
    };
    let known = word.is_empty() || PATH_WORDS.iter().any(|w| word.eq_ignore_ascii_case(w));
    let digits = if file.is_some() && !word.is_empty() {
        10
    } else {
        4
    };
    !stem.is_empty()
        && known
        && number.len() <= digits
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// `path` up to its first segment that may be a key, and [`MASK`] for that
/// segment and all behind it.
fn masked_path(path: &str) -> Cow<'_, str> {
    let mut at = 0;
    for segment in path.split('/') {
        if !is_plain_segment(segment) {
            let shown = path.get(..at).unwrap_or_default();
            return Cow::Owned(format!("{shown}{MASK}"));
        }
        at += segment.len() + 1;
    }
    Cow::Borrowed(path)
}

/// Whether `tail` is a query of [`SHOWN_QUERY_KEYS`] with small numbers only.
fn is_plain_query(tail: &str) -> bool {
    tail.strip_prefix('?').is_some_and(|query| {
        query.split('&').all(|param| {
            param.split_once('=').is_some_and(|(key, value)| {
                SHOWN_QUERY_KEYS.contains(&key)
                    && (1..=3).contains(&value.len())
                    && value.bytes().all(|b| b.is_ascii_digit())
            })
        })
    })
}

/// Whether the last `@` of `rest` may be part of a path, so that what stands
/// behind it is not a host: there is a `/` in front of it, and either no plain
/// host (a name with a dot, `localhost`, a bracketed address) behind it, or
/// what stands in front of the first `/` is not `user:password` (no `:`, or a
/// port or another `@` behind the last one). A key in a path may hold `@` and
/// a dot.
fn is_ambiguous_at(rest: &str) -> bool {
    let Some((before, after)) = rest.rsplit_once('@') else {
        return false;
    };
    let host = after.split(['/', '?', '#']).next().unwrap_or_default();
    let plain = host.contains('.') || host.starts_with('[') || host.starts_with("localhost");
    let authority = before.split('/').next().unwrap_or_default();
    let userinfo = authority
        .rsplit_once(':')
        .is_some_and(|(_, p)| !p.contains('@') && !p.bytes().all(|b| b.is_ascii_digit()));
    before.contains('/') && (!plain || !userinfo)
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
/// URLs by [`rtmp_url`]. Of any other URL, userinfo, the fragment and the
/// query are masked ([`is_plain_query`] excepted), and so is the path from the
/// first segment that may be a key ([`is_plain_segment`]); use [`origin`]
/// where no part of the path may show. A local `file:///` URL is kept. Text
/// without a scheme is kept unless it looks like `user:…@…`, holds a
/// `key=value` behind a `?`, or holds a `://`: then all of it is masked.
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
        None => split_userinfo(rest).filter(|_| !is_ambiguous_at(rest)),
    };
    let Some((user, rest)) = split else {
        return format!("{scheme}://{MASK}");
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (location, tail) = rest.split_at(end);
    let (host, path) = location.split_at(location.find('/').map_or(location.len(), |i| i + 1));
    let path = masked_path(path);
    let tail = if is_plain_query(tail) {
        tail
    } else {
        masked_tail(tail)
    };
    format!("{scheme}://{user}{host}{path}{tail}")
}

/// An RTMP URL fit for a log line.
///
/// The stream key is, for most servers, the whole authorisation. Masked are the
/// userinfo, everything behind the application (the first path segment), a
/// path of one segment that is not one of [`RTMP_APPLICATIONS`], and the
/// query. The host and application stay, so that a line still says which
/// output it is about. Text without a scheme is masked whole.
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
                None if RTMP_APPLICATIONS.contains(&path) => format!("/{path}"),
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

/// Free text with the secrets in it masked: a log line, a GStreamer error, a
/// gst-launch string, a `{:?}` dump. Borrowed when there is nothing to mask.
///
/// A word is a run of non-blanks. A word with `://` is a URL behind a plain
/// prefix (`uri=`, `<`, `String("`) and goes through [`url`]. The value of a
/// `name=value` or `name: value` pair with a secret name ([`is_secret_name`])
/// is masked, also with blanks around the `=` as gst-launch allows, and so is
/// `user:…@host` without `//`. A quoted value, and a secret inside an open
/// quote, is masked through the closing quote; where it is not clear that the
/// value ends there, to the end of the text.
///
/// Not covered, because nothing tells them from prose: a secret behind a name
/// that is not secret, an unquoted value with a blank in it, and what [`url`]
/// keeps, such as a key spelled like a path word.
///
/// Never panics: it is called from a GStreamer bus callback, where a panic
/// aborts the process. A bug that panics masks the whole text.
pub fn text(s: &str) -> Cow<'_, str> {
    std::panic::catch_unwind(|| mask_text(s)).unwrap_or_else(|_| Cow::Owned(MASK.to_string()))
}

/// Where the line ends and `@` of a text are. Looked up for many words, so a
/// lookup is a binary search: a scan each time takes quadratic time.
struct Index {
    lines: Vec<usize>,
    at_signs: Vec<usize>,
}

impl Index {
    fn new(s: &str) -> Self {
        Index {
            lines: s.match_indices('\n').map(|(i, _)| i).collect(),
            at_signs: s.match_indices('@').map(|(i, _)| i).collect(),
        }
    }

    fn line_end(&self, at: usize, len: usize) -> usize {
        let next = self.lines.partition_point(|&i| i < at);
        self.lines.get(next).copied().unwrap_or(len)
    }

    /// The last `@` in `from..to`.
    fn last_at_sign(&self, from: usize, to: usize) -> Option<usize> {
        let before = self.at_signs.partition_point(|&i| i < to);
        let last = self.at_signs[..before].last().copied();
        last.filter(|&at| at >= from)
    }
}

/// The quotes open in the text read so far, innermost last, each with the
/// number of backslashes before it.
#[derive(Default)]
struct Quotes {
    open: Vec<(usize, usize)>,
    read: usize,
}

/// How deep a closing quote looks for its opening one.
const QUOTE_DEPTH: usize = 16;

impl Quotes {
    /// The innermost quote open at `to`. A quote opens behind a non-letter,
    /// and the same quote with as many backslashes closes it.
    fn open_at(&mut self, s: &str, to: usize) -> Option<(usize, usize)> {
        let b = s.as_bytes();
        for i in self.read..to.min(b.len()) {
            if !matches!(b[i], b'"' | b'\'' | b'`') {
                continue;
            }
            let escapes = backslashes_before(b, i);
            let matching = can_close(s, i)
                .then(|| {
                    self.open
                        .iter()
                        .rev()
                        .take(QUOTE_DEPTH)
                        .position(|&(o, e)| b[o] == b[i] && e == escapes)
                })
                .flatten();
            match matching {
                Some(k) => self.open.truncate(self.open.len() - 1 - k),
                None => {
                    let after_letter = s
                        .get(..i)
                        .and_then(|before| before.chars().next_back())
                        .is_some_and(char::is_alphanumeric);
                    if !after_letter {
                        self.open.push((i, escapes));
                    }
                }
            }
        }
        self.read = self.read.max(to);
        self.open.last().copied()
    }
}

fn backslashes_before(b: &[u8], at: usize) -> usize {
    b[..at].iter().rev().take_while(|&&c| c == b'\\').count()
}

/// Whether the quote at `i` may close one. A quote that starts a word or a
/// value and has a word behind it opens one: in `the '90s 'passphrase=a b'`
/// the second quote does not close the first.
fn can_close(s: &str, i: usize) -> bool {
    let run = backslashes_before(s.as_bytes(), i);
    let last = s.get(..i - run).and_then(|b| b.chars().next_back());
    let next = s.get(i + 1..).and_then(|a| a.chars().next());
    let starts = last.is_none_or(|c| c.is_whitespace() || "([{=:,;".contains(c));
    let word = next.is_some_and(|c| !c.is_whitespace() && !",;:.!?)]}>\"'`\\".contains(c));
    !(starts && word)
}

/// The next quote like the one at `open` that may close it.
fn partner(s: &str, open: usize, escapes: usize, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    (from..b.len())
        .find(|&i| b[i] == b[open] && backslashes_before(b, i) == escapes && can_close(s, i))
}

/// Whether a quoted value ends at `i`, right behind its closing quote.
fn ends_value(s: &str, i: usize) -> bool {
    let mut chars = s.get(i..).unwrap_or_default().chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_whitespace() => true,
        Some(c) if ",;)]}".contains(c) => chars
            .next()
            .is_none_or(|d| d.is_whitespace() || ",;)]}\"'`\\".contains(d)),
        _ => false,
    }
}

/// The end of a mask that covers `from..end`: a quote that opens in it is
/// covered through its partner. To the end of the text when it has none, or
/// when the value goes on behind it.
fn through_quotes(s: &str, from: usize, mut end: usize) -> usize {
    let b = s.as_bytes();
    let mut i = from;
    while i < end.min(b.len()) {
        if matches!(b[i], b'"' | b'\'' | b'`') {
            match partner(s, i, backslashes_before(b, i), i + 1) {
                Some(close) if ends_value(s, close + 1) => {
                    i = close;
                    end = end.max(close + 1);
                }
                _ => return b.len(),
            }
        }
        i += 1;
    }
    end.min(b.len())
}

/// The end of a mask over `from..end` when the quote at `open` is open there:
/// its closing quote, which stays.
fn through_open_quote(s: &str, (open, escapes): (usize, usize), from: usize) -> usize {
    match partner(s, open, escapes, from) {
        Some(close) if ends_value(s, close + 1) => close - escapes,
        _ => s.len(),
    }
}

/// Whether `before`, what stands in front of a `=` or `:`, ends in a secret
/// name. The name may be quoted (`"passphrase":`) and percent-encoded.
fn ends_in_secret_name(before: &str) -> bool {
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '%');
    let mut name = before;
    if let Some(unquoted) = name.strip_suffix(['"', '\'']) {
        name = unquoted.trim_end_matches('\\');
    }
    let start = name
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_name_char(c))
        .map_or(0, |(j, c)| j + c.len_utf8());
    name.get(start..)
        .is_some_and(|name| is_secret_name(&percent_decoded(name)))
}

/// Where the value of the first secret `name=` or `name:` in `word` starts.
fn secret_value(word: &str) -> Option<usize> {
    word.match_indices(['=', ':'])
        .find_map(|(i, _)| ends_in_secret_name(word.get(..i)?).then_some(i + 1))
}

fn percent_decoded(name: &str) -> Cow<'_, str> {
    if !name.contains('%') {
        return Cow::Borrowed(name);
    }
    let mut parts = name.split('%');
    let mut decoded = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let byte = part.get(..2).and_then(|h| u8::from_str_radix(h, 16).ok());
        match byte {
            Some(byte) => {
                decoded.push(byte as char);
                decoded.push_str(part.get(2..).unwrap_or_default());
            }
            None => decoded.push_str(part),
        }
    }
    Cow::Owned(decoded)
}

/// What to replace: `start..end` of the text with `shown`.
struct Mask {
    start: usize,
    end: usize,
    shown: String,
}

impl Mask {
    fn all(start: usize, end: usize) -> Self {
        Mask {
            start,
            end,
            shown: MASK.to_string(),
        }
    }
}

/// The next word at or behind `from`: where it starts and ends.
fn next_word(s: &str, from: usize) -> Option<(usize, usize)> {
    let rest = s.get(from..)?;
    let start = from + rest.find(|c: char| !c.is_whitespace())?;
    let rest = s.get(start..)?;
    let end = rest
        .find(char::is_whitespace)
        .map_or(s.len(), |i| start + i);
    Some((start, end))
}

/// The mask of a pair's value, which starts at `value` in the word
/// `start..end`. `None` when no value follows.
fn pair_mask(
    s: &str,
    (start, end): (usize, usize),
    value: usize,
    index: &Index,
    quotes: &mut Quotes,
) -> Option<Mask> {
    let mut from = start + value;
    let mut to = end;
    let header = s.get(start..from)?.ends_with(':');
    let is_scheme_word = |w: &str| {
        ["bearer", "basic", "digest"]
            .iter()
            .any(|scheme| w.eq_ignore_ascii_case(scheme))
    };
    if from == end {
        // `passphrase= abc`, `"passphrase": "a b"`, `auth-token: a b`.
        (from, to) = next_word(s, end)?;
        let word = s.get(from..to)?;
        let opens_quote = word.trim_start_matches('\\').starts_with(['"', '\'', '`']);
        // `auth-token: a b`, `Authorization = Bearer abc`.
        if (header && !opens_quote) || is_scheme_word(word) {
            to = index.line_end(from, s.len());
        }
    } else if is_scheme_word(s.get(from..to)?) {
        // `Authorization:Bearer abc`.
        to = index.line_end(from, s.len());
    }
    let quoted = s
        .get(from..)?
        .trim_start_matches('\\')
        .starts_with(['"', '\'', '`']);
    if quoted {
        // The value is the quoted run, not only this word.
        let quote = from + s.get(from..)?.len() - s.get(from..)?.trim_start_matches('\\').len();
        to = through_quotes(s, from, quote + 1);
    } else if let Some(open) = quotes.open_at(s, from) {
        to = through_open_quote(s, open, from);
    } else {
        to = through_quotes(s, from, to);
    }
    (to > from).then(|| Mask::all(from, to))
}

/// The mask for the word `start..end`, if it needs one.
fn word_mask(
    s: &str,
    (start, end): (usize, usize),
    index: &Index,
    quotes: &mut Quotes,
) -> Option<Mask> {
    let word = s.get(start..end)?;
    // `passphrase = abc`, `passphrase =abc`: the name is in the word before.
    // Looking back reads only the blanks and that name.
    if word.starts_with('=')
        && s.get(..start)
            .is_some_and(|before| ends_in_secret_name(before.trim_end()))
    {
        return pair_mask(s, (start, end), 1, index, quotes);
    }
    let sep = word.find("://");
    let scheme_start = sep.map(|sep| {
        word.get(..sep)
            .unwrap_or_default()
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |(i, c)| i + c.len_utf8())
    });
    let names = word.get(..scheme_start.unwrap_or(word.len()))?;
    if let Some(value) = secret_value(names) {
        return pair_mask(s, (start, end), value, index, quotes);
    }
    let (Some(sep), Some(scheme_start)) = (sep, scheme_start) else {
        // `user:pass@host`, a URL without `//`.
        let credentials = word
            .rfind('@')
            .is_some_and(|at| word.get(..at).is_some_and(|b| b.contains(':')));
        return credentials.then(|| Mask::all(start, through_quotes(s, start, end)));
    };
    let prefix = word.get(..scheme_start)?;
    let plain_prefix = prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_.-=:,([{<\"'`\\".contains(c));
    let has_scheme = word
        .get(scheme_start..sep)?
        .starts_with(|c: char| c.is_ascii_alphabetic());
    if !plain_prefix || !has_scheme {
        return Some(Mask::all(start, through_quotes(s, start, end)));
    }

    let url_at = start + scheme_start;
    // Punctuation behind a URL is not part of it.
    let rest = word.get(scheme_start..)?;
    let bracket = rest.contains('[');
    let core =
        rest.trim_end_matches(|c: char| ":,;.!?)}>\"'`\\".contains(c) || (c == ']' && !bracket));
    let trailing = rest.get(core.len()..)?;
    let core_end = url_at + core.len();
    // A URL inside a URL: as in a property value, nothing is shown.
    let nested = core.matches("://").count() > 1 && !core.contains(['"', '\'', '`']);
    let shown = if nested {
        format!("{}://{MASK}", core.get(..sep - scheme_start)?)
    } else {
        url(core)
    };

    // A password with a raw blank runs to the last `@` in its line.
    let authority = core
        .get(sep - scheme_start + 3..)?
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let odd_port = !authority.contains(['@', '['])
        && authority
            .split_once(':')
            .is_some_and(|(_, port)| !port.bytes().all(|b| b.is_ascii_digit()));
    let open = quotes.open_at(s, url_at);
    let line_end = index.line_end(end, s.len());
    if let Some(at) = index
        .last_at_sign(end, line_end)
        .filter(|_| odd_port || open.is_some() && authority.contains(':'))
    {
        let word_end = next_word(s, at).map_or(s.len(), |(_, end)| end);
        let to = through_quotes(s, url_at, word_end);
        return Some(Mask {
            start: url_at,
            end: to,
            shown: format!("{}://{MASK}", core.get(..sep - scheme_start)?),
        });
    }
    if shown == core {
        return None;
    }

    let mut to = core_end;
    if core.contains(['"', '\'', '`']) {
        to = through_quotes(s, url_at, core_end);
    } else if let Some(open) = open {
        // `"srt://h?passphrase=a b"` is masked to the closing quote.
        // `"Open srt://h?passphrase=a&latency=1: refused"` ends in its URL.
        let bounded = !shown.ends_with(MASK) && trailing.starts_with(':');
        if !bounded {
            to = through_open_quote(s, open, core_end).max(core_end);
            // Nothing but punctuation up to the quote: leave it.
            if to <= start + word.len() {
                to = core_end;
            }
        }
    }
    let mut shown = shown;
    if to > start + word.len() && !shown.ends_with(MASK) {
        shown.push_str(MASK);
    }
    Some(Mask {
        start: url_at,
        end: to,
        shown,
    })
}

/// [`text`] without the guard against a panic.
fn mask_text(s: &str) -> Cow<'_, str> {
    let index = Index::new(s);
    let mut quotes = Quotes::default();
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some((start, end)) = next_word(s, at) {
        at = end;
        let Some(mask) = word_mask(s, (start, end), &index, &mut quotes) else {
            continue;
        };
        out.push_str(s.get(copied..mask.start).unwrap_or_default());
        out.push_str(&mask.shown);
        copied = mask.end;
        // Behind a mask that ends inside a word, the rest of that word shows
        // only when nothing in it looks like a secret. It is not masked a part
        // at a time: a long word would be read once for every part.
        while s
            .get(copied..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| !c.is_whitespace())
        {
            let rest = s.get(copied..).unwrap_or_default();
            let word_end = copied + rest.find(char::is_whitespace).unwrap_or(rest.len());
            let word = s.get(copied..word_end).unwrap_or_default();
            if !word.contains("://") && !word.contains('@') && secret_value(word).is_none() {
                break;
            }
            out.push_str(MASK);
            copied = through_quotes(s, copied, word_end);
        }
        let rest = s.get(copied..).unwrap_or_default();
        at = copied + rest.find(char::is_whitespace).unwrap_or(rest.len());
    }
    if copied == 0 && out.is_empty() {
        return Cow::Borrowed(s);
    }
    out.push_str(s.get(copied..).unwrap_or_default());
    if out == s {
        return Cow::Borrowed(s);
    }
    Cow::Owned(out)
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
    // A list, such as a media player's playlist: each entry on its own.
    if let Ok(entries) = serde_json::from_str::<Vec<String>>(text) {
        let shown: Vec<String> = entries
            .iter()
            .map(|entry| masked_string(name, entry).unwrap_or_else(|| entry.clone()))
            .collect();
        return (shown != entries).then(|| serde_json::Value::from(shown).to_string());
    }
    let trimmed = text.trim();
    let schemes = trimmed.matches("://").count();
    let blanks = trimmed.contains(char::is_whitespace);
    let shown = if schemes > 0 && plain_name(name).ends_with("endpoint") {
        if schemes > 1 {
            MASK.to_string()
        } else {
            origin(trimmed)
        }
    } else if split_scheme(trimmed).is_some() && (schemes == 1 || !blanks) {
        // A property that is a URL is one URL, blanks and all.
        if schemes > 1 {
            MASK.to_string()
        } else {
            url(trimmed)
        }
    } else {
        return match self::text(text) {
            Cow::Owned(masked) => Some(masked),
            Cow::Borrowed(_) => None,
        };
    };
    (shown != trimmed).then_some(shown)
}

/// A property value fit for a log line: masked whole when `name` says it is a
/// secret, as a URL when it is one (an `…endpoint` property through
/// [`origin`]), otherwise as [`text`].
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
