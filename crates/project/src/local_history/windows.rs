use std::{
    fs::File,
    io,
    mem::{offset_of, size_of, size_of_val},
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    ptr::{addr_of, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation, INHERIT_ONLY_ACE,
        IsValidAcl, IsValidSid, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo returns one LocalAlloc buffer. Owner and DACL
        // are borrowed pointers into it and never outlive this guard.
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Refuse to persist source in a directory that inherited access for other
/// users. Checking the handle also covers private temporary files before data
/// is written. A missing DACL grants unrestricted access on Windows.
pub(super) fn private(handle: &File) -> io::Result<bool> {
    let mut token = null_mut();
    let mut length = 0;
    // Windows SIDs have at most 15 sub-authorities. Use pointer-aligned storage
    // for both TOKEN_USER and its embedded SID, and fail if the API needs more.
    let mut storage = [0usize; 64];
    let mut owner = null_mut();
    let mut acl = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: Both queried handles stay open. The system populates all pointers
    // and byte counts. Each variable-length ACE is checked before accessing its SID.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            size_of_val(&storage) as u32,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if (length as usize) < size_of::<TOKEN_USER>() {
            return Ok(false);
        }
        let user = (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let status = GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _descriptor = Descriptor(descriptor);
        if owner.is_null()
            || acl.is_null()
            || IsValidAcl(acl) == 0
            || IsValidSid(owner) == 0
            || EqualSid(owner, user) == 0
        {
            return Ok(false);
        }
        for index in 0..u32::from((*acl).AceCount) {
            let mut entry = null_mut();
            if GetAce(acl, index, &mut entry) == 0 {
                return Err(io::Error::last_os_error());
            }
            if entry.is_null() {
                return Ok(false);
            }
            let header = entry.cast::<ACE_HEADER>().read_unaligned();
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            let size = usize::from(header.AceSize);
            let start = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE || size < start + 8 {
                return Ok(false);
            }
            let sid = addr_of!((*entry.cast::<ACCESS_ALLOWED_ACE>()).SidStart)
                .cast_mut()
                .cast::<u8>();
            let sub_authorities = usize::from(*sid.add(1));
            if size < start + 8 + sub_authorities * 4
                || IsValidSid(sid.cast()) == 0
                || !(EqualSid(sid.cast(), user) != 0
                    || IsWellKnownSid(sid.cast(), WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid.cast(), WinBuiltinAdministratorsSid) != 0)
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
