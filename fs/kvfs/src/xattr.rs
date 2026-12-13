// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Extended-attribute names, flags, and generic VFS policy.

use alloc::vec::Vec;

use kcred::Cred;
use kerrno::LinuxError;

use crate::{
    Dentry, FileCapabilityState, NodePermission, NodeType, Path, Permission, VfsError, VfsInode,
    VfsResult,
};

/// Publishes an absence only when no capability operation overtook the
/// snapshot taken before the backend removal. A losing update degrades to
/// `Unknown` so the next revocation re-reads the store instead of trusting a
/// stale `Absent`.
fn publish_capability_removal(inode: &VfsInode, observed: u64) {
    if !inode.try_mark_file_capability(observed, FileCapabilityState::Absent) {
        inode.mark_file_capability(FileCapabilityState::Unknown);
    }
}

/// Maximum byte length of a Linux extended-attribute name, excluding NUL.
pub const XATTR_NAME_MAX: usize = 255;

const USER_PREFIX: &[u8] = b"user.";
const TRUSTED_PREFIX: &[u8] = b"trusted.";
const SECURITY_PREFIX: &[u8] = b"security.";
const SYSTEM_PREFIX: &[u8] = b"system.";
const POSIX_ACL_ACCESS: &[u8] = b"system.posix_acl_access";
const POSIX_ACL_DEFAULT: &[u8] = b"system.posix_acl_default";

/// The `security.selinux` extended-attribute name carrying a file's SELinux
/// label. The SELinux personality maps an absent value to the unlabeled context.
pub const SECURITY_SELINUX_XATTR: &[u8] = b"security.selinux";

/// Reads a file's `security.selinux` label without caller-policy checks.
///
/// Returns `None` when the attribute is absent or unreadable; the exec path
/// hands the bytes to the SELinux personality, which owns the label rules.
pub fn security_selinux_xattr(path: &Path) -> Option<Vec<u8>> {
    let name = XattrName::new(SECURITY_SELINUX_XATTR.to_vec()).ok()?;
    path.get_xattr_unchecked(&name).ok()
}

/// POSIX ACL attributes are rejected until KVFS parses, enforces and applies
/// the ACL mask; a stored-but-ignored ACL would silently misrepresent access.
fn is_posix_acl_name(name: &[u8]) -> bool {
    name == POSIX_ACL_ACCESS || name == POSIX_ACL_DEFAULT
}

bitflags::bitflags! {
    /// Creation policy for an extended-attribute update.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct XattrSetFlags: u32 {
        /// Fail with `EEXIST` when the attribute already exists.
        const CREATE = 1;
        /// Fail with `ENODATA` when the attribute does not exist.
        const REPLACE = 2;
    }
}

/// A validated, kernel-owned extended-attribute name.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct XattrName(Vec<u8>);

impl XattrName {
    /// Validates and takes ownership of a complete xattr name.
    ///
    /// The name includes its namespace prefix and must be nonempty, contain no
    /// embedded NUL, and fit the Linux `XATTR_NAME_MAX` limit.
    pub fn new(name: Vec<u8>) -> VfsResult<Self> {
        if name.is_empty() || name.len() > XATTR_NAME_MAX || name.contains(&0) {
            return Err(VfsError::from(LinuxError::ERANGE));
        }
        Ok(Self(name))
    }

    /// Returns the complete xattr name, including its namespace prefix.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// A validated borrowed xattr name, optionally split into two byte slices.
///
/// The split form lets filesystem bridges add a namespace prefix without
/// allocating a temporary complete name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XattrNameRef<'a> {
    first: &'a [u8],
    second: &'a [u8],
}

impl<'a> XattrNameRef<'a> {
    /// Validates a borrowed complete xattr name.
    pub fn new(name: &'a [u8]) -> VfsResult<Self> {
        Self::from_parts(name, &[])
    }

    /// Validates a borrowed xattr name assembled from two adjacent parts.
    pub fn from_parts(first: &'a [u8], second: &'a [u8]) -> VfsResult<Self> {
        let len = first
            .len()
            .checked_add(second.len())
            .ok_or_else(|| VfsError::from(LinuxError::ERANGE))?;
        if len == 0 || len > XATTR_NAME_MAX || first.contains(&0) || second.contains(&0) {
            return Err(VfsError::from(LinuxError::ERANGE));
        }
        Ok(Self { first, second })
    }

    /// Returns the complete encoded length, excluding the trailing NUL.
    pub const fn encoded_len(self) -> usize {
        self.first.len() + self.second.len()
    }

    /// Appends the complete name to an output buffer.
    pub fn append_to(self, output: &mut Vec<u8>) {
        output.extend_from_slice(self.first);
        output.extend_from_slice(self.second);
    }

    fn starts_with(self, prefix: &[u8]) -> bool {
        if self.first.len() >= prefix.len() {
            self.first.starts_with(prefix)
        } else {
            prefix.starts_with(self.first) && self.second.starts_with(&prefix[self.first.len()..])
        }
    }

    fn is_trusted(self) -> bool {
        self.starts_with(TRUSTED_PREFIX)
    }

    fn is_posix_acl(self) -> bool {
        self.equals(POSIX_ACL_ACCESS) || self.equals(POSIX_ACL_DEFAULT)
    }

    fn equals(self, name: &[u8]) -> bool {
        self.encoded_len() == name.len()
            && name.starts_with(self.first)
            && &name[self.first.len()..] == self.second
    }
}

/// Receives borrowed complete xattr names from an inode implementation.
pub trait XattrNameSink {
    /// Consumes one name before its borrowed storage is released.
    ///
    /// # Errors
    ///
    /// Returns an error when the consumer cannot accept the name.
    fn emit(&mut self, name: XattrNameRef<'_>) -> VfsResult<()>;
}

struct CredentialFilteringSink<'a> {
    inner: &'a mut dyn XattrNameSink,
    can_read_trusted: bool,
}

impl XattrNameSink for CredentialFilteringSink<'_> {
    fn emit(&mut self, name: XattrNameRef<'_>) -> VfsResult<()> {
        if name.is_posix_acl() || (!self.can_read_trusted && name.is_trusted()) {
            return Ok(());
        }
        self.inner.emit(name)
    }
}

#[derive(Clone, Copy)]
enum XattrAccess {
    Read,
    Write,
}

impl XattrAccess {
    const fn permission(self) -> Permission {
        match self {
            Self::Read => Permission::MAY_READ,
            Self::Write => Permission::MAY_WRITE,
        }
    }

    fn namespace_error(self) -> VfsError {
        match self {
            Self::Read => VfsError::from(LinuxError::ENODATA),
            Self::Write => VfsError::OperationNotPermitted,
        }
    }
}

fn check_xattr_permission(
    inode: &VfsInode,
    name: &XattrName,
    access: XattrAccess,
    cred: &Cred,
) -> VfsResult<()> {
    // SELinux (or any installed access sink) decides first; a denial is EACCES.
    // Permissive/no-sink always allows, so this never denies by default.
    if !crate::security::xattr_access(inode, name, matches!(access, XattrAccess::Write)) {
        return Err(VfsError::PermissionDenied);
    }
    if matches!(access, XattrAccess::Write)
        && inode
            .flags()
            .intersects(crate::NodeFlags::IMMUTABLE | crate::NodeFlags::APPEND_ONLY)
    {
        return Err(VfsError::OperationNotPermitted);
    }

    let name = name.as_bytes();

    // POSIX ACLs are stored but not yet enforced by KVFS permission checks.
    // Rejecting them (a kernel without `CONFIG_EXT4_FS_POSIX_ACL`) breaks
    // Android: vold's `SetDefaultAcl` on /data/media/<user> fails, user
    // storage preparation aborts, and PackageManager then destroys every
    // app's data directory. Linux `posix_acl_xattr_set` requires the inode
    // owner or `CAP_FOWNER` for writes.
    if is_posix_acl_name(name) {
        if matches!(access, XattrAccess::Write) {
            let metadata = inode.metadata();
            if cred.fsuid() != metadata.uid
                && !crate::permission::capable_wrt_inode_uidgid(
                    cred,
                    &inode
                        .super_block()
                        .map(|super_block| super_block.user_ns())
                        .unwrap_or_else(|_| kcred::initial_user_namespace()),
                    &metadata,
                    kcred::CAP_FOWNER,
                )
            {
                return Err(VfsError::OperationNotPermitted);
            }
        }
        return Ok(());
    }

    // Linux delegates security.* authorization to LSM hooks. Until KVFS has
    // that hook boundary, require `CAP_SYS_ADMIN` for mutations instead of
    // letting a caller without that authority forge security data. The
    // file-capability attribute is the exception: Linux gates
    // `security.capability` on effective `CAP_SETFCAP`, so packaging tools can
    // manage file capabilities without `CAP_SYS_ADMIN`.
    if name.starts_with(SECURITY_PREFIX) {
        if matches!(access, XattrAccess::Write)
            && name == kcred::SECURITY_CAPABILITY_XATTR.as_bytes()
        {
            return if cred.has_cap(kcred::CAP_SETFCAP) {
                Ok(())
            } else {
                Err(VfsError::OperationNotPermitted)
            };
        }
        return if matches!(access, XattrAccess::Write) && !cred.has_sys_admin() {
            Err(VfsError::OperationNotPermitted)
        } else {
            Ok(())
        };
    }

    // Linux leaves the remaining system.* authorization to the filesystem
    // instead of applying generic inode DAC here. POSIX ACL names were
    // handled above.
    if name.starts_with(SYSTEM_PREFIX) {
        return Ok(());
    }

    if name.starts_with(TRUSTED_PREFIX) {
        return if cred.has_sys_admin() {
            Ok(())
        } else {
            Err(access.namespace_error())
        };
    }

    if name.starts_with(USER_PREFIX) {
        match inode.node_type() {
            NodeType::RegularFile | NodeType::Socket => {}
            NodeType::Directory => {
                let metadata = inode.metadata();
                if matches!(access, XattrAccess::Write)
                    && metadata.mode.permission().contains(NodePermission::STICKY)
                    && cred.fsuid() != metadata.uid
                    && !crate::permission::capable_wrt_inode_uidgid(
                        cred,
                        &inode
                            .super_block()
                            .map(|super_block| super_block.user_ns())
                            .unwrap_or_else(|_| kcred::initial_user_namespace()),
                        &metadata,
                        kcred::CAP_FOWNER,
                    )
                {
                    return Err(VfsError::OperationNotPermitted);
                }
            }
            _ => return Err(access.namespace_error()),
        }
    }

    inode.permission(access.permission(), cred)
}

/// Reads an xattr, substituting the SELinux initial label for an absent
/// `security.selinux` while a personality is active. Linux initializes every
/// inode with its initial SID, so `getxattr(security.selinux)` never reports
/// `ENODATA` under SELinux; restorecon relies on `lgetfilecon` returning a
/// context before it issues `lsetfilecon`.
fn read_xattr_with_initial_label(
    inode: &VfsInode,
    dentry: &Dentry,
    name: &XattrName,
) -> VfsResult<Vec<u8>> {
    match inode.get_xattr(dentry, name) {
        Ok(value) => Ok(value),
        Err(error)
            if name.as_bytes() == SECURITY_SELINUX_XATTR
                && error == VfsError::from(LinuxError::ENODATA) =>
        {
            crate::security::initial_selinux_label().ok_or(error)
        }
        Err(error) => Err(error),
    }
}

impl Path {
    /// Reads one extended attribute after applying namespace and inode policy.
    pub fn get_xattr(&self, name: &XattrName, cred: &Cred) -> VfsResult<Vec<u8>> {
        let inode = self.inode();
        check_xattr_permission(&inode, name, XattrAccess::Read, cred)?;
        if is_posix_acl_name(name.as_bytes()) {
            // POSIX ACLs are accepted but not stored (see `set_xattr`).
            return Err(VfsError::from(LinuxError::ENODATA));
        }
        let value = read_xattr_with_initial_label(&inode, self.dentry(), name)?;
        if name.as_bytes() == SECURITY_SELINUX_XATTR {
            crate::security::note_selinux_label(inode.inode(), Some(&value));
        }
        Ok(value)
    }

    /// Streams complete names of extended attributes visible to `cred`.
    ///
    /// `trusted.*` names are filtered before reaching `sink` unless `cred`
    /// holds effective `CAP_SYS_ADMIN`.
    pub fn list_xattrs(&self, cred: &Cred, sink: &mut dyn XattrNameSink) -> VfsResult<()> {
        let inode = self.inode();
        let mut filtering_sink = CredentialFilteringSink {
            inner: sink,
            can_read_trusted: cred.has_sys_admin(),
        };
        inode.list_xattrs(self.dentry(), &mut filtering_sink)
    }

    /// Creates or replaces one extended attribute.
    ///
    /// Mutating `security.*` requires effective `CAP_SYS_ADMIN` until KVFS has
    /// an LSM authorization hook.
    pub fn set_xattr(
        &self,
        name: &XattrName,
        value: &[u8],
        flags: XattrSetFlags,
        cred: &Cred,
    ) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        let inode = self.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        let _data_guard = inode.lock_data();
        check_xattr_permission(&inode, name, XattrAccess::Write, cred)?;
        if is_posix_acl_name(name.as_bytes()) {
            // Bring-up: POSIX ACLs are accepted (owner/CAP_FOWNER checked
            // above) but neither stored nor enforced. ext4 keeps ACLs in its
            // own on-disk format, so storing the wire blob raw would write
            // data Linux cannot read; dropping it keeps the image clean while
            // letting vold's `SetDefaultAcl` succeed.
            return Ok(());
        }
        // A file-capability attribute that does not decode is rejected here, so
        // the exec path never has to distinguish "no capabilities" from
        // "corrupt capabilities" once the value is stored.
        if name.as_bytes() == kcred::SECURITY_CAPABILITY_XATTR.as_bytes() {
            kcred::FileCapabilities::validate_for_write(value).map_err(|error| {
                if error == VfsError::OperationNotPermitted {
                    VfsError::OperationNotPermitted
                } else {
                    VfsError::InvalidInput
                }
            })?;
        }
        let result = inode.set_xattr(self.dentry(), name, value, flags);
        if result.is_ok() {
            inode.mark_extended_attributes();
            if name.as_bytes() == kcred::SECURITY_CAPABILITY_XATTR.as_bytes() {
                inode.mark_file_capability(crate::FileCapabilityState::Present);
            }
            if name.as_bytes() == SECURITY_SELINUX_XATTR {
                crate::security::note_selinux_label(inode.inode(), Some(value));
            }
        }
        result
    }

    /// Removes one extended attribute.
    ///
    /// Removing `security.*` requires effective `CAP_SYS_ADMIN` until KVFS has
    /// an LSM authorization hook.
    pub fn remove_xattr(&self, name: &XattrName, cred: &Cred) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        let inode = self.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        let _data_guard = inode.lock_data();
        check_xattr_permission(&inode, name, XattrAccess::Write, cred)?;
        if is_posix_acl_name(name.as_bytes()) {
            return Err(VfsError::from(LinuxError::ENODATA));
        }
        let observed = inode.file_capability_snapshot();
        let result = inode.remove_xattr(self.dentry(), name);
        if result.is_ok() && name.as_bytes() == kcred::SECURITY_CAPABILITY_XATTR.as_bytes() {
            publish_capability_removal(&inode, observed);
        }
        if result.is_ok() && name.as_bytes() == SECURITY_SELINUX_XATTR {
            crate::security::note_selinux_label(inode.inode(), None);
        }
        result
    }

    /// Reads one extended attribute without the caller-policy checks.
    ///
    /// Trusted kernel paths use this for attributes whose namespace policy
    /// would demand authority the operation does not require, as Linux's
    /// `vfs_getxattr_alloc()` does for `get_vfs_caps_from_disk()`: the
    /// executing task may hold no capability at all.
    pub fn get_xattr_unchecked(&self, name: &XattrName) -> VfsResult<Vec<u8>> {
        let inode = self.inode();
        let value = read_xattr_with_initial_label(&inode, self.dentry(), name)?;
        if name.as_bytes() == SECURITY_SELINUX_XATTR {
            crate::security::note_selinux_label(inode.inode(), Some(&value));
        }
        Ok(value)
    }

    /// Removes one extended attribute without the caller-policy checks.
    ///
    /// This backs kernel-initiated removals such as
    /// `security_inode_killpriv()`, which Linux performs on behalf of the
    /// kernel rather than the caller. The caller must hold the superblock
    /// write admission.
    ///
    /// It deliberately does not take the inode data lock: the write path calls
    /// it while a filesystem writeback may already hold its superblock lock,
    /// and nesting the data lock under that order inverts the writeback lock
    /// order. The backend serializes the attribute update itself. The caller
    /// must hold the inode lock.
    pub fn remove_xattr_unchecked(&self, name: &XattrName) -> VfsResult<()> {
        let inode = self.inode();
        let observed = inode.file_capability_snapshot();
        let result = inode.remove_xattr(self.dentry(), name);
        if result.is_ok() && name.as_bytes() == kcred::SECURITY_CAPABILITY_XATTR.as_bytes() {
            publish_capability_removal(&inode, observed);
        }
        if result.is_ok() && name.as_bytes() == SECURITY_SELINUX_XATTR {
            crate::security::note_selinux_label(inode.inode(), None);
        }
        result
    }
}

unittest::path_mod_test!(tests, "../ut-tests/xattr.rs");
