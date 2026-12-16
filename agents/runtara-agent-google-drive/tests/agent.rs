// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The agent lists its capabilities for the shared Google connection; every
//! request asks Drive for the fields a workflow uses; searches, uploads and
//! moves are the requests Drive takes; Google's errors map to codes a
//! workflow can act on.

use runtara_agent_google_drive::kit::{self, Protocol};
use runtara_agent_google_drive::{
    CreateFolderInput, FindFilesInput, UploadFileInput, content, export_format, export_name,
    guess_mime, move_request, multipart_request, quote, resumable_send_request,
    resumable_start_request,
};
use runtara_agent_kit::testing::response;
use serde_json::json;

fn query(request: &kit::Request, name: &str) -> Option<String> {
    request
        .query_pairs()
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

#[test]
fn the_agent_lists_its_capabilities_for_the_google_connection() {
    let info = runtara_agent_google_drive::agent_info();
    assert_eq!(info.id, "google-drive");
    assert_eq!(info.integration_ids, ["google_oauth"]);
    let ids: Vec<&str> = info.capabilities.iter().map(|c| c.id.as_str()).collect();
    for id in [
        "find-files",
        "get-file",
        "list-files",
        "create-folder",
        "move-file",
        "copy-file",
        "update-file",
        "delete-file",
        "upload-file",
        "download-file",
        "export-file",
        "list-permissions",
        "get-permission",
        "create-permission",
        "update-permission",
        "delete-permission",
        "list-shared-drives",
        "get-about",
    ] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
    }
    for (id, writes) in [
        ("find-files", false),
        ("download-file", false),
        ("upload-file", true),
        ("delete-file", true),
    ] {
        let capability = info.capabilities.iter().find(|c| c.id == id).unwrap();
        assert_eq!(capability.has_side_effects, writes, "{id}");
    }
}

#[test]
fn every_request_asks_for_the_fields_a_workflow_uses() {
    let fields = |method: &str, path: &str| {
        kit::default_query(method, path)
            .into_iter()
            .find(|(k, _)| k == "fields")
            .map(|(_, v)| v)
    };
    let shared = |method: &str, path: &str| {
        kit::default_query(method, path).contains(&("supportsAllDrives".into(), "true".into()))
    };
    assert!(
        fields("GET", "/drive/v3/files")
            .unwrap()
            .starts_with("nextPageToken,incompleteSearch,files(id,name,mimeType")
    );
    for (method, path) in [
        ("GET", "/drive/v3/files/abc"),
        ("PATCH", "/drive/v3/files/abc"),
        ("POST", "/drive/v3/files"),
        ("POST", "/drive/v3/files/abc/copy"),
        ("POST", "/upload/drive/v3/files"),
        ("PATCH", "/upload/drive/v3/files/abc"),
    ] {
        assert_eq!(
            fields(method, path).as_deref(),
            Some(kit::FILE_FIELDS),
            "{method} {path}"
        );
        assert!(shared(method, path), "{method} {path}");
    }
    assert!(
        fields("GET", "/drive/v3/files/abc/permissions")
            .unwrap()
            .starts_with("nextPageToken,permissions(")
    );
    assert!(
        fields("POST", "/drive/v3/files/abc/permissions")
            .unwrap()
            .starts_with("id,type,role")
    );
    assert_eq!(
        fields("GET", "/drive/v3/about").as_deref(),
        Some("user,storageQuota,maxUploadSize")
    );
    assert_eq!(fields("GET", "/drive/v3/files/abc/export"), None);
    assert_eq!(fields("DELETE", "/drive/v3/files/abc"), None);
    assert!(shared("DELETE", "/drive/v3/files/abc"));
    assert!(kit::default_query("GET", "/drive/v3/drives").is_empty());

    // The generated operations get them too.
    let get: runtara_agent_google_drive::GetFileInput =
        serde_json::from_value(json!({"fileId": "abc"})).unwrap();
    let request = get.request().unwrap();
    assert_eq!(request.path(), "/drive/v3/files/abc");
    assert_eq!(query(&request, "fields").as_deref(), Some(kit::FILE_FIELDS));
}

#[test]
fn a_search_is_written_in_drive_query_language() {
    assert_eq!(quote("Bob's \\ files"), "'Bob\\'s \\\\ files'");
    let find: FindFilesInput = serde_json::from_value(json!({
        "name_contains": "invoice",
        "folder_id": "https://drive.google.com/drive/folders/1AbC_-x?usp=sharing",
        "kind": "pdf",
        "modified_after": "2026-12-01T00:00:00Z",
    }))
    .unwrap();
    assert_eq!(
        find.query().unwrap(),
        "trashed = false and name contains 'invoice' and '1AbC_-x' in parents and mimeType = 'application/pdf' and modifiedTime > '2026-12-01T00:00:00Z'"
    );
    let request = find.request().unwrap();
    assert_eq!(request.path(), "/drive/v3/files");
    assert_eq!(
        request.selected_endpoint(),
        None,
        "Drive is the connection's base URL"
    );
    assert_eq!(
        query(&request, "orderBy").as_deref(),
        Some("modifiedTime desc")
    );
    assert_eq!(query(&request, "corpora").as_deref(), Some("allDrives"));
    assert!(query(&request, "fields").is_some());

    let folders: FindFilesInput = serde_json::from_value(
        json!({"kind": "folder", "folder_id": "root", "include_trashed": true}),
    )
    .unwrap();
    assert_eq!(
        folders.query().unwrap(),
        "'root' in parents and mimeType = 'application/vnd.google-apps.folder'"
    );
    for bad in [
        json!({"kind": "zip"}),
        json!({"modified_after": "yesterday"}),
        json!({"folder_id": "../x"}),
    ] {
        let input: FindFilesInput = serde_json::from_value(bad).unwrap();
        assert_eq!(
            input.query().unwrap_err().code,
            "GOOGLE_DRIVE_INVALID_INPUT"
        );
    }
}

#[test]
fn a_folder_is_a_file_of_the_folder_type() {
    let input: CreateFolderInput = serde_json::from_value(
        json!({"name": "Invoices", "parent_id": "https://drive.google.com/drive/folders/P1"}),
    )
    .unwrap();
    let request = input.request().unwrap();
    assert_eq!(
        (request.method(), request.path()),
        ("POST", "/drive/v3/files")
    );
    assert_eq!(
        request.body_json().unwrap(),
        json!({"name": "Invoices", "mimeType": "application/vnd.google-apps.folder", "parents": ["P1"]})
    );
    assert!(!request.resendable(), "a second folder would be made");
}

#[test]
fn a_move_leaves_the_folders_the_file_was_in() {
    let request = move_request("F", &["A".into(), "B".into()], "C").unwrap();
    assert_eq!(
        (request.method(), request.path()),
        ("PATCH", "/drive/v3/files/F")
    );
    assert_eq!(query(&request, "addParents").as_deref(), Some("C"));
    assert_eq!(query(&request, "removeParents").as_deref(), Some("A,B"));
    let into_same = move_request("F", &["C".into()], "C").unwrap();
    assert_eq!(query(&into_same, "removeParents"), None);
    assert!(
        request.resendable(),
        "the same move twice leaves the file where it is"
    );
}

fn upload(input: serde_json::Value) -> UploadFileInput {
    serde_json::from_value(input).unwrap()
}

#[test]
fn a_small_file_is_uploaded_with_its_metadata_in_one_request() {
    let input = upload(json!({
        "name": "stock.csv",
        "content": "U0tVLFF0eQpBLTEsMwo=",
        "folder_id": "P1",
        "convert_to": "spreadsheet",
    }));
    let prepared = input.upload().unwrap();
    assert_eq!(prepared.mime, "text/csv");
    assert_eq!(prepared.bytes, b"SKU,Qty\nA-1,3\n");
    assert_eq!(
        prepared.metadata,
        json!({"name": "stock.csv", "parents": ["P1"], "mimeType": "application/vnd.google-apps.spreadsheet"})
    );
    let request = multipart_request(&prepared).unwrap();
    assert_eq!(
        (request.method(), request.path()),
        ("POST", "/upload/drive/v3/files")
    );
    assert_eq!(query(&request, "uploadType").as_deref(), Some("multipart"));
    assert_eq!(query(&request, "fields").as_deref(), Some(kit::FILE_FIELDS));
    let content_type = request.content_type().unwrap();
    let boundary = content_type
        .strip_prefix("multipart/related; boundary=")
        .unwrap();
    let body = String::from_utf8(request.body_bytes().unwrap().to_vec()).unwrap();
    assert!(body.starts_with(&format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{{"
    )));
    assert!(body.contains(&format!(
        "\r\n--{boundary}\r\nContent-Type: text/csv\r\n\r\nSKU,Qty\nA-1,3\n\r\n--{boundary}--\r\n"
    )));
    assert!(!request.resendable(), "a second file would be made");
}

#[test]
fn the_boundary_is_in_neither_part() {
    let input = upload(
        json!({"name": "a.txt", "content": "runtara-drive-0 runtara-drive-1", "is_base64": false}),
    );
    let request = multipart_request(&input.upload().unwrap()).unwrap();
    assert_eq!(
        request.content_type(),
        Some("multipart/related; boundary=runtara-drive-2")
    );
}

#[test]
fn new_content_for_a_file_is_a_patch_of_it() {
    let input = upload(
        json!({"file_id": "https://drive.google.com/file/d/F1/view", "content": "aGk=", "mime_type": "text/plain"}),
    );
    let prepared = input.upload().unwrap();
    assert_eq!(prepared.file_id.as_deref(), Some("F1"));
    assert_eq!(prepared.metadata, json!({}));
    let request = multipart_request(&prepared).unwrap();
    assert_eq!(
        (request.method(), request.path()),
        ("PATCH", "/upload/drive/v3/files/F1")
    );

    for bad in [
        json!({"content": "aGk="}),
        json!({"name": "a", "content": "@@"}),
        json!({"name": "a", "content": "aGk=", "mime_type": "pdf"}),
        json!({"name": "a", "content": "aGk=", "convert_to": "zip"}),
        json!({"file_id": "F1", "content": "aGk=", "folder_id": "P"}),
    ] {
        assert_eq!(
            upload(bad).upload().unwrap_err().code,
            "GOOGLE_DRIVE_INVALID_INPUT"
        );
    }
    let big = base64_of(51 * 1024 * 1024);
    assert_eq!(
        upload(json!({"name": "big.bin", "content": big}))
            .upload()
            .unwrap_err()
            .code,
        "GOOGLE_DRIVE_UPLOAD_TOO_LARGE"
    );
}

fn base64_of(len: usize) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(vec![0u8; len])
}

#[test]
fn a_large_file_is_uploaded_to_the_session_drive_opens() {
    let input = upload(json!({"name": "video.mp4", "content": base64_of(6 * 1024 * 1024)}));
    let prepared = input.upload().unwrap();
    let start = resumable_start_request(&prepared).unwrap();
    assert_eq!(query(&start, "uploadType").as_deref(), Some("resumable"));
    assert!(
        start
            .header_pairs()
            .contains(&("X-Upload-Content-Type".into(), "video/mp4".into()))
    );
    assert!(start.header_pairs().contains(&(
        "X-Upload-Content-Length".into(),
        (6 * 1024 * 1024).to_string()
    )));
    assert_eq!(start.body_json().unwrap(), json!({"name": "video.mp4"}));

    let location = "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=ADPycd%2Bx&fields=id";
    let send = resumable_send_request(location, prepared).unwrap();
    assert_eq!(
        (send.method(), send.path()),
        ("PUT", "/upload/drive/v3/files")
    );
    assert_eq!(query(&send, "upload_id").as_deref(), Some("ADPycd+x"));
    assert_eq!(send.content_type(), Some("video/mp4"));
    assert_eq!(send.body_bytes().unwrap().len(), 6 * 1024 * 1024);

    let prepared = upload(json!({"name": "v.mp4", "content": "aGk="}))
        .upload()
        .unwrap();
    assert_eq!(
        resumable_send_request(
            "https://evil.example.com/upload/drive/v3/files?upload_id=x",
            prepared
        )
        .unwrap_err()
        .code,
        "GOOGLE_DRIVE_INVALID_RESPONSE"
    );
}

#[test]
fn exports_and_downloads_name_their_formats() {
    assert_eq!(
        export_format("PDF").unwrap(),
        ("application/pdf".into(), "pdf".into())
    );
    assert_eq!(export_format("csv").unwrap().0, "text/csv");
    assert_eq!(
        export_format("application/vnd.oasis.opendocument.text")
            .unwrap()
            .1,
        ""
    );
    assert_eq!(
        export_format("zip-it").unwrap_err().code,
        "GOOGLE_DRIVE_INVALID_INPUT"
    );
    assert_eq!(export_name("Q1 Report", "pdf"), "Q1 Report.pdf");
    assert_eq!(guess_mime("photo.JPG"), "image/jpeg");
    assert_eq!(guess_mime("noextension"), "application/octet-stream");
    assert_eq!(
        content(b"hi", false).unwrap(),
        ("aGk=".into(), "base64".into())
    );
    assert_eq!(content("zażółć".as_bytes(), true).unwrap().0, "zażółć");
    assert!(content(&[0xff, 0xfe], true).is_err());
}

fn google_error(status: u16, reason: &str, message: &str) -> runtara_http::HttpResponse {
    let body = json!({"error": {"code": status, "message": message, "status": "X",
        "errors": [{"reason": reason, "message": message}]}});
    response(status, &body.to_string(), &[])
}

#[test]
fn google_errors_map_to_codes_a_workflow_can_act_on() {
    let path = "/drive/v3/files/abc";
    let cases = [
        (404, "notFound", "GOOGLE_DRIVE_NOT_FOUND", false),
        (
            403,
            "fileNotDownloadable",
            "GOOGLE_DRIVE_NOT_DOWNLOADABLE",
            false,
        ),
        (
            403,
            "exportSizeLimitExceeded",
            "GOOGLE_DRIVE_EXPORT_TOO_LARGE",
            false,
        ),
        (
            403,
            "storageQuotaExceeded",
            "GOOGLE_DRIVE_STORAGE_FULL",
            false,
        ),
        (
            403,
            "insufficientFilePermissions",
            "GOOGLE_DRIVE_FORBIDDEN",
            false,
        ),
        (
            403,
            "insufficientPermissions",
            "GOOGLE_DRIVE_FORBIDDEN",
            false,
        ),
        (
            403,
            "accessNotConfigured",
            "GOOGLE_DRIVE_API_DISABLED",
            false,
        ),
        (
            403,
            "userRateLimitExceeded",
            "GOOGLE_DRIVE_RATE_LIMITED",
            true,
        ),
        (429, "rateLimitExceeded", "GOOGLE_DRIVE_RATE_LIMITED", true),
        (503, "backendError", "GOOGLE_DRIVE_UPSTREAM_ERROR", true),
    ];
    for (status, reason, code, transient) in cases {
        let err = kit::Drive::decode_error(
            &google_error(status, reason, "Nope."),
            "GET",
            path,
            "GOOGLE_DRIVE",
            true,
        );
        assert_eq!(err.code, code, "{status} {reason}");
        assert_eq!(err.category == "transient", transient, "{status} {reason}");
        assert!(!err.message.contains(".."), "{}", err.message);
    }
}

#[test]
fn only_what_gives_the_same_result_twice_is_sent_again() {
    for (method, path, again) in [
        ("GET", "/drive/v3/files", true),
        ("PATCH", "/drive/v3/files/abc", true),
        ("PATCH", "/drive/v3/files/abc/permissions/p", true),
        ("PATCH", "/upload/drive/v3/files/abc", false),
        ("POST", "/upload/drive/v3/files", false),
        ("POST", "/drive/v3/files/abc/copy", false),
        ("POST", "/drive/v3/files/abc/permissions", false),
        ("DELETE", "/drive/v3/files/abc", false),
    ] {
        assert_eq!(kit::is_repeatable(method, path), again, "{method} {path}");
    }
    let err = kit::network_error(
        "POST",
        "/upload/drive/v3/files",
        "GOOGLE_DRIVE",
        "timed out",
    );
    assert_eq!(err.code, "GOOGLE_DRIVE_OUTCOME_UNKNOWN");
}
