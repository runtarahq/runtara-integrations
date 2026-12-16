// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Google Drive HTTP request builder and response decoding.
//!
//! Requests go through the google_oauth connection's base URL
//! (`www.googleapis.com`): the Drive API at `/drive/v3`, uploads at
//! `/upload/drive/v3`.
//!
//! Drive answers only a file's id, name and type unless asked for more with
//! `fields`; [`Protocol::initial_query`] asks, per kind of request, for what a
//! workflow uses (size, dates, owners, parents, links), and for
//! `supportsAllDrives`, without which files in shared drives are not found.
//!
//! Google answers errors as `{"error": {"code", "message", "status",
//! "errors": [{"reason"}], "details": [{"reason"}]}}`. Sent again after an
//! unknown outcome: reads and changes of a file's fields (the same change
//! twice gives the same file). Never: an upload or a copy (a second file), a
//! share (a second notification), a deletion.

pub use runtara_agent_kit::{
    AgentError, Body, ParamValue, Protocol, RawConnection,
    default_retry_after_ms as retry_after_ms, encode_path, header, is_json, nullable,
    require_connection,
};
use runtara_agent_kit::{
    ProxyErrorHints, decode_proxy_error, default_decode_error, format_http_message,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub const PREFIX: &str = "GOOGLE_DRIVE";

/// A file's fields every capability answers with.
pub const FILE_FIELDS: &str = "id,name,mimeType,description,parents,size,md5Checksum,fileExtension,createdTime,modifiedTime,webViewLink,webContentLink,iconLink,owners(displayName,emailAddress),lastModifyingUser(displayName,emailAddress),shared,starred,trashed,driveId,exportLinks,shortcutDetails";

const PERMISSION_FIELDS: &str = "id,type,role,emailAddress,domain,displayName,expirationTime,allowFileDiscovery,deleted,pendingOwner";

const PROXY_HINTS: ProxyErrorHints = ProxyErrorHints {
    ignore_if_keys: &[],
    auth_permanent: "Google rejected the connection's authorization — authorize the connection again (an app left in Testing on Google's consent screen has its authorization expire after 7 days)",
    auth_transient: "No access token could be obtained, so nothing was sent to Google",
};

pub struct Drive;
pub type Request = runtara_agent_kit::Request<Drive>;

/// A request to the Drive API.
pub fn drive(method: &'static str, path: impl Into<String>) -> Request {
    Request::new(method, path.into())
}

/// The path below `/drive/v3/files/` (or `/upload/drive/v3/files/`), split at
/// its slashes: `[id]`, `[id, "copy"]`, `[id, "permissions", pid]`.
fn file_path(path: &str) -> Option<Vec<&str>> {
    let rest = path
        .strip_prefix("/drive/v3/files")
        .or_else(|| path.strip_prefix("/upload/drive/v3/files"))?;
    Some(rest.split('/').filter(|part| !part.is_empty()).collect())
}

/// The `fields` (and shared-drive support) a request to `path` asks for.
pub fn default_query(method: &str, path: &str) -> Vec<(String, String)> {
    let all_drives = ("supportsAllDrives".to_string(), "true".to_string());
    let fields = |value: &str| ("fields".to_string(), value.to_string());
    if path == "/drive/v3/about" {
        return vec![fields("user,storageQuota,maxUploadSize")];
    }
    let Some(parts) = file_path(path) else {
        return Vec::new();
    };
    match (method, parts.as_slice()) {
        ("GET", []) => vec![
            fields(&format!(
                "nextPageToken,incompleteSearch,files({FILE_FIELDS})"
            )),
            all_drives,
        ],
        ("POST", []) | ("GET" | "PATCH", [_]) | ("POST", [_, "copy"]) => {
            vec![fields(FILE_FIELDS), all_drives]
        }
        ("GET", [_, "permissions"]) => vec![
            fields(&format!("nextPageToken,permissions({PERMISSION_FIELDS})")),
            all_drives,
        ],
        ("GET" | "POST" | "PATCH", [_, "permissions", ..]) => {
            vec![fields(PERMISSION_FIELDS), all_drives]
        }
        ("DELETE", _) => vec![all_drives],
        _ => Vec::new(),
    }
}

/// Whether sending `method` to `path` again gives the same result.
pub fn is_repeatable(method: &str, path: &str) -> bool {
    if method.eq_ignore_ascii_case("GET") {
        return true;
    }
    // Changing a file's or a permission's fields, not its content.
    method.eq_ignore_ascii_case("PATCH") && path.starts_with("/drive/v3/")
}

/// What Google's error body says.
#[derive(Debug, Default, PartialEq)]
pub struct GoogleError {
    pub message: Option<String>,
    pub status: Option<String>,
    /// `errors[].reason` and `details[].reason`.
    pub reasons: Vec<String>,
}

pub fn parse_google_error(body: &[u8]) -> Option<GoogleError> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    let error = parsed.get("error")?.as_object()?;
    let text = |key: &str| error.get(key).and_then(Value::as_str).map(str::to_string);
    let mut reasons = Vec::new();
    for list in ["errors", "details"] {
        for item in error
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(reason) = item.get("reason").and_then(Value::as_str) {
                reasons.push(reason.to_string());
            }
        }
    }
    Some(GoogleError {
        message: text("message"),
        status: text("status"),
        reasons,
    })
}

impl Protocol for Drive {
    const EXPLODE_QUERY_LISTS: bool = true;
    const RESPONSE_TOO_LARGE_HINT: Option<&'static str> =
        Some("Ask for fewer files (`pageSize`), or read a large file with its `webContentLink`");

    fn outcome_unknown_hint() -> &'static str {
        "It may have been carried out (a file uploaded or copied, shared, or deleted); check Drive before sending it again"
    }

    fn initial_query(method: &str, path: &str) -> Vec<(String, String)> {
        default_query(method, path)
    }

    fn can_resend(
        method: &str,
        path: &str,
        _headers: &[(String, String)],
        _graphql: Option<runtara_agent_kit::Graphql>,
    ) -> bool {
        is_repeatable(method, path)
    }

    fn write_record_id(body: &[u8]) -> Option<(&'static str, String)> {
        let parsed: Value = serde_json::from_slice(body).ok()?;
        let id = parsed.get("id")?.as_str()?;
        Some(("id", id.to_string()))
    }

    fn format_error_body(_status: u16, body: &[u8]) -> String {
        match parse_google_error(body).and_then(|e| e.message) {
            Some(message) => message,
            None => runtara_agent_kit::truncate_body(body),
        }
    }

    fn decode_error(
        response: &runtara_http::HttpResponse,
        method: &str,
        path: &str,
        prefix: &str,
        resendable: bool,
    ) -> AgentError {
        if let Some(err) =
            decode_proxy_error::<Self>(response, path, prefix, resendable, &PROXY_HINTS)
        {
            return err;
        }
        let status = response.status;
        let google = parse_google_error(&response.body).unwrap_or_default();
        let has = |reason: &str| google.reasons.iter().any(|r| r == reason);
        // Google's message ends in a period; a hint after it adds its own.
        let message = || {
            format_http_message(
                prefix,
                status,
                path,
                Self::format_error_body(status, &response.body).trim_end_matches('.'),
            )
        };
        let permanent = |code: &str, hint: &str| {
            AgentError::permanent(format!("{prefix}_{code}"), format!("{}. {hint}", message()))
        };
        let err = match status {
            403 if has("accessNotConfigured") || has("SERVICE_DISABLED") => permanent(
                "API_DISABLED",
                "Enable the Google Drive API in the Google Cloud project of the connection's OAuth client (APIs & Services → Library)",
            ),
            403 | 429
                if has("rateLimitExceeded")
                    || has("userRateLimitExceeded")
                    || has("RATE_LIMIT_EXCEEDED")
                    || status == 429 =>
            {
                AgentError::transient(format!("{prefix}_RATE_LIMITED"), message())
                    .with_retry_after_ms(retry_after_ms(&response.headers))
            }
            403 if has("storageQuotaExceeded") || has("teamDriveFileLimitExceeded") => permanent(
                "STORAGE_FULL",
                "The Drive (or shared drive) is out of storage",
            ),
            403 if has("fileNotDownloadable") => permanent(
                "NOT_DOWNLOADABLE",
                "A Google Docs, Sheets or Slides file has no bytes to download: use `export-file` to get it as PDF, DOCX, XLSX, CSV or another format",
            ),
            403 if has("exportSizeLimitExceeded") => permanent(
                "EXPORT_TOO_LARGE",
                "Google exports files of up to 10 MB: download its `exportLinks` from the browser instead",
            ),
            403 if has("ACCESS_TOKEN_SCOPE_INSUFFICIENT") || has("insufficientPermissions") => {
                permanent(
                    "FORBIDDEN",
                    "The connection's scopes do not allow this — add https://www.googleapis.com/auth/drive to the connection's Scopes and authorize it again",
                )
            }
            403 => permanent(
                "FORBIDDEN",
                "The connected account may not do this with this file (ask its owner for access)",
            ),
            404 => permanent(
                "NOT_FOUND",
                "No file with this ID, or the connected account cannot see it",
            ),
            _ => {
                return with_status(
                    default_decode_error::<Self>(response, method, path, prefix, resendable),
                    &google,
                );
            }
        };
        with_status(
            err.with_attr("status_code", status.to_string())
                .with_attr("path", path),
            &google,
        )
    }
}

fn with_status(err: AgentError, google: &GoogleError) -> AgentError {
    match &google.status {
        Some(status) => err.with_attr("google_status", status.clone()),
        None => err,
    }
}

pub fn network_error(method: &str, path: &str, prefix: &str, cause: &str) -> AgentError {
    runtara_agent_kit::network_error::<Drive>(
        method,
        path,
        prefix,
        cause,
        is_repeatable(method, path),
    )
}

pub fn decode<T: DeserializeOwned>(
    response: &runtara_http::HttpResponse,
    method: &str,
    path: &str,
    prefix: &str,
) -> Result<T, AgentError> {
    Drive::decode(response, method, path, prefix, is_repeatable(method, path))
}
