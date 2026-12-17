//! MOVE and COPY, shared by every DAV door (`/webdav`, its `@drive` paths
//! and `/remote.php/dav/files`).
//!
//! The doors keep what differs between them: how a URL becomes a path, which
//! locks apply, what the response carries. Everything from there on happens
//! here, so the rules of RFC 4918 §9.8 / §9.9 cannot drift apart again: one
//! door used to send an overwritten file to the trash while the other one
//! destroyed it.
//!
//! Nothing here deletes the destination. The existing item is only *named*
//! to [`PlacementService`], which checks everything first and then swaps the
//! two in one transaction: a MOVE or COPY that fails leaves both alone.
//!
//! [`PlacementService`]: crate::application::services::placement_service::PlacementService

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use uuid::Uuid;

use super::webdav_handler::resolve_or_legacy;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::services::placement_service::{Occupant, Placement};
use crate::common::di::AppState;
use crate::domain::services::name_conflict::NameKind;
use crate::infrastructure::services::path_resolver_service::ResolvedResource;
use crate::interfaces::errors::AppError;

/// A resource address: the drive, and the path in `storage.folders.path`
/// form (the name of the drive's top folder comes first).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DavSpot<'a> {
    pub drive_id: Uuid,
    pub path: &'a str,
}

impl<'a> DavSpot<'a> {
    /// Parent path and name; `None` for the top folder of a drive.
    fn split(&self) -> Option<(&'a str, &'a str)> {
        self.path.trim_matches('/').rsplit_once('/')
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transfer {
    Move,
    /// `with_members: false` copies a collection without its content
    /// (`Depth: 0`).
    Copy {
        with_members: bool,
    },
}

/// What a successful transfer did.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Transferred {
    /// The destination existed and was replaced.
    pub replaced: bool,
    /// The moved or copied resource is a file.
    pub is_file: bool,
}

impl Transferred {
    /// RFC 4918 §9.8.5 / §9.9.4: 201 for a new resource, 204 when an
    /// existing one was replaced.
    pub(crate) fn status(&self) -> StatusCode {
        if self.replaced {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CREATED
        }
    }
}

/// The `Overwrite` header (RFC 4918 §10.6): `T` unless it says `F`.
pub(crate) fn overwrite_allowed(headers: &HeaderMap) -> bool {
    !headers
        .get("overwrite")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("F"))
}

/// Moves or copies `source` to `destination`.
///
/// Callers have checked for overlap
/// ([`move_copy_overlap_error`](super::dav_paths::move_copy_overlap_error))
/// and for locks. Permissions are the service's business.
pub(crate) async fn transfer(
    state: &Arc<AppState>,
    caller_id: Uuid,
    transfer: Transfer,
    source: DavSpot<'_>,
    destination: DavSpot<'_>,
    overwrite: bool,
) -> Result<Transferred, AppError> {
    let resource = resolve_or_legacy(state, source.path, source.drive_id)
        .await
        .ok_or_else(|| AppError::not_found(format!("Resource not found: {}", source.path)))?;

    // A drive hangs off its top folder. Taking that folder's place used to
    // destroy the whole drive and everything in it.
    let Some((parent_path, name)) = destination.split() else {
        return Err(AppError::forbidden(
            "The top folder of a drive cannot be replaced",
        ));
    };
    if transfer == Transfer::Move && source.split().is_none() {
        return Err(AppError::forbidden(
            "The top folder of a drive cannot be moved",
        ));
    }

    // RFC 4918 §9.8.5 / §9.9.4: missing destination parent → 409 Conflict.
    let parent = state
        .applications
        .folder_service
        .get_folder_by_path(parent_path, destination.drive_id)
        .await
        .map_err(|_| AppError::conflict(format!("Destination parent not found: {parent_path}")))?;

    let replaces = resolve_or_legacy(state, destination.path, destination.drive_id)
        .await
        .map(|existing| match existing {
            ResolvedResource::File(file) => Occupant {
                kind: NameKind::File,
                id: file.id,
            },
            ResolvedResource::Folder(folder) => Occupant {
                kind: NameKind::Folder,
                id: folder.id,
            },
        });
    // Callers compare the paths. Should two spellings ever lead to one item
    // again, it must not be cleared away to make room for itself.
    let (source_id, is_file) = match &resource {
        ResolvedResource::File(file) => (&file.id, true),
        ResolvedResource::Folder(folder) => (&folder.id, false),
    };
    if replaces.as_ref().is_some_and(|item| item.id == *source_id) {
        return Err(AppError::forbidden(
            "Source and destination are the same resource",
        ));
    }
    if replaces.is_some() && !overwrite {
        return Err(AppError::precondition_failed(
            "Destination already exists and Overwrite is F",
        ));
    }

    let done = Transferred {
        replaced: replaces.is_some(),
        is_file,
    };
    let to = Placement {
        parent_id: parent.id,
        name: name.to_string(),
        replaces,
    };
    // AuthZ audit #2 (2026-07-12): `_with_perms` returns `DomainError`; `?`
    // routes it through `AppError::from`, so authz denials surface as 404
    // (the anti-enum shape) instead of a 500 that gives a probing caller an
    // "exists-but-denied" oracle. Also preserves `QuotaExceeded → 507`,
    // `AlreadyExists → 409`, `InvalidInput → 400`.
    let placement = &state.applications.placement_service;
    match (transfer, resource) {
        (Transfer::Move, ResolvedResource::File(file)) => {
            placement
                .move_file_with_perms(&file.id, caller_id, to)
                .await?;
        }
        (Transfer::Move, ResolvedResource::Folder(folder)) => {
            placement
                .move_folder_with_perms(&folder.id, caller_id, to)
                .await?;
        }
        (Transfer::Copy { .. }, ResolvedResource::File(file)) => {
            placement
                .copy_file_with_perms(&file.id, caller_id, to)
                .await?;
        }
        (Transfer::Copy { with_members }, ResolvedResource::Folder(folder)) => {
            placement
                .copy_folder_with_perms(&folder.id, caller_id, to, with_members)
                .await?;
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_f_forbids_overwriting() {
        let allowed = |value: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert("Overwrite", value.parse().unwrap());
            }
            overwrite_allowed(&headers)
        };
        assert!(allowed(None));
        assert!(allowed(Some("T")));
        assert!(!allowed(Some("F")));
        // `/webdav` compared with a capital "F" only, so a client sending
        // "f" had its file overwritten after asking not to.
        assert!(!allowed(Some("f")));
        assert!(!allowed(Some(" F ")));
    }

    #[test]
    fn the_top_folder_of_a_drive_has_no_spot_to_take() {
        let split = |path| {
            DavSpot {
                drive_id: Uuid::nil(),
                path,
            }
            .split()
        };
        assert_eq!(split("Personal/b/y.txt"), Some(("Personal/b", "y.txt")));
        assert_eq!(split("/Personal/y.txt"), Some(("Personal", "y.txt")));
        assert_eq!(split("Personal"), None);
        assert_eq!(split("/Personal/"), None);
    }
}
