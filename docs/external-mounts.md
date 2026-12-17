# External mounts

External mounts expose files from a provider such as a host directory inside an
OxiCloud drive. Enable the feature with `OXICLOUD_ENABLE_EXTERNAL_MOUNTS=true`,
then configure mounts from **Administration > External Mounts**.

Each mount must be attached to a drive. The mount-root is a normal folder in
that drive, and access to all provider content is inherited from the drive's
membership and roles:

- a mount in a personal drive is visible only to that drive's owner;
- a mount in a shared drive is visible to members who can read the drive;
- mutations additionally require the corresponding drive permission and are
  always rejected when the mount is configured as read-only.

Removing a mount deletes only its OxiCloud mount-root and configuration. It does
not delete the provider's root directory. Deleting files or folders *inside* a
writable mount is permanent because external mounts do not use OxiCloud trash.

Mounts created before drive selection was introduced remain attached to their
existing drive, normally the configuring administrator's personal drive. To
make one available through a shared drive, remove it and recreate it with that
shared drive selected; removing the old mount does not remove host content.

## Moving and renaming

Renaming or moving a file or folder inside a mount never replaces another one:
a taken name is refused (409). Only a WebDAV `MOVE` replaces its destination,
unless the client sends `Overwrite: F` (412). The replaced item is then gone
for good, because mounts have no trash.

On Linux and macOS the host file system itself refuses a taken name. Where it
cannot do that (NFS, for one), OxiCloud looks first and renames second, and a
file that another program creates in between can be replaced.

When a folder is replaced, or replaces something, the two trade places in one
step and the old one is removed afterwards. Where the file system cannot do
that, the old entry is renamed to `.oxicloud-replaced-<id>` beside it until the
new one is in. Such an entry is only left behind when the server stops at that
moment or the removal fails (the log names it), and it can be renamed back or
deleted.

Moving between a mount and the regular storage, and copying from, to or inside
a mount, is not supported (405) and leaves everything as it is.
