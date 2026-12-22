//! Types for downloading a file from a URL into the media library.
//!
//! Shared by the backend (`POST /api/media/download` and the
//! `MediaDownloadProgress` WebSocket event) and the frontend Media tab.

use serde::{Deserialize, Serialize};

#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// Default largest file a URL download may write: 2 GiB.
pub const DEFAULT_MEDIA_DOWNLOAD_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Longest file name a download is saved under, in bytes.
pub const MEDIA_DOWNLOAD_MAX_FILENAME_BYTES: usize = 200;

/// Redirects followed before a download is refused.
pub const MEDIA_DOWNLOAD_MAX_REDIRECTS: usize = 5;

/// Shortest interval between two progress events for one download, in milliseconds.
pub const MEDIA_DOWNLOAD_PROGRESS_INTERVAL_MS: u64 = 250;

/// Most request headers one download may carry.
pub const MEDIA_DOWNLOAD_MAX_HEADERS: usize = 8;

/// Longest request header name, in bytes.
pub const MEDIA_DOWNLOAD_MAX_HEADER_NAME_BYTES: usize = 128;

/// Longest request header value, in bytes.
pub const MEDIA_DOWNLOAD_MAX_HEADER_VALUE_BYTES: usize = 4096;

/// Header names the HTTP client owns; a request that sets one is refused.
pub const MEDIA_DOWNLOAD_FORBIDDEN_HEADERS: [&str; 4] =
    ["host", "content-length", "transfer-encoding", "connection"];

/// A string that may be a credential. Its `Debug` and `Display` print
/// `<redacted>`, so a `{:?}` of a request that holds one shows no value.
/// On the wire it is a plain string.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value. Only the code that sends it should call this.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// One HTTP request header to send with a download, for example
/// `Authorization`. Lives as long as the request: it is not stored in the job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct MediaDownloadHeader {
    /// Header name. `Host`, `Content-Length`, `Transfer-Encoding` and
    /// `Connection` are refused.
    pub name: String,
    /// Header value. Never logged or returned by the API.
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub value: SecretString,
}

/// Request to download a file from a URL into the media library.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[cfg_attr(feature = "validation", derive(garde::Validate))]
pub struct MediaDownloadRequest {
    /// The http or https URL to fetch.
    #[cfg_attr(feature = "validation", garde(length(min = 1, max = 8192)))]
    pub url: String,
    /// Directory to save into, relative to the media root. Empty means the root.
    #[serde(default)]
    #[cfg_attr(feature = "validation", garde(skip))]
    pub path: String,
    /// File name to save as. When absent, the name comes from the response's
    /// `Content-Disposition` header, then from the URL's last path segment.
    /// At most 200 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "validation", garde(length(min = 1, max = MEDIA_DOWNLOAD_MAX_FILENAME_BYTES)))]
    pub filename: Option<String>,
    /// Replace an existing file of the same name. Without it, an existing file
    /// makes the request fail with 409 Conflict.
    #[serde(default)]
    #[cfg_attr(feature = "validation", garde(skip))]
    pub overwrite: bool,
    /// Headers to send with the request, for a server that gates the file
    /// behind a credential. At most 8. They go to the URL and to a redirect
    /// only when it has the same scheme, host and port; a redirect elsewhere
    /// is followed without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "validation", garde(length(max = MEDIA_DOWNLOAD_MAX_HEADERS)))]
    pub headers: Vec<MediaDownloadHeader>,
}

/// Where a URL download is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MediaDownloadState {
    /// Bytes are arriving.
    Downloading,
    /// The file is complete and in place under its final name.
    Done,
    /// The download stopped with an error; nothing was left behind.
    Failed,
    /// The download was cancelled; nothing was left behind.
    Cancelled,
}

impl MediaDownloadState {
    /// Whether the job has ended (done, failed or cancelled).
    pub fn is_finished(self) -> bool {
        !matches!(self, MediaDownloadState::Downloading)
    }
}

/// One URL download into the media library.
///
/// Carried by `POST /api/media/download`, `GET /api/media/downloads` and the
/// `MediaDownloadProgress` WebSocket event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct MediaDownloadJob {
    /// Job identifier, used to cancel the download.
    pub job_id: String,
    /// The requested URL without user info, query or fragment, for display.
    pub url: String,
    /// Directory the file is saved into, relative to the media root.
    pub directory: String,
    /// File name the download is saved as.
    pub filename: String,
    /// Path of the finished file, relative to the media root.
    pub path: String,
    /// Bytes received so far.
    pub bytes: u64,
    /// Total size, when the server announced one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Current state.
    pub state: MediaDownloadState,
    /// Why the download failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response listing active and recently finished URL downloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct MediaDownloadListResponse {
    /// Downloads, oldest first.
    pub downloads: Vec<MediaDownloadJob>,
    /// Largest file a download may write, in bytes: the effective
    /// `STROM_MEDIA_DOWNLOAD_MAX_BYTES`. A download above it fails with 413.
    #[serde(default)]
    pub download_max_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_of_request_does_not_show_header_value() {
        let request = MediaDownloadRequest {
            url: "https://example.com/a.mp4".into(),
            path: String::new(),
            filename: None,
            overwrite: false,
            headers: vec![MediaDownloadHeader {
                name: "Authorization".into(),
                value: SecretString::new("marker-secret-value"),
            }],
        };
        let shown = format!("{request:?} {:#?}", request.headers[0]);
        assert!(!shown.contains("marker-secret-value"), "{shown}");
        assert!(shown.contains("<redacted>"));
        assert!(shown.contains("Authorization"));
        assert_eq!(request.headers[0].value.to_string(), "<redacted>");
    }

    #[test]
    fn header_value_is_a_plain_string_on_the_wire() {
        let request: MediaDownloadRequest = serde_json::from_str(
            r#"{"url":"https://example.com/a","headers":[{"name":"X-Key","value":"v1"}]}"#,
        )
        .unwrap();
        assert_eq!(request.headers[0].value.expose(), "v1");
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""value":"v1""#));
        let none: MediaDownloadRequest =
            serde_json::from_str(r#"{"url":"https://example.com/a"}"#).unwrap();
        assert!(none.headers.is_empty());
        assert!(!serde_json::to_string(&none).unwrap().contains("headers"));
    }
}
