#!/usr/bin/env python3
# Copyright (C) 2026 SyncMyOrders Sp. z o.o.
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Derives `openapi.yaml` from Google's Drive API v3 Discovery document.

Google publishes Drive in its own Discovery format, not OpenAPI. This keeps
the methods the agent generates, as OpenAPI 3.0 that `scripts/connector_gen`
reads:

- only the schemas in TYPED stay typed, and of them the properties in
  OPAQUE are any JSON (a file's ~50 `capabilities`, its image and video
  metadata): a reference to any other schema is any JSON too, so the
  agent's description stays small;
- Google's global parameters (`alt`, `fields`, …) are left out, and so are
  the parameters in SKIPPED: deprecated Team Drive ones, and those the
  agent sets itself (`supportsAllDrives`; `fields` is chosen per request in
  src/kit.rs, since Drive answers only a file's id, name and type without);
- copying, changing a file, and sharing take their writable fields only
  (BODIES), not the whole File or Permission.

Usage (Python 3.10+ with PyYAML, e.g. runtara's connector_gen venv):

    curl -sSL 'https://www.googleapis.com/discovery/v1/apis/drive/v3/rest' > discovery.json
    python discovery_to_openapi.py discovery.json > openapi.yaml

then put the new sha256 of `openapi.yaml` in `connector.yaml` and run
connector_gen's `fetch` and `generate`.
"""

import json
import sys

import yaml

# (resource, method, operationId, summary)
METHODS = [
    ("files", "list", "listFiles", "List Files"),
    ("files", "get", "getFile", "Get File"),
    ("files", "copy", "copyFile", "Copy File"),
    ("files", "update", "updateFile", "Update File"),
    ("files", "delete", "deleteFile", "Delete File Permanently"),
    ("permissions", "list", "listPermissions", "List Permissions"),
    ("permissions", "get", "getPermission", "Get Permission"),
    ("permissions", "create", "createPermission", "Share File"),
    ("permissions", "update", "updatePermission", "Update Permission"),
    ("permissions", "delete", "deletePermission", "Remove Permission"),
    ("drives", "list", "listSharedDrives", "List Shared Drives"),
    ("about", "get", "getAbout", "Get Account and Storage"),
]

DESCRIPTIONS = {
    "deleteFile": "Permanently deletes a file or folder (a folder with everything in it), "
                  "skipping the trash. To trash instead, use `update-file` with `trashed` true.",
    "getAbout": "The connected account and its storage quota.",
}

SKIPPED = {
    "supportsAllDrives", "supportsTeamDrives", "includeTeamDriveItems", "teamDriveId",
    "corpus", "includeLabels", "includePermissionsForView", "enforceSingleParent",
    "acknowledgeAbuse", "ocrLanguage", "keepRevisionForever", "useContentAsIndexableText",
    "ignoreDefaultVisibility", "moveToNewOwnersRoot", "useDomainAdminAccess",
    "enforceExpansiveAccess",
}

BODIES = {
    "copyFile": "FileCopy",
    "updateFile": "FileUpdate",
    "createPermission": "PermissionCreate",
    "updatePermission": "PermissionUpdate",
}

EXTRA_SCHEMAS = {
    "FileCopy": {
        "type": "object",
        "description": "What the copy is: its name and folder (the original's when left out).",
        "properties": {
            "name": {"type": "string", "description": "The copy's name."},
            "description": {"type": "string", "description": "The copy's description."},
            "parents": {
                "type": "array",
                "items": {"type": "string"},
                "description": "The ID of the folder to put the copy in (one).",
            },
        },
    },
    "FileUpdate": {
        "type": "object",
        "description": "A file's fields to change; to move it, use addParents and removeParents.",
        "properties": {
            "name": {"type": "string", "description": "The file's new name."},
            "description": {"type": "string", "description": "The file's description."},
            "starred": {"type": "boolean", "description": "Whether the file is starred."},
            "trashed": {
                "type": "boolean",
                "description": "Whether the file is in the trash: true trashes it (with what a folder holds), false restores it.",
            },
        },
    },
    "PermissionCreate": {
        "type": "object",
        "description": "Who gets access, and what access.",
        "required": ["type", "role"],
        "properties": {
            "type": {
                "type": "string",
                "enum": ["user", "group", "domain", "anyone"],
                "description": "Who: a user or group (by `emailAddress`), everyone in a domain, or anyone with the link.",
            },
            "role": {
                "type": "string",
                "enum": ["reader", "commenter", "writer", "fileOrganizer", "organizer", "owner"],
                "description": "What they may do.",
            },
            "emailAddress": {"type": "string", "description": "The user's or group's email address."},
            "domain": {"type": "string", "description": "The domain, for type `domain`."},
            "allowFileDiscovery": {
                "type": "boolean",
                "description": "For `domain` or `anyone`: whether the file can be found by search rather than only by its link.",
            },
            "expirationTime": {
                "type": "string",
                "format": "date-time",
                "description": "When the access ends (RFC 3339), for a user or group with role reader, commenter or writer.",
            },
        },
    },
    "PermissionUpdate": {
        "type": "object",
        "description": "The access to change.",
        "properties": {
            "role": {
                "type": "string",
                "enum": ["reader", "commenter", "writer", "fileOrganizer", "organizer", "owner"],
                "description": "What they may do.",
            },
            "expirationTime": {
                "type": "string",
                "format": "date-time",
                "description": "When the access ends (RFC 3339).",
            },
        },
    },
}

TYPED = {"File", "FileList", "Permission", "PermissionList", "User", "Drive", "DriveList", "About"}

# Properties of typed schemas that are any JSON.
OPAQUE = {
    ("File", "capabilities"), ("File", "contentHints"), ("File", "imageMediaMetadata"),
    ("File", "videoMediaMetadata"), ("File", "labelInfo"), ("File", "linkShareMetadata"),
    ("File", "clientEncryptionDetails"), ("File", "downloadRestrictions"),
    ("File", "contentRestrictions"),
    ("Permission", "permissionDetails"), ("Permission", "teamDrivePermissionDetails"),
    ("Drive", "capabilities"), ("Drive", "restrictions"), ("Drive", "backgroundImageFile"),
    ("About", "driveThemes"), ("About", "teamDriveThemes"),
}


def opaque(description):
    out = {"type": "object", "additionalProperties": True}
    if description:
        out["description"] = description.strip()
    return out


def convert(schema, owner=None, name=None):
    """A Discovery schema as an OpenAPI 3.0 schema."""
    if (owner, name) in OPAQUE:
        return opaque(schema.get("description"))
    if "$ref" in schema:
        ref = schema["$ref"]
        if ref not in TYPED:
            return opaque(schema.get("description") or f"A {ref}, as Google's Drive API documents it.")
        out = {"$ref": "#/components/schemas/" + ref}
        if "description" in schema:
            out = {"allOf": [out], "description": schema["description"].strip()}
        return out
    out = {}
    kind = schema.get("type")
    fmt = schema.get("format")
    if kind == "string":
        out["type"] = "string"
        if fmt == "date-time":
            out["format"] = "date-time"
    elif kind == "integer":
        out["type"] = "integer"
        out["format"] = "int32" if fmt == "int32" else "int64"
    elif kind == "number":
        out["type"] = "number"
        out["format"] = "double"
    elif kind == "boolean":
        out["type"] = "boolean"
    elif kind == "array":
        out["type"] = "array"
        out["items"] = convert(schema["items"])
    elif kind == "object":
        out["type"] = "object"
        if "properties" in schema:
            out["properties"] = {
                key: convert(value, owner, key) if owner else convert(value)
                for key, value in sorted(schema["properties"].items())
            }
        if "additionalProperties" in schema:
            out["additionalProperties"] = convert(schema["additionalProperties"])
    elif kind == "any":
        pass
    else:
        raise SystemExit(f"unknown type {kind!r} in {owner}.{name}")
    if "enum" in schema:
        out["enum"] = schema["enum"]
    if "default" in schema and kind in ("string", "integer", "boolean"):
        value = schema["default"]
        if kind == "integer":
            value = int(value)
        elif kind == "boolean":
            value = value == "true"
        out["default"] = value
    description = schema.get("description")
    if description:
        out["description"] = description.strip()
    return out


def references(node, found):
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str) and ref.startswith("#/components/schemas/"):
            found.add(ref.rsplit("/", 1)[1])
        for value in node.values():
            references(value, found)
    elif isinstance(node, list):
        for value in node:
            references(value, found)


def main():
    with open(sys.argv[1]) as f:
        discovery = json.load(f)
    paths = {}
    for res, method_name, operation_id, summary in METHODS:
        method = discovery["resources"][res]["methods"][method_name]
        path = "/drive/v3/" + method["path"]
        parameters = []
        ordered = method.get("parameterOrder", [])
        names = ordered + sorted(n for n in method.get("parameters", {}) if n not in ordered)
        for pname in names:
            if pname in SKIPPED:
                continue
            p = method["parameters"][pname]
            if p.get("deprecated"):
                continue
            schema = convert({k: v for k, v in p.items()
                              if k not in ("location", "repeated", "required", "description", "deprecated")})
            if p.get("repeated"):
                schema = {"type": "array", "items": schema}
            parameter = {
                "name": pname,
                "in": p["location"],
                "description": p.get("description", "").strip(),
                "schema": schema,
            }
            if p.get("required") or p["location"] == "path":
                parameter["required"] = True
            if p.get("repeated") and p["location"] == "query":
                parameter["style"] = "form"
                parameter["explode"] = True
            parameters.append(parameter)
        operation = {
            "operationId": operation_id,
            "summary": summary,
            "description": DESCRIPTIONS.get(operation_id, method.get("description", "")).strip(),
            "tags": [res],
            "parameters": parameters,
        }
        body = BODIES.get(operation_id) or (method.get("request") or {}).get("$ref")
        if body:
            operation["requestBody"] = {
                "required": True,
                "content": {"application/json": {"schema": {"$ref": "#/components/schemas/" + body}}},
            }
        if "response" in method:
            response = method["response"]["$ref"]
            operation["responses"] = {"200": {
                "description": "Successful response",
                "content": {"application/json": {"schema": {"$ref": "#/components/schemas/" + response}}},
            }}
        else:
            operation["responses"] = {"204": {"description": "Successful response"}}
        paths.setdefault(path, {})[method["httpMethod"].lower()] = operation

    schemas = {}
    pending = set()
    references(paths, pending)
    while pending:
        name = pending.pop()
        if name in schemas:
            continue
        if name in EXTRA_SCHEMAS:
            schema = json.loads(json.dumps(EXTRA_SCHEMAS[name]))
        elif name in TYPED:
            schema = convert(discovery["schemas"][name], name)
        else:
            raise SystemExit(f"{name} is referred to directly but neither typed nor written here")
        schemas[name] = schema
        found = set()
        references(schema, found)
        pending |= found - set(schemas)

    document = {
        "openapi": "3.0.3",
        "info": {
            "title": "Google Drive API",
            "version": "v3",
            "description": (
                f"Derived by discovery_to_openapi.py from Google's Drive API Discovery document, "
                f"revision {discovery['revision']}: the methods runtara-agent-google-drive generates."
            ),
        },
        "servers": [{"url": "https://www.googleapis.com"}],
        "paths": {path: paths[path] for path in sorted(paths)},
        "components": {"schemas": {name: schemas[name] for name in sorted(schemas)}},
    }
    yaml.safe_dump(document, sys.stdout, sort_keys=False, allow_unicode=True, width=100)


if __name__ == "__main__":
    main()
