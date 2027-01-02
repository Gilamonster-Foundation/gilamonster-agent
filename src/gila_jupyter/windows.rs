#![allow(unused_imports)]
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::cli::*;
use super::notebook::*;
use super::process::*;
use super::registry::*;
use super::serde_compat::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;

#[cfg(windows)]
mod windows_private {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::Path;
    use std::ptr::{addr_of, null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo, EXPLICIT_ACCESS_W, SET_ACCESS,
        SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        GetTokenInformation, SetSecurityDescriptorOwner, TokenOwner, TokenUser, ACCESS_ALLOWED_ACE,
        ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_OWNER,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FileDispositionInfo, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    };
    use windows_sys::Win32::System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Inherited standard handles remain inheritable even when Command
    /// redirects a child's stdio. Windows would copy those extra handles into
    /// the persistent server too, keeping the caller's capture pipes open
    /// after Gila exits. Command duplicates explicitly selected stdio handles
    /// for inheritance, so clearing the originals preserves intentional stdio.
    pub fn prevent_ambient_stdio_inheritance() -> io::Result<()> {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};

        for raw in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                continue;
            }
            // SAFETY: these are borrowed process standard handles. Only the
            // inheritance flag changes; none is closed or replaced. Do not
            // restore it after spawn, which would reintroduce the leak on the
            // next spawn (or race another thread spawning a child).
            if unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: this wrapper owns exactly one real kernel handle.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedLocal(*mut c_void);

    impl Drop for OwnedLocal {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: LocalFree owns buffers returned by the ACL/security APIs below.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    struct CurrentUserSid {
        // TOKEN_USER contains an interior SID pointer, so the aligned backing
        // allocation must remain alive for every ACL operation using `sid`.
        _storage: Vec<usize>,
        sid: PSID,
        _owner_storage: Vec<usize>,
        owner_sid: PSID,
    }

    fn current_user_sid() -> io::Result<CurrentUserSid> {
        let mut raw_token: HANDLE = null_mut();
        // SAFETY: output points to initialized storage; the process pseudo-handle is borrowed.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(raw_token);

        let mut required = 0u32;
        // SAFETY: the documented sizing call uses a null buffer and length zero.
        let sized =
            unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut required) };
        if sized != 0 || required == 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            return Err(io::Error::last_os_error());
        }

        let words = usize::try_from(required)
            .ok()
            .and_then(|bytes| bytes.checked_add(size_of::<usize>() - 1))
            .map(|bytes| bytes / size_of::<usize>())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "token SID size overflow"))?;
        let mut storage = vec![0usize; words];
        // SAFETY: Vec<usize> provides TOKEN_USER alignment and at least `required` bytes.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                storage.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful call initialized a TOKEN_USER at the buffer start.
        let user = unsafe { &*(storage.as_ptr().cast::<TOKEN_USER>()) };
        if user.User.Sid.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "current access token has no user SID",
            ));
        }
        let mut owner_required = 0u32;
        let owner_sized =
            unsafe { GetTokenInformation(token.0, TokenOwner, null_mut(), 0, &mut owner_required) };
        if owner_sized != 0
            || owner_required == 0
            || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
        {
            return Err(io::Error::last_os_error());
        }
        let owner_words = usize::try_from(owner_required)
            .ok()
            .and_then(|bytes| bytes.checked_add(size_of::<usize>() - 1))
            .map(|bytes| bytes / size_of::<usize>())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "token owner size overflow")
            })?;
        let mut owner_storage = vec![0usize; owner_words];
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenOwner,
                owner_storage.as_mut_ptr().cast(),
                owner_required,
                &mut owner_required,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let owner = unsafe { &*(owner_storage.as_ptr().cast::<TOKEN_OWNER>()) };
        if owner.Owner.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "current access token has no owner SID",
            ));
        }
        Ok(CurrentUserSid {
            _storage: storage,
            sid: user.User.Sid,
            _owner_storage: owner_storage,
            owner_sid: owner.Owner,
        })
    }

    fn private_acl(sid: PSID, is_directory: bool) -> io::Result<OwnedLocal> {
        let inheritance = if is_directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        };
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid.cast::<u16>(),
            },
        };
        let mut acl: *mut ACL = null_mut();
        // SAFETY: entry and its SID remain alive through this call; the returned ACL is LocalFree'd.
        let status = unsafe { SetEntriesInAclW(1, &entry, null(), &mut acl) };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        if acl.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows returned a null private ACL",
            ));
        }
        Ok(OwnedLocal(acl.cast()))
    }

    fn handle(file: &File) -> HANDLE {
        file.as_raw_handle().cast()
    }

    fn verify_current_user_owner(file: &File, user_sid: PSID, owner_sid: PSID) -> io::Result<()> {
        let mut owner: PSID = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: all output pointers are valid; descriptor is LocalFree-owned on success.
        let status = unsafe {
            GetSecurityInfo(
                handle(file),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor_owner = OwnedLocal(descriptor);
        if owner.is_null() || descriptor_owner.0.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows owner is missing",
            ));
        }
        // SAFETY: owner points into the live security descriptor.
        if unsafe { EqualSid(owner, user_sid) } == 0 && unsafe { EqualSid(owner, owner_sid) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object is not owned by the current user",
            ));
        }
        Ok(())
    }

    fn verify_private_acl(file: &File, sid: PSID, is_directory: bool) -> io::Result<()> {
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: all output pointers are valid; descriptor is LocalFree-owned on success.
        let status = unsafe {
            GetSecurityInfo(
                handle(file),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor_owner = OwnedLocal(descriptor);
        if owner.is_null() || dacl.is_null() || descriptor_owner.0.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows owner or DACL is missing",
            ));
        }
        // SAFETY: owner points into the live security descriptor.
        if unsafe { EqualSid(owner, sid) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object is not owned by the current user",
            ));
        }

        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: descriptor is valid for the lifetime of descriptor_owner.
        if unsafe { GetSecurityDescriptorControl(descriptor_owner.0, &mut control, &mut revision) }
            == 0
            || control & SE_DACL_PROTECTED == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows DACL is not protected from parent inheritance",
            ));
        }

        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: dacl belongs to descriptor_owner; info has the documented size.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
            || info.AceCount != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows DACL is not current-user-only",
            ));
        }

        let mut raw_ace: *mut c_void = null_mut();
        // SAFETY: the ACL has exactly one ACE and output storage is valid.
        if unsafe { GetAce(dacl, 0, &mut raw_ace) } == 0 || raw_ace.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce returned the first ACE; its type is checked before SID access.
        let ace = unsafe { &*(raw_ace.cast::<ACCESS_ALLOWED_ACE>()) };
        let expected_flags = if is_directory { 0x03 } else { 0 };
        if u32::from(ace.Header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || ace.Mask != FILE_ALL_ACCESS
            || ace.Header.AceFlags != expected_flags
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows DACL grants unexpected access",
            ));
        }
        let ace_sid = addr_of!(ace.SidStart).cast_mut().cast();
        // SAFETY: ACCESS_ALLOWED_ACE stores the variable-length SID at SidStart.
        if unsafe { EqualSid(ace_sid, sid) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows DACL belongs to a different user",
            ));
        }
        Ok(())
    }

    pub fn enforce_private_handle(file: &File, is_directory: bool) -> io::Result<()> {
        reject_reparse_or_wrong_type(file, is_directory)?;
        let user = current_user_sid()?;
        // Leave an object that is already private untouched. Windows passes a
        // directory's ACL on to its children, which can undo the owner of a file
        // another start is securing in it at that moment (#116).
        if verify_private_acl(file, user.sid, is_directory).is_ok() {
            return Ok(());
        }
        // Never mutate a foreign-owned object. Current owners have implicit
        // WRITE_DAC and may safely tighten their own inherited/permissive DACL.
        verify_current_user_owner(file, user.sid, user.owner_sid)?;
        let acl = private_acl(user.sid, is_directory)?;
        // SAFETY: handle is open with WRITE_DAC/WRITE_OWNER; ACL and SID remain alive through the call.
        // Argument order is (owner, group, dacl, sacl): OWNER_SECURITY_INFORMATION
        // with a NULL owner is ERROR_INVALID_PARAMETER, and no group is set.
        let status = unsafe {
            SetSecurityInfo(
                handle(file),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION
                    | OWNER_SECURITY_INFORMATION,
                user.sid,
                null_mut(),
                acl.0.cast(),
                null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        verify_private_acl(file, user.sid, is_directory)
    }

    pub fn validate_private_handle(file: &File, is_directory: bool) -> io::Result<()> {
        reject_reparse_or_wrong_type(file, is_directory)?;
        let user = current_user_sid()?;
        verify_private_acl(file, user.sid, is_directory)
    }

    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows path contains an embedded NUL",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    pub fn open_path_for_security(path: &Path, is_directory: bool) -> io::Result<File> {
        let wide = wide_path(path)?;
        let flags = FILE_FLAG_OPEN_REPARSE_POINT
            | if is_directory {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            };
        // SAFETY: wide is NUL-terminated and the returned handle is uniquely transferred to File.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a newly owned handle and File closes it exactly once.
        let file = unsafe { File::from_raw_handle(raw.cast()) };
        reject_reparse_or_wrong_type(&file, is_directory)?;
        Ok(file)
    }

    /// Open the exact non-reparse object for deletion while denying delete
    /// sharing. Callers can validate its 128-bit identity and then delete this
    /// handle itself, so a same-path replacement is never the deletion target.
    pub fn open_path_for_delete(path: &Path, is_directory: bool) -> io::Result<File> {
        let wide = wide_path(path)?;
        let flags = FILE_FLAG_OPEN_REPARSE_POINT
            | if is_directory {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            };
        // SAFETY: wide is NUL-terminated and the returned handle is uniquely transferred to File.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL | DELETE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a newly owned handle and File closes it exactly once.
        let file = unsafe { File::from_raw_handle(raw.cast()) };
        reject_reparse_or_wrong_type(&file, is_directory)?;
        Ok(file)
    }

    /// Pin a managed directory against rename/delete while its descendants
    /// are validated through their paths. Foreign ownership is never taken:
    /// the ordinary private-ACL validation rejects it instead.
    pub fn pin_directory_for_cleanup(path: &Path) -> io::Result<File> {
        let wide = wide_path(path)?;
        // SAFETY: wide is NUL-terminated and the returned handle is uniquely transferred to File.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a newly owned handle and File closes it exactly once.
        let file = unsafe { File::from_raw_handle(raw.cast()) };
        reject_reparse_or_wrong_type(&file, true)?;
        validate_private_handle(&file, true)?;
        Ok(file)
    }

    pub fn delete_open_path(file: &File) -> io::Result<()> {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `file` is a live handle opened with DELETE access and the
        // disposition buffer has the exact documented layout and size.
        if unsafe {
            SetFileInformationByHandle(
                handle(file),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn enforce_private_path(path: &Path, is_directory: bool) -> io::Result<File> {
        let file = open_path_for_security(path, is_directory)?;
        enforce_private_handle(&file, is_directory)?;
        Ok(file)
    }

    pub fn create_private_directory(path: &Path) -> io::Result<()> {
        let user = current_user_sid()?;
        let acl = private_acl(user.sid, true)?;
        // SAFETY: SECURITY_DESCRIPTOR is initialized before use and borrows the live ACL.
        let mut descriptor: SECURITY_DESCRIPTOR = unsafe { zeroed() };
        if unsafe {
            windows_sys::Win32::Security::InitializeSecurityDescriptor(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                SECURITY_DESCRIPTOR_REVISION,
            )
        } == 0
            || unsafe {
                windows_sys::Win32::Security::SetSecurityDescriptorDacl(
                    (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                    1,
                    acl.0.cast(),
                    0,
                )
            } == 0
            || unsafe {
                SetSecurityDescriptorOwner(
                    (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                    user.sid,
                    0,
                )
            } == 0
            || unsafe {
                windows_sys::Win32::Security::SetSecurityDescriptorControl(
                    (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                    SE_DACL_PROTECTED,
                    SE_DACL_PROTECTED,
                )
            } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: 0,
        };
        let wide = wide_path(path)?;
        // SAFETY: path and security descriptor remain live for the duration of the call.
        if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = enforce_private_path(path, true)?;
        Ok(())
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct FileIdentity {
        volume: u64,
        id: [u8; 16],
    }

    pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
        let mut info = FILE_ID_INFO::default();
        // SAFETY: info points to initialized, correctly sized output storage.
        if unsafe {
            GetFileInformationByHandleEx(
                handle(file),
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(FileIdentity {
            volume: info.VolumeSerialNumber,
            id: info.FileId.Identifier,
        })
    }

    pub fn reject_reparse_or_wrong_type(file: &File, is_directory: bool) -> io::Result<()> {
        // BY_HANDLE_FILE_INFORMATION is used for attributes; FILE_ID_INFO above
        // supplies the 128-bit replacement identity.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // SAFETY: info points to valid output storage for this live handle.
        if unsafe { GetFileInformationByHandle(handle(file), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows reparse points are not accepted for private state",
            ));
        }
        let actual_directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        if actual_directory != is_directory {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private state path has the wrong Windows file type",
            ));
        }
        Ok(())
    }
}
