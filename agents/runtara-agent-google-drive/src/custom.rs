// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Hand-written Google Drive capabilities registered via
//! `custom_capabilities` in `connector.yaml`:
//!
//! - `find-files`: files by name, folder, kind and date, without Drive's
//!   query language.
//! - `create-folder` and `move-file` (from its folders to another).
//! - `upload-file`: base64 content as a new file or a file's new content, in
//!   one multipart request up to 5 MB and a resumable upload above, up to
//!   50 MB; optionally converted to a Google Docs, Sheets or Slides file.
//! - `download-file` and `export-file`: a file's bytes, or a Google file as
//!   PDF, DOCX, XLSX, CSV and the like, base64 (or text).
#![allow(clippy::result_large_err)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtara_agent_macro::{CapabilityInput, CapabilityOutput, capability};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::generated::{File, FileList};
use crate::kit::{self, AgentError, PREFIX, RawConnection};

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Drive takes a multipart upload of up to 5 MB; above, a resumable one.
pub const MULTIPART_LIMIT: usize = 5 * 1024 * 1024;
/// The most `upload-file` sends, below the host's 64 MiB request limit.
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;
pub const DEFAULT_DOWNLOAD_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_DOWNLOAD_BYTES: u64 = 40 * 1024 * 1024;
/// Response headers are charged against the response budget too.
const HEADER_HEADROOM: u64 = 64 * 1024;
const TRANSFER_TIMEOUT_MS: u64 = 120_000;

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError::permanent(format!("{PREFIX}_INVALID_INPUT"), message.into())
}

fn file_id(given: &str) -> Result<String, AgentError> {
    let given = given.trim();
    // A file's address: .../d/<id>/..., or ...?id=<id>, or .../folders/<id>.
    let id = if let Some(at) = given.find("/d/") {
        given[at + 3..]
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default()
    } else if let Some(at) = given.find("/folders/") {
        given[at + 9..]
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default()
    } else if let Some(at) = given.find("id=") {
        given[at + 3..].split(['&', '#']).next().unwrap_or_default()
    } else {
        given
    };
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid(format!("`{given}` is no Drive file ID or address")));
    }
    Ok(id.to_string())
}

/// A value as a Drive query writes it: in single quotes, `'` and `\` escaped.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn is_media_type(value: &str) -> bool {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    matches!(value.split_once('/'), Some((kind, sub)) if token(kind) && token(sub))
}

// ============================================================================
// find-files
// ============================================================================

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Find Files")]
pub struct FindFilesInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(display_name = "Name", description = "Only files named exactly this.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[field(
        display_name = "Name Contains",
        description = "Only files whose name contains this (Drive matches whole words from their start)."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
    #[field(
        display_name = "Folder ID",
        description = "Only files directly in this folder (its ID or address); `root` is My Drive's top."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[field(
        display_name = "Kind",
        description = "Only files of this kind: folder, document, spreadsheet, presentation, form, pdf, image, video, audio, or any (the default)."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[field(
        display_name = "MIME Type",
        description = "Only files of exactly this media type (`text/csv`)."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[field(
        display_name = "Modified After",
        description = "Only files changed after this time (RFC 3339, `2026-12-01T00:00:00Z`)."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_after: Option<String>,
    #[field(
        display_name = "Include Trashed",
        description = "Whether files in the trash are found too.",
        default = "false"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_trashed: Option<bool>,
    #[field(
        display_name = "Order By",
        description = "The order: `modifiedTime desc` (the default), `name`, `createdTime`, `folder,name`…",
        default = r#""modifiedTime desc""#
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
    #[field(
        display_name = "Page Size",
        description = "The most to return, up to 1000.",
        default = "100"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_size: Option<i64>,
    #[field(
        display_name = "Page Token",
        description = "A previous search's `nextPageToken`, to continue it."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_token: Option<String>,
}

/// The MIME type condition of a kind of file.
fn kind_condition(kind: &str) -> Result<Option<String>, AgentError> {
    let google = |name: &str| Some(format!("mimeType = 'application/vnd.google-apps.{name}'"));
    Ok(match kind.trim().to_ascii_lowercase().as_str() {
        "" | "any" => None,
        "folder" => google("folder"),
        "document" | "doc" => google("document"),
        "spreadsheet" | "sheet" => google("spreadsheet"),
        "presentation" | "slides" => google("presentation"),
        "form" => google("form"),
        "pdf" => Some("mimeType = 'application/pdf'".into()),
        "image" => Some("mimeType contains 'image/'".into()),
        "video" => Some("mimeType contains 'video/'".into()),
        "audio" => Some("mimeType contains 'audio/'".into()),
        other => {
            return Err(invalid(format!(
                "`kind` is folder, document, spreadsheet, presentation, form, pdf, image, video, audio or any, not `{other}`"
            )));
        }
    })
}

impl FindFilesInput {
    /// Drive's query for these conditions.
    pub fn query(&self) -> Result<String, AgentError> {
        let mut conditions = Vec::new();
        if !self.include_trashed.unwrap_or(false) {
            conditions.push("trashed = false".to_string());
        }
        let text = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        if let Some(name) = text(&self.name) {
            conditions.push(format!("name = {}", quote(&name)));
        }
        if let Some(name) = text(&self.name_contains) {
            conditions.push(format!("name contains {}", quote(&name)));
        }
        if let Some(folder) = text(&self.folder_id) {
            let folder = if folder == "root" {
                folder
            } else {
                file_id(&folder)?
            };
            conditions.push(format!("{} in parents", quote(&folder)));
        }
        if let Some(kind) = kind_condition(self.kind.as_deref().unwrap_or(""))? {
            conditions.push(kind);
        }
        if let Some(mime) = text(&self.mime_type) {
            conditions.push(format!("mimeType = {}", quote(&mime)));
        }
        if let Some(after) = text(&self.modified_after) {
            if !after.contains('T') || after.contains('\'') {
                return Err(invalid(
                    "`modified_after` is an RFC 3339 time (`2026-12-01T00:00:00Z`)",
                ));
            }
            conditions.push(format!("modifiedTime > {}", quote(&after)));
        }
        Ok(conditions.join(" and "))
    }

    pub fn request(&self) -> Result<kit::Request, AgentError> {
        let size = self.page_size.unwrap_or(100);
        if !(1..=1000).contains(&size) {
            return Err(invalid("`page_size` is 1 to 1000"));
        }
        let q = self.query()?;
        let mut request = kit::drive("GET", "/drive/v3/files")
            .query("pageSize", &size)
            .query(
                "orderBy",
                self.order_by
                    .as_deref()
                    .filter(|o| !o.trim().is_empty())
                    .unwrap_or("modifiedTime desc"),
            )
            .query("corpora", "allDrives")
            .query("includeItemsFromAllDrives", "true");
        if !q.is_empty() {
            request = request.query("q", q.as_str());
        }
        if let Some(token) = self.page_token.as_deref().filter(|t| !t.is_empty()) {
            request = request.query("pageToken", token);
        }
        Ok(request)
    }
}

#[capability(
    module = "google-drive",
    display_name = "Find Files",
    description = "Find files and folders by name, folder, kind (folder, document, spreadsheet, pdf, image…) or date, most recently changed first, in My Drive and shared drives.",
    side_effects = false,
    rate_limited = true
)]
pub async fn find_files(input: FindFilesInput) -> Result<FileList, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    input.request()?.send(connection, PREFIX).await
}

// ============================================================================
// create-folder, move-file
// ============================================================================

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Create Folder")]
pub struct CreateFolderInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(display_name = "Name", description = "The folder's name.")]
    pub name: String,
    #[field(
        display_name = "Parent Folder ID",
        description = "The folder to create it in (its ID or address); My Drive's top when left out."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[field(
        display_name = "Description",
        description = "The folder's description."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl CreateFolderInput {
    pub fn request(&self) -> Result<kit::Request, AgentError> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(invalid("`name` is empty"));
        }
        let mut body = json!({"name": name, "mimeType": FOLDER_MIME});
        if let Some(parent) = self.parent_id.as_deref().filter(|p| !p.trim().is_empty()) {
            body["parents"] = json!([file_id(parent)?]);
        }
        if let Some(description) = &self.description {
            body["description"] = json!(description);
        }
        kit::drive("POST", "/drive/v3/files").json(&body, PREFIX)
    }
}

#[capability(
    module = "google-drive",
    display_name = "Create Folder",
    description = "Create a folder, in My Drive's top or in a folder given.",
    side_effects = true,
    rate_limited = true
)]
pub async fn create_folder(input: CreateFolderInput) -> Result<File, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    input.request()?.send(connection, PREFIX).await
}

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Move File")]
pub struct MoveFileInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(
        display_name = "File ID",
        description = "The file or folder to move (its ID or address)."
    )]
    pub file_id: String,
    #[field(
        display_name = "Folder ID",
        description = "The folder to move it to (its ID or address); `root` is My Drive's top."
    )]
    pub folder_id: String,
}

/// The request moving `file` from `parents` to `folder`.
pub fn move_request(
    file: &str,
    parents: &[String],
    folder: &str,
) -> Result<kit::Request, AgentError> {
    let mut request = kit::drive(
        "PATCH",
        format!("/drive/v3/files/{}", kit::encode_path(file)),
    )
    .query("addParents", folder);
    let leaving: Vec<&str> = parents
        .iter()
        .map(String::as_str)
        .filter(|p| *p != folder)
        .collect();
    if !leaving.is_empty() {
        request = request.query("removeParents", leaving.join(",").as_str());
    }
    request.json(&json!({}), PREFIX)
}

#[capability(
    module = "google-drive",
    display_name = "Move File",
    description = "Move a file or folder into another folder, out of the ones it is in.",
    side_effects = true,
    rate_limited = true
)]
pub async fn move_file(input: MoveFileInput) -> Result<File, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    let file = file_id(&input.file_id)?;
    let folder = match input.folder_id.trim() {
        "root" => "root".to_string(),
        other => file_id(other)?,
    };
    let current: File = kit::drive(
        "GET",
        format!("/drive/v3/files/{}", kit::encode_path(&file)),
    )
    .send(connection, PREFIX)
    .await?;
    move_request(&file, &current.parents.unwrap_or_default(), &folder)?
        .send(connection, PREFIX)
        .await
}

// ============================================================================
// upload-file
// ============================================================================

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Upload File")]
pub struct UploadFileInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(
        display_name = "Name",
        description = "The file's name (`report.pdf`). For a new file it is required; for `file_id`, it renames the file."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[field(
        display_name = "Content",
        description = "The file's bytes, base64-encoded (or text, when `is_base64` is false); up to 50 MB."
    )]
    pub content: String,
    #[field(
        display_name = "Is Base64",
        description = "Whether `content` is base64 (the default) rather than text.",
        default = "true"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_base64: Option<bool>,
    #[field(
        display_name = "MIME Type",
        description = "The content's media type (`application/pdf`); guessed from the name when left out."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[field(
        display_name = "Folder ID",
        description = "The folder to put a new file in (its ID or address); My Drive's top when left out."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[field(
        display_name = "File ID",
        description = "A file whose content this replaces (a new version of it), instead of a new file."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[field(
        display_name = "Convert To",
        description = "Make a new file a Google file from its content: document (from DOCX, TXT, HTML…), spreadsheet (from XLSX, CSV…) or presentation (from PPTX)."
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convert_to: Option<String>,
    #[field(display_name = "Description", description = "The file's description.")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The media type a file name suggests, or `application/octet-stream`.
pub fn guess_mime(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "htm" | "html" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

/// What to upload: the bytes, their type, and the file's metadata.
#[derive(Debug, PartialEq)]
pub struct Upload {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub metadata: Value,
    /// The file whose content is replaced, if any.
    pub file_id: Option<String>,
}

impl UploadFileInput {
    pub fn upload(&self) -> Result<Upload, AgentError> {
        let bytes = if self.is_base64.unwrap_or(true) {
            let cleaned: String = self
                .content
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '=')
                .map(|c| match c {
                    '-' => '+',
                    '_' => '/',
                    c => c,
                })
                .collect();
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(cleaned)
                .map_err(|e| invalid(format!("`content` is not base64: {e}")))?
        } else {
            self.content.as_bytes().to_vec()
        };
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(AgentError::permanent(
                format!("{PREFIX}_UPLOAD_TOO_LARGE"),
                format!(
                    "The file is {} bytes; `upload-file` sends up to {MAX_UPLOAD_BYTES}",
                    bytes.len()
                ),
            ));
        }
        let name = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let target = self
            .file_id
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .map(file_id)
            .transpose()?;
        if target.is_none() && name.is_none() {
            return Err(invalid("A new file needs a `name`"));
        }
        let mime = match self
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(mime) if is_media_type(mime) => mime.to_string(),
            Some(mime) => {
                return Err(invalid(format!(
                    "`{mime}` is no media type (`application/pdf`)"
                )));
            }
            None => guess_mime(name.unwrap_or_default()).to_string(),
        };
        let mut metadata = json!({});
        if let Some(name) = name {
            metadata["name"] = json!(name);
        }
        if let Some(description) = &self.description {
            metadata["description"] = json!(description);
        }
        if target.is_none() {
            if let Some(folder) = self.folder_id.as_deref().filter(|f| !f.trim().is_empty()) {
                let folder = match folder.trim() {
                    "root" => "root".to_string(),
                    other => file_id(other)?,
                };
                metadata["parents"] = json!([folder]);
            }
            if let Some(kind) = self
                .convert_to
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
            {
                let google = match kind.to_ascii_lowercase().as_str() {
                    "document" | "doc" => "application/vnd.google-apps.document",
                    "spreadsheet" | "sheet" => "application/vnd.google-apps.spreadsheet",
                    "presentation" | "slides" => "application/vnd.google-apps.presentation",
                    other => {
                        return Err(invalid(format!(
                            "`convert_to` is document, spreadsheet or presentation, not `{other}`"
                        )));
                    }
                };
                metadata["mimeType"] = json!(google);
            }
        } else if self.convert_to.is_some() || self.folder_id.is_some() {
            return Err(invalid(
                "`convert_to` and `folder_id` are for a new file, not with `file_id`",
            ));
        }
        Ok(Upload {
            bytes,
            mime,
            metadata,
            file_id: target,
        })
    }
}

fn upload_path(file: &Option<String>) -> (&'static str, String) {
    match file {
        Some(id) => (
            "PATCH",
            format!("/upload/drive/v3/files/{}", kit::encode_path(id)),
        ),
        None => ("POST", "/upload/drive/v3/files".to_string()),
    }
}

/// A boundary that is in neither part.
fn boundary(parts: &[&[u8]]) -> String {
    (0..)
        .map(|n| format!("runtara-drive-{n}"))
        .find(|candidate| {
            !parts.iter().any(|part| {
                part.windows(candidate.len())
                    .any(|w| w == candidate.as_bytes())
            })
        })
        .expect("some boundary is free")
}

/// The request uploading a file of up to 5 MB, metadata and bytes at once.
pub fn multipart_request(upload: &Upload) -> Result<kit::Request, AgentError> {
    let metadata = serde_json::to_vec(&upload.metadata).expect("JSON");
    let boundary = boundary(&[&metadata, &upload.bytes]);
    let mut body = Vec::with_capacity(upload.bytes.len() + metadata.len() + 256);
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&metadata);
    body.extend_from_slice(
        format!("\r\n--{boundary}\r\nContent-Type: {}\r\n\r\n", upload.mime).as_bytes(),
    );
    body.extend_from_slice(&upload.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let (method, path) = upload_path(&upload.file_id);
    // The content type names this boundary; the agent's run is short, so
    // the few bytes it is kept for are not missed.
    let content_type: &'static str =
        Box::leak(format!("multipart/related; boundary={boundary}").into_boxed_str());
    Ok(kit::drive(method, path)
        .query("uploadType", "multipart")
        .timeout_ms(TRANSFER_TIMEOUT_MS)
        .raw_body(body, content_type))
}

/// The request opening a resumable upload, for a file over 5 MB.
pub fn resumable_start_request(upload: &Upload) -> Result<kit::Request, AgentError> {
    let (method, path) = upload_path(&upload.file_id);
    kit::drive(method, path)
        .query("uploadType", "resumable")
        .header("X-Upload-Content-Type", upload.mime.as_str())
        .header("X-Upload-Content-Length", &(upload.bytes.len() as i64))
        .json(&upload.metadata, PREFIX)
}

/// The request sending the bytes to the session a resumable start opened
/// (its `Location`, on Drive's own host).
pub fn resumable_send_request(location: &str, upload: Upload) -> Result<kit::Request, AgentError> {
    let rest = location
        .strip_prefix("https://www.googleapis.com")
        .filter(|rest| rest.starts_with("/upload/drive/v3/files"))
        .ok_or_else(|| {
            AgentError::permanent(
                format!("{PREFIX}_INVALID_RESPONSE"),
                "Drive opened the upload at an address of another host; nothing was sent",
            )
        })?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut request = kit::drive("PUT", path.to_string()).timeout_ms(TRANSFER_TIMEOUT_MS);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        request = request.query(&percent_decode(name), percent_decode(value).as_str());
    }
    let content_type: &'static str = Box::leak(upload.mime.into_boxed_str());
    Ok(request.raw_body(upload.bytes, content_type))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match u8::from_str_radix(&text[i + 1..i + 3], 16) {
                Ok(byte) => {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                Err(_) => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[capability(
    module = "google-drive",
    display_name = "Upload File",
    description = "Upload a file (base64 content, up to 50 MB) to a folder, or as a new version of a file; optionally as a Google document, spreadsheet or presentation. Not sent again after a timeout, so no second file is made.",
    side_effects = true,
    rate_limited = true
)]
pub async fn upload_file(input: UploadFileInput) -> Result<File, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    let upload = input.upload()?;
    if upload.bytes.len() <= MULTIPART_LIMIT {
        return multipart_request(&upload)?.send(connection, PREFIX).await;
    }
    let started = resumable_start_request(&upload)?
        .send_raw(connection, PREFIX)
        .await?;
    let location = kit::header(&started.headers, "location")
        .map(str::to_string)
        .ok_or_else(|| {
            AgentError::permanent(
                format!("{PREFIX}_INVALID_RESPONSE"),
                "Drive opened no upload session (no Location); nothing was sent",
            )
        })?;
    resumable_send_request(&location, upload)?
        .send(connection, PREFIX)
        .await
}

// ============================================================================
// download-file, export-file
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, CapabilityOutput)]
#[capability_output(display_name = "File Content")]
pub struct FileContent {
    #[field(display_name = "File ID", description = "The file's ID.")]
    pub file_id: String,
    #[field(
        display_name = "Name",
        description = "The file's name (with the export's extension for an export)."
    )]
    pub name: String,
    #[field(display_name = "MIME Type", description = "The content's media type.")]
    pub mime_type: String,
    #[field(display_name = "Size", description = "The content's size in bytes.")]
    pub size: i64,
    #[field(
        display_name = "Content",
        description = "The content: base64, or text when `encoding` is `text`."
    )]
    pub content: String,
    #[field(display_name = "Encoding", description = "`base64` or `text`.")]
    pub encoding: String,
}

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Download File")]
pub struct DownloadFileInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(
        display_name = "File ID",
        description = "The file (its ID or address). A Google Docs, Sheets or Slides file is exported instead, with `export-file`."
    )]
    pub file_id: String,
    #[field(
        display_name = "As Text",
        description = "Whether to return the content as UTF-8 text rather than base64.",
        default = "false"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_text: Option<bool>,
    #[field(
        display_name = "Max Bytes",
        description = "The largest file to download, up to 41943040 (40 MB).",
        default = "10485760"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<i64>,
}

fn max_bytes(given: Option<i64>) -> Result<u64, AgentError> {
    match given {
        None => Ok(DEFAULT_DOWNLOAD_BYTES),
        Some(n) if n >= 1 && (n as u64) <= MAX_DOWNLOAD_BYTES => Ok(n as u64),
        Some(_) => Err(invalid(format!("`max_bytes` is 1 to {MAX_DOWNLOAD_BYTES}"))),
    }
}

fn too_large(size: u64, limit: u64) -> AgentError {
    AgentError::permanent(
        format!("{PREFIX}_FILE_TOO_LARGE"),
        format!("The file is {size} bytes, over `max_bytes` {limit}"),
    )
}

/// The content as the output gives it.
pub fn content(bytes: &[u8], as_text: bool) -> Result<(String, String), AgentError> {
    if as_text {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            invalid("The content is not UTF-8 text: leave `as_text` false for base64")
        })?;
        Ok((text.to_string(), "text".into()))
    } else {
        Ok((STANDARD.encode(bytes), "base64".into()))
    }
}

#[capability(
    module = "google-drive",
    display_name = "Download File",
    description = "Download a file's bytes (up to 40 MB), base64 or as text. A Google Docs, Sheets or Slides file has none: use `export-file`.",
    side_effects = false,
    rate_limited = true
)]
pub async fn download_file(input: DownloadFileInput) -> Result<FileContent, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    let id = file_id(&input.file_id)?;
    let limit = max_bytes(input.max_bytes)?;
    let path = format!("/drive/v3/files/{}", kit::encode_path(&id));
    let file: File = kit::drive("GET", path.clone())
        .send(connection, PREFIX)
        .await?;
    let mime = file.mime_type.clone().unwrap_or_default();
    if mime.starts_with("application/vnd.google-apps.") {
        return Err(AgentError::permanent(
            format!("{PREFIX}_NOT_DOWNLOADABLE"),
            format!(
                "`{}` is a Google file ({mime}), which has no bytes to download: use `export-file`",
                file.name.clone().unwrap_or_default()
            ),
        ));
    }
    let size: u64 = file
        .size
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if size > limit {
        return Err(too_large(size, limit));
    }
    let response = kit::drive("GET", path)
        .query("alt", "media")
        .timeout_ms(TRANSFER_TIMEOUT_MS)
        .max_response_bytes(limit + HEADER_HEADROOM)
        .send_raw(connection, PREFIX)
        .await?;
    if response.body.len() as u64 > limit {
        return Err(too_large(response.body.len() as u64, limit));
    }
    let (content, encoding) = content(&response.body, input.as_text.unwrap_or(false))?;
    Ok(FileContent {
        file_id: id,
        name: file.name.unwrap_or_default(),
        mime_type: mime,
        size: response.body.len() as i64,
        content,
        encoding,
    })
}

#[derive(Debug, Serialize, Deserialize, CapabilityInput)]
#[capability_input(display_name = "Export File")]
pub struct ExportFileInput {
    #[field(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _connection: Option<RawConnection>,
    #[field(
        display_name = "File ID",
        description = "The Google Docs, Sheets, Slides or Drawings file (its ID or address)."
    )]
    pub file_id: String,
    #[field(
        display_name = "Format",
        description = "What to export it as: pdf, docx, odt, rtf, txt, md, html or epub (a document); xlsx, ods, csv or tsv (a spreadsheet's first sheet for csv and tsv); pptx or odp (a presentation); png, jpeg or svg (a drawing). Or a media type.",
        example = "pdf"
    )]
    pub format: String,
}

/// The media type and file extension of an export format.
pub fn export_format(format: &str) -> Result<(String, String), AgentError> {
    let format = format.trim();
    let known = match format.to_ascii_lowercase().as_str() {
        "pdf" => Some(("application/pdf", "pdf")),
        "docx" => Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "docx",
        )),
        "odt" => Some(("application/vnd.oasis.opendocument.text", "odt")),
        "rtf" => Some(("application/rtf", "rtf")),
        "txt" | "text" => Some(("text/plain", "txt")),
        "md" | "markdown" => Some(("text/markdown", "md")),
        "html" => Some(("application/zip", "zip")),
        "epub" => Some(("application/epub+zip", "epub")),
        "xlsx" => Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "xlsx",
        )),
        "ods" => Some(("application/vnd.oasis.opendocument.spreadsheet", "ods")),
        "csv" => Some(("text/csv", "csv")),
        "tsv" => Some(("text/tab-separated-values", "tsv")),
        "pptx" => Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "pptx",
        )),
        "odp" => Some(("application/vnd.oasis.opendocument.presentation", "odp")),
        "png" => Some(("image/png", "png")),
        "jpeg" | "jpg" => Some(("image/jpeg", "jpg")),
        "svg" => Some(("image/svg+xml", "svg")),
        _ => None,
    };
    match known {
        Some((mime, extension)) => Ok((mime.to_string(), extension.to_string())),
        None if is_media_type(format) => Ok((format.to_string(), String::new())),
        None => Err(invalid(format!(
            "`{format}` is no export format (pdf, docx, xlsx, csv…) or media type"
        ))),
    }
}

/// Whether an export of this media type is text.
fn is_text(mime: &str) -> bool {
    mime.starts_with("text/") || mime == "image/svg+xml"
}

/// The exported file's name: the original's, its extension the export's.
pub fn export_name(name: &str, extension: &str) -> String {
    if extension.is_empty() {
        return name.to_string();
    }
    format!("{name}.{extension}")
}

#[capability(
    module = "google-drive",
    display_name = "Export File",
    description = "Export a Google Docs, Sheets, Slides or Drawings file as PDF, DOCX, XLSX, CSV, PPTX and the like (Google exports up to 10 MB): base64, or text for text formats.",
    side_effects = false,
    rate_limited = true
)]
pub async fn export_file(input: ExportFileInput) -> Result<FileContent, AgentError> {
    let connection = kit::require_connection(&input._connection, PREFIX)?;
    let id = file_id(&input.file_id)?;
    let (mime, extension) = export_format(&input.format)?;
    let file: File = kit::drive("GET", format!("/drive/v3/files/{}", kit::encode_path(&id)))
        .send(connection, PREFIX)
        .await?;
    let response = kit::drive(
        "GET",
        format!("/drive/v3/files/{}/export", kit::encode_path(&id)),
    )
    .query("mimeType", mime.as_str())
    .timeout_ms(TRANSFER_TIMEOUT_MS)
    .max_response_bytes(MAX_DOWNLOAD_BYTES + HEADER_HEADROOM)
    .send_raw(connection, PREFIX)
    .await?;
    let (content, encoding) = content(&response.body, is_text(&mime))?;
    Ok(FileContent {
        file_id: id,
        name: export_name(&file.name.unwrap_or_default(), &extension),
        mime_type: mime,
        size: response.body.len() as i64,
        content,
        encoding,
    })
}
