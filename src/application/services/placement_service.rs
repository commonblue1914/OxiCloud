//! Moving or copying an item onto an exact spot, replacing what is there.
//!
//! A DAV MOVE or COPY names its destination, and by default takes the place
//! of whatever has that name. Doing that as "delete the destination, then
//! move, then rename" loses the destination whenever a later step fails, so
//! every door goes through this service instead:
//!
//! 1. everything that can be refused is checked first (permissions on both
//!    ends, drive policy, quota, mounts);
//! 2. the repository sets the replaced item aside and puts the other one on
//!    its spot in ONE transaction;
//! 3. only then do caches, live views and open editors hear about it.
//!
//! The replaced item goes to the trash with its versions, as if its owner
//! had deleted it there. Only a server without a trash, and external mounts,
//! which have none, remove it for good.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::folder_dto::FolderDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::external_mount_ports::{MountRelocation, MountStat};
use crate::application::services::external_mount_router::{MountRouter, ResolvedId};
use crate::application::services::file_management_service::FileManagementService;
use crate::application::services::folder_service::FolderService;
use crate::application::services::mount_dto::{audit_mount_write, mount_parent_id};
use crate::application::services::mount_registry::MountConfig;
use crate::common::errors::DomainError;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::external_mount_id::NodeId;
use crate::domain::services::name_conflict::NameKind;
use crate::domain::services::placement::{Displaced, ParentChange, Relocation};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// The spot an item should end up on.
#[derive(Debug, Clone)]
pub struct Placement {
    pub parent_id: String,
    pub name: String,
    /// The item that has the name now and may be replaced. `None` when
    /// nothing was found there: a name taken in the meantime is then
    /// `AlreadyExists`, never a silent overwrite.
    pub replaces: Option<Occupant>,
}

/// An item found on the destination.
#[derive(Debug, Clone)]
pub struct Occupant {
    pub kind: NameKind,
    pub id: String,
}

/// An occupant that the caller is allowed to replace. Only
/// [`FileManagementService::authorize_replacing`] and
/// [`FolderService::authorize_replacing`] hand one out.
pub(crate) enum Replaced {
    File(Displaced),
    Folder {
        displaced: Displaced,
        /// The files inside, when they go for good with the folder.
        file_ids: Vec<String>,
    },
    Mounted {
        cfg: Arc<MountConfig>,
        node_id: NodeId,
    },
}

impl Replaced {
    /// What the repository has to set aside. Refused for an entry of an
    /// external mount: an item of the regular storage cannot take its place.
    pub(crate) fn stored(this: Option<&Self>) -> Result<Option<&Displaced>, DomainError> {
        match this {
            None => Ok(None),
            Some(Replaced::File(displaced) | Replaced::Folder { displaced, .. }) => {
                Ok(Some(displaced))
            }
            Some(Replaced::Mounted { .. }) => Err(cross_boundary_err()),
        }
    }
}

pub struct PlacementService {
    files: Arc<FileManagementService>,
    folders: Arc<FolderService>,
}

impl PlacementService {
    pub fn new(files: Arc<FileManagementService>, folders: Arc<FolderService>) -> Self {
        Self { files, folders }
    }

    /// Needs `Update` on the file, `Create` on the new folder unless the
    /// file is already in it, and `Delete` on the replaced item.
    pub async fn move_file_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        to: Placement,
    ) -> Result<FileDto, DomainError> {
        let replaced = self.authorize_replacing(&to, caller_id).await?;
        let file = self
            .files
            .relocate_with_perms(
                file_id,
                caller_id,
                Relocation::at(to.parent_id, to.name),
                replaced.as_ref(),
            )
            .await?;
        self.after_replacing(replaced, caller_id).await;
        Ok(file)
    }

    /// Same permissions as [`Self::move_file_with_perms`].
    pub async fn move_folder_with_perms(
        &self,
        folder_id: &str,
        caller_id: Uuid,
        to: Placement,
    ) -> Result<FolderDto, DomainError> {
        let replaced = self.authorize_replacing(&to, caller_id).await?;
        let folder = self
            .folders
            .relocate_with_perms(
                folder_id,
                caller_id,
                Relocation::at(to.parent_id, to.name),
                replaced.as_ref(),
            )
            .await?;
        self.after_replacing(replaced, caller_id).await;
        Ok(folder)
    }

    /// Needs `Read` on the file, `Create` on the target folder, and `Delete`
    /// on the replaced item.
    pub async fn copy_file_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        to: Placement,
    ) -> Result<FileDto, DomainError> {
        let replaced = self.authorize_replacing(&to, caller_id).await?;
        let file = self
            .files
            .copy_file_onto_with_perms(
                file_id,
                caller_id,
                Some(to.parent_id),
                Some(to.name),
                replaced.as_ref(),
            )
            .await?;
        self.after_replacing(replaced, caller_id).await;
        Ok(file)
    }

    /// Copies a folder with everything in it, or (`with_members: false`, DAV
    /// `Depth: 0`) only the folder itself. Same permissions as
    /// [`Self::copy_file_with_perms`].
    pub async fn copy_folder_with_perms(
        &self,
        folder_id: &str,
        caller_id: Uuid,
        to: Placement,
        with_members: bool,
    ) -> Result<(), DomainError> {
        let replaced = self.authorize_replacing(&to, caller_id).await?;
        if with_members {
            self.files
                .copy_folder_onto_with_perms(
                    folder_id,
                    caller_id,
                    Some(to.parent_id),
                    Some(to.name),
                    replaced.as_ref(),
                )
                .await?;
        } else {
            self.folders
                .copy_folder_alone_with_perms(
                    folder_id,
                    caller_id,
                    to.parent_id,
                    to.name,
                    replaced.as_ref(),
                )
                .await?;
        }
        self.after_replacing(replaced, caller_id).await;
        Ok(())
    }

    async fn authorize_replacing(
        &self,
        to: &Placement,
        caller_id: Uuid,
    ) -> Result<Option<Replaced>, DomainError> {
        let Some(occupant) = &to.replaces else {
            return Ok(None);
        };
        let fate = self.files.displaced_fate();
        let replaced = match occupant.kind {
            NameKind::File => {
                self.files
                    .authorize_replacing(&occupant.id, caller_id, fate)
                    .await?
            }
            NameKind::Folder => {
                self.folders
                    .authorize_replacing(&occupant.id, caller_id, fate)
                    .await?
            }
        };
        Ok(Some(replaced))
    }

    /// Runs after the change is committed, so a move that failed has told
    /// nobody that the destination is gone.
    async fn after_replacing(&self, replaced: Option<Replaced>, caller_id: Uuid) {
        match replaced {
            None => {}
            Some(Replaced::File(displaced)) => {
                self.files.after_replaced(&displaced, caller_id).await;
            }
            Some(Replaced::Folder {
                displaced,
                file_ids,
            }) => {
                self.folders
                    .after_replaced(&displaced, &file_ids, caller_id);
            }
            Some(Replaced::Mounted { cfg, node_id }) => {
                audit_mount_write("replace", &cfg, caller_id, node_id.as_str());
            }
        }
    }
}

/// Moves and/or renames an entry inside one external mount. Shared by the
/// file and the folder service; both only build their own DTO from the stat.
///
/// Needs `Update` on the mount, and `Create` when the directory changes.
/// `replace` takes the place of an existing entry, for which the caller must
/// hold a [`Replaced`].
pub(crate) async fn relocate_in_mount(
    authz: &PgAclEngine,
    router: &MountRouter,
    cfg: &MountConfig,
    node_id: &NodeId,
    caller_id: Uuid,
    to: &Relocation,
    replace: bool,
) -> Result<MountStat, DomainError> {
    let current = mount_parent_id(cfg, node_id.as_str());
    let parent = match &to.parent {
        ParentChange::Keep => None,
        ParentChange::To(Some(id)) if *id == current => None,
        ParentChange::To(Some(id)) => match router.classify(id) {
            ResolvedId::MountRoot { cfg: dest } if dest.mount_id == cfg.mount_id => {
                Some(NodeId::default())
            }
            ResolvedId::MountChild { cfg: dest, node_id } if dest.mount_id == cfg.mount_id => {
                Some(node_id)
            }
            _ => return Err(cross_boundary_err()),
        },
        ParentChange::To(None) => return Err(cross_boundary_err()),
    };
    let mount = Resource::Folder(cfg.mount_id);
    authz
        .require(Subject::User(caller_id), Permission::Update, mount)
        .await?;
    if parent.is_some() {
        authz
            .require(Subject::User(caller_id), Permission::Create, mount)
            .await?;
    }
    let stat = cfg
        .provider
        .relocate(
            node_id,
            MountRelocation {
                parent: parent.as_ref(),
                name: to.name.as_deref(),
                replace,
            },
        )
        .await?;
    let action = if parent.is_some() { "move" } else { "rename" };
    audit_mount_write(action, cfg, caller_id, stat.node_id.as_str());
    Ok(stat)
}

/// Error for a move or copy that would cross a storage backend boundary
/// (mount ↔ regular storage, or between two mounts). Forbidden in v1.
pub(crate) fn cross_boundary_err() -> DomainError {
    DomainError::operation_not_supported(
        "ExternalMount",
        "moving or copying between external mounts and regular storage is not supported",
    )
}
