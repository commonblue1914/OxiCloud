//! DTOs for owner departure: naming a successor when an admin deletes or
//! deactivates a user, and the "transfer now" handover
//! (`POST /api/admin/users/{id}/handover`). See
//! `docs/architecture/owner-departure.md`.

use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::application::services::owner_departure_service::Handover;

/// Query for `DELETE /api/admin/users/{id}`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DeleteUserQuery {
    /// Who takes over the user's personal drives and the shared drives
    /// they alone owned. Default: the admin deleting them. Must be an
    /// active, internal user of the same organization.
    pub successor_id: Option<Uuid>,
}

/// Body of `POST /api/admin/users/{id}/handover`.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HandoverRequestDto {
    /// Who receives the drives. Default: the admin calling.
    #[serde(default)]
    pub successor_id: Option<Uuid>,
}

/// A personal drive a handover moved.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HandedOverDriveDto {
    /// Unchanged, as are the ids of everything in it.
    pub drive_id: String,
    /// Its name now: "<user>'s files" for the user's own drive; a drive
    /// handed to them earlier keeps its name unless the successor already
    /// has one like it.
    pub name: String,
    /// Its name before the handover.
    pub previous_name: String,
    /// Bytes moved with it (files, trash and versions).
    pub bytes: i64,
}

/// What a handover did.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HandoverDto {
    pub user_id: String,
    pub successor_id: String,
    /// The personal drives now owned by the successor, the user's own
    /// first.
    pub drives: Vec<HandedOverDriveDto>,
    /// Bytes moved from the user's quota to the successor's, all drives.
    pub bytes: i64,
    /// Shared drives the successor became an owner of.
    pub shared_drive_ids: Vec<String>,
}

impl From<&Handover> for HandoverDto {
    fn from(h: &Handover) -> Self {
        Self {
            user_id: h.departed_id.to_string(),
            successor_id: h.successor_id.to_string(),
            drives: h
                .drives
                .iter()
                .map(|d| HandedOverDriveDto {
                    drive_id: d.drive_id.to_string(),
                    name: d.name.clone(),
                    previous_name: d.previous_name.clone(),
                    bytes: d.bytes,
                })
                .collect(),
            bytes: h.bytes(),
            shared_drive_ids: h.shared_drives.iter().map(Uuid::to_string).collect(),
        }
    }
}
