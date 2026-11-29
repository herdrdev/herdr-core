//! A core or holder started from an elevated SSH login runs unelevated.
//!
//! Windows' OpenSSH gives an administrator's login the full token: UAC filters
//! only interactive logons, and that token has no filtered twin. A core started
//! from it would label its pipe High, and the same user's desktop could not
//! reach it until it was stopped elevated. Right after a restart, before anyone
//! has logged in, that is the first thing a phone connecting over SSH does. So
//! such a start runs on the token UAC would have given instead.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Threading::*;

/// The token to start a core or holder with: an unelevated copy of ours when
/// we run elevated from an SSH login, none (start as we are) otherwise.
pub fn ssh_start_token() -> io::Result<Option<OwnedHandle>> {
    if !super::SSH_LOGIN.iter().any(|key| std::env::var_os(key).is_some()) || !unsafe { elevated()? } {
        return Ok(None);
    }
    unsafe { unelevated() }.map(Some)
}

unsafe fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token.cast()) })
}

unsafe fn elevated() -> io::Result<bool> {
    unsafe {
        let token = own_token(TOKEN_QUERY)?;
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let mut n = 0;
        if GetTokenInformation(
            token.as_raw_handle() as HANDLE,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(elevation.TokenIsElevated != 0)
    }
}

/// A SID from its string form, freed with `LocalFree` when dropped.
struct Sid(PSID);

impl Sid {
    fn new(text: &str) -> io::Result<Sid> {
        let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let mut sid = null_mut();
        if unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Sid(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// Our token as UAC would have filtered it: Administrators and "local account
/// and member of Administrators" deny-only, the fewest privileges, Medium
/// integrity, owned by and open to the user. Windows reports it as not
/// elevated, so the core labels its pipe Medium. A Safer "normal user" token
/// would still report elevated, and the core's High label then fails.
unsafe fn unelevated() -> io::Result<OwnedHandle> {
    unsafe {
        let own = own_token(TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT)?;
        let administrators = Sid::new("S-1-5-32-544")?;
        let local_administrator = Sid::new("S-1-5-114")?;
        let deny = [
            SID_AND_ATTRIBUTES { Sid: administrators.0, Attributes: 0 },
            SID_AND_ATTRIBUTES { Sid: local_administrator.0, Attributes: 0 },
        ];
        let mut token = null_mut();
        if CreateRestrictedToken(
            own.as_raw_handle() as HANDLE,
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN,
            deny.len() as u32,
            deny.as_ptr(),
            0,
            null_mut(),
            0,
            null_mut(),
            &mut token,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token.cast());
        let handle = token.as_raw_handle() as HANDLE;
        let set = |class, info: *const std::ffi::c_void, len: usize| {
            if SetTokenInformation(handle, class, info, len as u32) == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        };

        let medium = Sid::new("S-1-16-8192")?;
        // SE_GROUP_INTEGRITY, in a windows-sys module this crate doesn't otherwise need.
        let label = TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: medium.0, Attributes: 0x20 } };
        set(
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() + GetLengthSid(medium.0) as usize,
        )?;

        // Left as they are, objects the core makes would be owned by
        // Administrators, which the token now has deny-only.
        let mut n = 0;
        GetTokenInformation(handle, TokenUser, null_mut(), 0, &mut n);
        let mut user = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(handle, TokenUser, user.as_mut_ptr().cast(), n, &mut n) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let owner = TOKEN_OWNER { Owner: user };
        set(TokenOwner, (&raw const owner).cast(), size_of::<TOKEN_OWNER>())?;

        let mut text = null_mut();
        if ConvertSidToStringSidW(user, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user_text = String::from_utf16_lossy(std::slice::from_raw_parts(
            text,
            (0..).take_while(|&i| *text.add(i) != 0).count(),
        ));
        LocalFree(text.cast());
        let sddl: Vec<u16> = format!("D:(A;;GA;;;SY)(A;;GA;;;{user_text})").encode_utf16().chain(Some(0)).collect();
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let (mut present, mut dacl, mut defaulted) = (0, null_mut(), 0);
        let got = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
        let result = if got == 0 {
            Err(io::Error::last_os_error())
        } else {
            let default = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
            set(TokenDefaultDacl, (&raw const default).cast(), size_of::<TOKEN_DEFAULT_DACL>())
        };
        LocalFree(sd);
        result?;
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The made token is what Herdr asks of an unelevated core: not
    /// elevated, Medium integrity. The test process may itself run elevated
    /// (CI's Windows runners do), which is what makes this the real check.
    #[test]
    fn the_ssh_start_token_is_not_elevated_and_medium() {
        let token = unsafe { unelevated() }.unwrap();
        let handle = token.as_raw_handle() as HANDLE;
        unsafe {
            let mut elevation: TOKEN_ELEVATION = zeroed();
            let mut n = 0;
            assert_ne!(
                GetTokenInformation(
                    handle,
                    TokenElevation,
                    (&raw mut elevation).cast(),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut n
                ),
                0
            );
            assert_eq!(elevation.TokenIsElevated, 0, "the token still reports elevated");
            GetTokenInformation(handle, TokenIntegrityLevel, null_mut(), 0, &mut n);
            let mut label = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
            assert_ne!(GetTokenInformation(handle, TokenIntegrityLevel, label.as_mut_ptr().cast(), n, &mut n), 0);
            let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let rid = *GetSidSubAuthority(sid, *GetSidSubAuthorityCount(sid) as u32 - 1);
            assert_eq!(rid, 0x2000, "integrity is not Medium (SECURITY_MANDATORY_MEDIUM_RID)");
        }
    }
}
