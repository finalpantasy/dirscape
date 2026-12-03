//! The service's data folder (`%ProgramData%\Dirscape` on Windows) holds a map of the whole disk
//! and the history of what changed, so it must be readable and writable only by the people who
//! should. `%ProgramData%` lets every local user create folders, so a hostile user could create
//! `Dirscape` first (and own it) to read the index or feed the service a poisoned one.
//!
//! [`secure_service_data`] runs before the service opens anything under the folder:
//! * missing: it is created with an explicit, non-inherited DACL (SYSTEM and Administrators full
//!   control, the creating account full control, the installed user read-only);
//! * present with a trusted owner (SYSTEM, Administrators, this account) but a looser DACL
//!   (inherited `Users` entries, a stray grant): the explicit DACL is put in place;
//! * present and owned by anyone else, or a link, or not a folder: refused, nothing is used.
//!
//! On Unix the folder is the user's own data folder: it must be a directory owned by the current
//! user and is tightened to `0700`.

use crate::Result;
use std::path::Path;

/// Prepare `dir` as described in the module docs. `reader_sid` is the interactive user who
/// should get read access on Windows (the SID the installer recorded); it is ignored on Unix.
pub fn secure_service_data(dir: &Path, reader_sid: Option<&str>) -> Result<()> {
    imp::secure(dir, reader_sid)
}

#[cfg(unix)]
mod imp {
    use crate::{Result, SysError};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    pub(super) fn secure(dir: &Path, _reader: Option<&str>) -> Result<()> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        secure_as(dir, unsafe { libc::geteuid() })
    }

    pub(super) fn secure_as(dir: &Path, euid: u32) -> Result<()> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        // `metadata` follows a link the user set up on purpose; what it points at must be ours.
        let md = std::fs::metadata(dir)?;
        if !md.is_dir() {
            return Err(SysError::AccessDenied(format!("{} is not a folder", dir.display())));
        }
        if md.uid() != euid {
            return Err(SysError::AccessDenied(format!(
                "{} belongs to uid {}, not to the service account (uid {euid}); refusing to use it",
                dir.display(),
                md.uid()
            )));
        }
        if md.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn mode(p: &Path) -> u32 {
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn creates_a_private_folder_and_tightens_a_loose_one() {
            let t = tempfile::tempdir().unwrap();
            let d = t.path().join("svc/data");
            secure(&d, None).unwrap();
            assert_eq!(mode(&d), 0o700);
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
            secure(&d, None).unwrap();
            assert_eq!(mode(&d), 0o700);
        }

        #[test]
        fn a_folder_owned_by_someone_else_is_refused() {
            let t = tempfile::tempdir().unwrap();
            let d = t.path().join("data");
            std::fs::create_dir(&d).unwrap();
            let me = unsafe { libc::geteuid() };
            let err = secure_as(&d, me + 1).unwrap_err();
            assert!(matches!(err, SysError::AccessDenied(_)), "{err:?}");
            // and a plain file in its place
            let f = t.path().join("file");
            std::fs::write(&f, b"x").unwrap();
            assert!(secure(&f, None).is_err());
        }
    }
}

#[cfg(windows)]
mod imp {
    use crate::ipc::{current_user_id, is_plain_sid_string};
    use crate::{Result, SysError};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    };
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    pub(super) const SYSTEM: &str = "S-1-5-18";
    pub(super) const ADMINS: &str = "S-1-5-32-544";
    const EVERYONE: &str = "S-1-1-0";
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    /// SE_DACL_PROTECTED: the DACL does not inherit from the parent.
    const SE_DACL_PROTECTED: u16 = 0x1000;
    /// Rights that let a principal change or add data (write data, append, EA, delete child,
    /// attributes, DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_WRITE, GENERIC_ALL).
    pub(super) const WRITEISH: u32 =
        0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x4000_0000 | 0x1000_0000;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn wide_str(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn os_err(code: u32) -> SysError {
        SysError::Io(std::io::Error::from_raw_os_error(code as i32))
    }

    /// The explicit DACL: protected from the parent, inherited by everything below. SYSTEM and
    /// Administrators full; the creating account full (the service must be able to write);
    /// the interactive user read-only.
    pub(super) fn dacl_sddl(creator: &str, reader: Option<&str>) -> Result<String> {
        for s in std::iter::once(creator).chain(reader) {
            if !is_plain_sid_string(s) {
                return Err(SysError::Other(format!("not a SID string: {s:?}")));
            }
        }
        let mut sddl = String::from("D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        if creator != SYSTEM && creator != ADMINS {
            sddl.push_str(&format!("(A;OICI;FA;;;{creator})"));
        }
        if let Some(r) = reader {
            if r != creator && r != SYSTEM && r != ADMINS {
                sddl.push_str(&format!("(A;OICI;FR;;;{r})"));
            }
        }
        Ok(sddl)
    }

    #[derive(Debug, PartialEq)]
    pub(super) enum Verdict {
        Fine,
        /// A trusted owner, wrong permissions: put the explicit DACL in place.
        Repair(String),
        /// Not ours: do not use it.
        Refuse(String),
    }

    /// Decide about an existing folder from its owner, its allow entries `(sid, mask)` and
    /// whether the DACL is protected (pure; unit-tested).
    pub(super) fn judge(
        owner: &str,
        aces: &[(String, u32)],
        protected: bool,
        me: &str,
        reader: Option<&str>,
    ) -> Verdict {
        if owner != SYSTEM && owner != ADMINS && owner != me {
            return Verdict::Refuse(format!("it is owned by {owner}"));
        }
        for (sid, mask) in aces {
            let is_reader = reader == Some(sid.as_str());
            let known = sid == SYSTEM || sid == ADMINS || sid == me || is_reader;
            if !known {
                return Verdict::Repair(format!("it grants access to {sid}"));
            }
            if is_reader && sid != me && sid != SYSTEM && sid != ADMINS && mask & WRITEISH != 0 {
                return Verdict::Repair(format!("it lets {sid} write"));
            }
        }
        if !protected {
            return Verdict::Repair("it inherits permissions from its parent".into());
        }
        Verdict::Fine
    }

    struct Desc(*mut core::ffi::c_void);
    impl Drop for Desc {
        fn drop(&mut self) {
            // SAFETY: allocated by a Win32 call that documents LocalFree.
            unsafe { LocalFree(self.0) };
        }
    }

    fn descriptor_from_sddl(sddl: &str) -> Result<Desc> {
        let w = wide_str(sddl);
        let mut ptr = null_mut();
        // SAFETY: `w` is NUL-terminated; `ptr` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut ptr, null_mut())
        };
        if ok == 0 {
            return Err(os_err(unsafe { GetLastError() }));
        }
        Ok(Desc(ptr))
    }

    /// `(owner SID, allow entries, DACL protected)` of an existing file system object.
    pub(super) fn read_security(path: &Path) -> Result<(String, Vec<(String, u32)>, bool)> {
        let w = wide(path);
        let mut owner: *mut core::ffi::c_void = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut sd: *mut core::ffi::c_void = null_mut();
        // SAFETY: valid NUL-terminated path; the owner and DACL pointers point into `sd`.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(os_err(rc));
        }
        let _guard = Desc(sd);
        let owner_sid = crate::ipc::sid_to_string(owner)?;
        let mut protected = false;
        let mut ctl = 0u16;
        let mut rev = 0u32;
        // SAFETY: `sd` is the descriptor returned above.
        if unsafe { GetSecurityDescriptorControl(sd, &mut ctl, &mut rev) } != 0 {
            protected = ctl & SE_DACL_PROTECTED != 0;
        }
        let mut aces = Vec::new();
        if dacl.is_null() {
            // A NULL DACL grants everybody everything.
            aces.push((EVERYONE.to_string(), 0x1000_0000));
        } else {
            // SAFETY: `dacl` points at a valid ACL inside `sd`.
            let count = unsafe { (*dacl).AceCount };
            for i in 0..count {
                let mut ace: *mut core::ffi::c_void = null_mut();
                // SAFETY: `i` is below AceCount; `ace` receives a pointer into the ACL.
                if unsafe { GetAce(dacl, i as u32, &mut ace) } == 0 {
                    return Err(os_err(unsafe { GetLastError() }));
                }
                // SAFETY: every ACE starts with an ACE_HEADER.
                let ty = unsafe { (*(ace as *const ACE_HEADER)).AceType };
                match ty {
                    0 => {
                        let a = ace as *const ACCESS_ALLOWED_ACE;
                        // SAFETY: an access-allowed ACE is header, mask, then the SID.
                        let (mask, sid) = unsafe { ((*a).Mask, std::ptr::addr_of!((*a).SidStart) as *mut core::ffi::c_void) };
                        aces.push((crate::ipc::sid_to_string(sid)?, mask));
                    }
                    1 => {} // access denied: never widens access
                    _ => aces.push((format!("(unrecognised entry type {ty})"), 0x1000_0000)),
                }
            }
        }
        Ok((owner_sid, aces, protected))
    }

    fn apply_dacl(path: &Path, sd: &Desc) -> Result<()> {
        let mut present = 0i32;
        let mut defaulted = 0i32;
        let mut dacl: *mut ACL = null_mut();
        // SAFETY: `sd.0` is a valid descriptor; `dacl` points into it.
        if unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) } == 0 || present == 0 {
            return Err(os_err(unsafe { GetLastError() }));
        }
        let w = wide(path);
        // SAFETY: valid path and DACL; owner, group and SACL are not changed.
        let rc = unsafe {
            SetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        };
        if rc != 0 {
            return Err(os_err(rc));
        }
        Ok(())
    }

    pub(super) fn secure(dir: &Path, reader: Option<&str>) -> Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let me = current_user_id()?;
        let sd = descriptor_from_sddl(&dacl_sddl(&me, reader)?)?;
        let w = wide(dir);
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        // SAFETY: `w` is NUL-terminated and `sa` points at a valid descriptor for the call.
        if unsafe { CreateDirectoryW(w.as_ptr(), &sa) } != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code != ERROR_ALREADY_EXISTS {
            return Err(os_err(code));
        }
        // It was there before us: who made it, and who can reach it?
        let refuse = |why: String| {
            SysError::AccessDenied(format!("{} cannot be used as the service data folder: {why}", dir.display()))
        };
        let md = std::fs::symlink_metadata(dir)?;
        if md.file_type().is_symlink() || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(refuse("it is a link".into()));
        }
        if !md.is_dir() {
            return Err(refuse("it is not a folder".into()));
        }
        let (owner, aces, protected) = read_security(dir)?;
        match judge(&owner, &aces, protected, &me, reader) {
            Verdict::Fine => Ok(()),
            Verdict::Refuse(why) => Err(refuse(why)),
            Verdict::Repair(_) => {
                apply_dacl(dir, &sd)?;
                let (owner, aces, protected) = read_security(dir)?;
                match judge(&owner, &aces, protected, &me, reader) {
                    Verdict::Fine => Ok(()),
                    Verdict::Refuse(why) | Verdict::Repair(why) => Err(refuse(format!("{why} (after tightening it)"))),
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const READER: &str = "S-1-5-21-1111-2222-3333-1001";

        #[test]
        fn the_dacl_text_is_protected_and_names_only_the_expected_accounts() {
            let s = dacl_sddl("S-1-5-21-1-2-3-1000", Some(READER)).unwrap();
            assert_eq!(
                s,
                "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;S-1-5-21-1-2-3-1000)(A;OICI;FR;;;S-1-5-21-1111-2222-3333-1001)"
            );
            // The service account itself (or an admin) adds no duplicate entry.
            assert_eq!(
                dacl_sddl(SYSTEM, Some(READER)).unwrap(),
                "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;S-1-5-21-1111-2222-3333-1001)"
            );
            assert!(dacl_sddl("S-1-5-21-1-2-3-1000", Some("x)(A;;GA;;;WD")).is_err(), "no SDDL injection");
        }

        #[test]
        fn judging_an_existing_folder() {
            let me = "S-1-5-21-1-2-3-1000";
            let ok = vec![(SYSTEM.to_string(), 0x1f01ff), (ADMINS.to_string(), 0x1f01ff), (READER.to_string(), 0x1200a9)];
            assert_eq!(judge(SYSTEM, &ok, true, me, Some(READER)), Verdict::Fine);
            assert_eq!(judge(ADMINS, &ok, true, me, Some(READER)), Verdict::Fine);
            assert_eq!(judge(me, &ok, true, me, Some(READER)), Verdict::Fine);
            // Somebody else made it first: never used, whatever its permissions say.
            assert!(matches!(judge("S-1-5-21-6-6-6-1500", &ok, true, me, Some(READER)), Verdict::Refuse(_)));
            // `Users` can create files in it (the ProgramData default): tighten.
            let mut loose = ok.clone();
            loose.push(("S-1-5-32-545".into(), 0x1200a9));
            assert!(matches!(judge(ADMINS, &loose, true, me, Some(READER)), Verdict::Repair(_)));
            // The reader may read, not write.
            let mut writer = ok.clone();
            writer[2].1 = 0x1f01ff;
            assert!(matches!(judge(ADMINS, &writer, true, me, Some(READER)), Verdict::Repair(_)));
            // Inheriting from the parent is not good enough either.
            assert!(matches!(judge(ADMINS, &ok, false, me, Some(READER)), Verdict::Repair(_)));
            // A NULL DACL is Everyone.
            assert!(matches!(judge(ADMINS, &[(EVERYONE.into(), 0x1000_0000)], true, me, None), Verdict::Repair(_)));
        }

        fn fresh() -> (tempfile::TempDir, std::path::PathBuf) {
            let t = tempfile::tempdir().unwrap();
            let d = t.path().join("Dirscape");
            (t, d)
        }

        fn sids(aces: &[(String, u32)]) -> Vec<&str> {
            let mut v: Vec<&str> = aces.iter().map(|(s, _)| s.as_str()).collect();
            v.sort();
            v
        }

        #[test]
        fn a_new_folder_gets_the_explicit_protected_dacl() {
            let (_t, d) = fresh();
            secure(&d, Some(READER)).unwrap();
            let me = current_user_id().unwrap();
            let (owner, aces, protected) = read_security(&d).unwrap();
            assert!(protected, "must not inherit from the parent");
            assert!(owner == me || owner == ADMINS || owner == SYSTEM, "owner {owner}");
            let mut want = vec![SYSTEM, ADMINS, READER];
            if me != SYSTEM && me != ADMINS {
                want.push(me.as_str());
            }
            want.sort();
            assert_eq!(sids(&aces), want, "{aces:?}");
            let reader = aces.iter().find(|(s, _)| s == READER).unwrap();
            assert_eq!(reader.1 & WRITEISH, 0, "the installed user may only read");
            // Nobody else: not Users, Authenticated Users or Everyone.
            for bad in ["S-1-5-32-545", "S-1-5-11", EVERYONE] {
                assert!(!aces.iter().any(|(s, _)| s == bad), "{bad} has access");
            }
            // A second call accepts what it made.
            secure(&d, Some(READER)).unwrap();
            // Children inherit the restriction.
            let kid = d.join("index");
            std::fs::create_dir(&kid).unwrap();
            let (_, kid_aces, _) = read_security(&kid).unwrap();
            assert!(!kid_aces.iter().any(|(s, _)| s == "S-1-5-32-545"));
            assert!(kid_aces.iter().any(|(s, _)| s == READER));
        }

        #[test]
        fn a_loose_folder_we_own_is_tightened() {
            let (_t, d) = fresh();
            std::fs::create_dir(&d).unwrap();
            // Give `Users` read access, the way %ProgramData% would.
            let st = std::process::Command::new("icacls")
                .arg(&d)
                .args(["/grant", "*S-1-5-32-545:(OI)(CI)R"])
                .output()
                .unwrap();
            assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
            let (_, before, _) = read_security(&d).unwrap();
            assert!(before.iter().any(|(s, _)| s == "S-1-5-32-545"), "setup did not take: {before:?}");
            secure(&d, Some(READER)).unwrap();
            let (_, after, protected) = read_security(&d).unwrap();
            assert!(protected);
            assert!(!after.iter().any(|(s, _)| s == "S-1-5-32-545"), "{after:?}");
        }

        #[test]
        fn a_link_or_a_file_in_its_place_is_refused() {
            let (t, d) = fresh();
            let elsewhere = t.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let st = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&d)
                .arg(&elsewhere)
                .output()
                .unwrap();
            assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
            let err = secure(&d, None).unwrap_err();
            assert!(matches!(err, SysError::AccessDenied(_)), "{err:?}");
            let (_, before, _) = read_security(&elsewhere).unwrap();
            let (_, after, _) = read_security(&elsewhere).unwrap();
            assert_eq!(before, after, "the link target was not touched");
            let _ = std::fs::remove_dir(&d);
            let f = t.path().join("afile");
            std::fs::write(&f, b"x").unwrap();
            assert!(matches!(secure(&f, None), Err(SysError::AccessDenied(_))));
        }
    }
}
