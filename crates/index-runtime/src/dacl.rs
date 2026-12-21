use std::path::Path;

/// Protected SDDL granting full control only to LocalSystem (`SY`) and built-in Administrators (`BA`).
pub const RESTRICTED_ADMIN_SYSTEM_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub const RESTRICTED_FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// Ensures `dir` exists and, when `restrict == true`, applies a protected `SY`+`BA` DACL.
pub fn ensure_dir_with_restricted_dacl(dir: &Path, restrict: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if restrict {
        apply_sddl_to_path(dir, RESTRICTED_ADMIN_SYSTEM_SDDL)?;
    }
    Ok(())
}

/// Applies a protected `SY`+`BA` full-control DACL to an existing file (best-effort on non-Windows).
pub fn apply_restricted_file_dacl(path: &Path) -> std::io::Result<()> {
    apply_sddl_to_path(path, RESTRICTED_FILE_SDDL)
}

#[cfg(windows)]
pub fn is_under_program_data(path: &Path) -> bool {
    if let Some(pd) = std::env::var_os("PROGRAMDATA") {
        let pd_s = pd.to_string_lossy().to_lowercase();
        let p_s = path.to_string_lossy().to_lowercase();
        if !pd_s.is_empty() && p_s.starts_with(&pd_s) {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
pub fn is_under_program_data(_path: &Path) -> bool {
    false
}

#[cfg(windows)]
fn apply_sddl_to_path(path: &Path, sddl: &str) -> std::io::Result<()> {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    use windows::core::{PCWSTR, PWSTR};

    let sddl_w = ntfs_core::to_wide_null(std::ffi::OsStr::new(sddl));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Converts static SDDL into a LocalAlloc security descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| std::io::Error::other(format!("SDDL parse failed: {e}")))?;

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: Allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0)));
                }
            }
        }
    }
    let _guard = SdGuard(sd);

    let mut dacl_present = windows::core::BOOL::from(false);
    let mut dacl_defaulted = windows::core::BOOL::from(false);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd` is valid for the duration of `_guard`.
    unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
    }
    .map_err(|e| std::io::Error::other(format!("GetSecurityDescriptorDacl failed: {e}")))?;

    let mut path_w = ntfs_core::to_wide_null(path.as_os_str());
    // SAFETY: `path_w` is null-terminated UTF-16 and `dacl` lives inside `_guard`.
    let rc = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_w.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
    }
    Ok(())
}

#[cfg(not(windows))]
fn apply_sddl_to_path(_path: &Path, _sddl: &str) -> std::io::Result<()> {
    Ok(())
}
