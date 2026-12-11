use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

/// Renames a clip within its directory without replacing an existing entry.
pub(crate) fn rename_no_clobber(source: &Path, target: &Path) -> io::Result<()> {
    if source == target {
        return Ok(());
    }
    let dir = source
        .parent()
        .filter(|dir| Some(*dir) == target.parent())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "expected the same directory"))?;
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };

    let case_alias = match fs::symlink_metadata(target) {
        Ok(target_meta) => {
            let source_name = source.file_name().and_then(|name| name.to_str());
            let target_name = target.file_name().and_then(|name| name.to_str());
            let case_only = source_name
                .zip(target_name)
                .is_some_and(|(source, target)| source.to_lowercase() == target.to_lowercase());
            if !case_only
                || !target_meta.is_file()
                || !fs::symlink_metadata(source)?.is_file()
                || !same_file(source, target)?
            {
                return Err(ErrorKind::AlreadyExists.into());
            }
            // Two hard links can share an ID and still occupy distinct directory entries.
            for entry in fs::read_dir(dir)? {
                if Some(entry?.file_name().as_os_str()) == target.file_name() {
                    return Err(ErrorKind::AlreadyExists.into());
                }
            }
            true
        }
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };

    // The preflight check only admits a case alias. The OS must still refuse
    // replacement if another directory entry appears after that check.
    let result = rename_exclusive(dir, source, target);
    if case_alias
        && cfg!(target_os = "linux")
        && result
            .as_ref()
            .is_err_and(|e| e.kind() == ErrorKind::AlreadyExists)
    {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "файловая система не поддерживает безопасную смену регистра имени",
        ));
    }
    result
}

#[cfg(target_os = "linux")]
fn same_file(source: &Path, target: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let source = fs::symlink_metadata(source)?;
    let target = fs::symlink_metadata(target)?;
    Ok(source.dev() == target.dev() && source.ino() == target.ino())
}

#[cfg(target_os = "linux")]
fn rename_exclusive(_dir: &Path, source: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: Both strings are live, NUL-terminated paths. RENAME_NOREPLACE
    // makes existence checking and renaming one kernel operation.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => {
                Err(io::Error::new(ErrorKind::Unsupported, err))
            }
            _ => Err(err),
        }
    }
}

#[cfg(windows)]
fn same_file(source: &Path, target: &Path) -> io::Result<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES,
    };

    let file_id = |path: &Path| -> io::Result<FILE_ID_INFO> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut info = FILE_ID_INFO::default();
        // SAFETY: The handle is live and info is writable storage of the size and
        // type required for FileIdInfo.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    };

    let source = file_id(source)?;
    let target = file_id(target)?;
    Ok(source.FileId.Identifier != [0; 16]
        && source.VolumeSerialNumber == target.VolumeSerialNumber
        && source.FileId.Identifier == target.FileId.Identifier)
}

#[cfg(windows)]
fn rename_exclusive(dir: &Path, source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    // Canonicalize only the directory to get a verbatim Windows path while
    // preserving the requested spelling of the new filename.
    let dir = fs::canonicalize(dir)?;
    let wide_path = |path: &Path| -> Vec<u16> {
        dir.join(path.file_name().expect("clip path has a filename"))
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let source = wide_path(source);
    let target = wide_path(target);
    // SAFETY: The strings are live and NUL-terminated. Zero flags disallow
    // destination replacement and cross-volume copy/delete.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
