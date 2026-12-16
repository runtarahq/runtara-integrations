// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Google Drive integration agent — WebAssembly Component.
//!
//! Files, folders, sharing, shared drives and the account live in
//! `generated.rs`, rendered by `scripts/connector_gen` from `connector.yaml`
//! and `spec.slice.json` (`openapi.yaml`, derived from Google's Discovery
//! document by `discovery_to_openapi.py`); change those and regenerate
//! instead of editing it. Finding files without Drive's query language,
//! folders, moving, and file content (upload, download, export) live in
//! `custom.rs`; the `fields` each request asks for and Google's error shapes
//! in `kit.rs`.
#![allow(clippy::result_large_err)]

pub mod custom;
pub mod kit;

mod generated;
pub use custom::*;
pub use generated::*;
