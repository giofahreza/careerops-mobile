use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);
static NEXT_CAPTURE_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn decode_utf8_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn atomic_write(file: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = file.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;

    let file_name = file.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last_collision = None;
    for _ in 0..8 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".{file_name}.{}.{}.{}.tmp",
            std::process::id(),
            timestamp,
            sequence
        ));
        let mut handle = match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(handle) => handle,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_collision = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };

        if let Err(error) = handle.write_all(content) {
            drop(handle);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        drop(handle);

        if let Err(error) = replace_file(&temp, file) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        return Ok(());
    }

    Err(last_collision.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not reserve a temporary file",
        )
    }))
}

/// Durable same-directory replacement for the pipeline's shared Markdown
/// writer. Existing file symlinks are followed and left in place, and the
/// replacement keeps the target's permission mode.
pub(crate) fn atomic_write_durable(file: &Path, content: &[u8]) -> io::Result<()> {
    let target = match fs::symlink_metadata(file) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::canonicalize(file)?,
        Ok(_) => resolve_user_file_write_target(file)?,
        Err(error) if error.kind() == ErrorKind::NotFound => resolve_user_file_write_target(file)?,
        Err(error) => return Err(error),
    };
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "target path has no parent"))?;
    fs::create_dir_all(parent)?;

    let target_mode = match fs::metadata(&target) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last_collision = None;

    for _ in 0..8 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            "{file_name}.tmp-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = match options.open(&temp) {
            Ok(handle) => handle,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                last_collision = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };

        let write_result = (|| {
            if let Some(permissions) = target_mode.clone() {
                handle.set_permissions(preserved_permissions(permissions))?;
            }
            handle.write_all(content)?;
            handle.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            drop(handle);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        drop(handle);

        if let Err(error) = replace_file(&temp, &target) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }

        match File::open(parent).and_then(|directory| directory.sync_all()) {
            Ok(()) => {}
            Err(error) if ignorable_directory_sync_error(&error) => {}
            Err(error) => return Err(error),
        }
        return Ok(());
    }

    Err(last_collision.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::AlreadyExists,
            "could not reserve a temporary file",
        )
    }))
}

/// Atomically replace a direct file path without following an existing file
/// symlink. Capture archives use this policy so a hand-planted link under
/// `jds/` cannot redirect externally supplied posting text.
pub(crate) fn atomic_write_no_follow(file: &Path, content: &[u8]) -> io::Result<()> {
    let parent = file
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "target path has no parent"))?;
    fs::create_dir_all(parent)?;

    let existing = match fs::symlink_metadata(file) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Refusing atomic write to a symlink capture output",
            ));
        }
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let file_name = file.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last_collision = None;
    for _ in 0..8 {
        let sequence = NEXT_CAPTURE_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            "{file_name}.tmp-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = match options.open(&temp) {
            Ok(handle) => handle,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                last_collision = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let write_result = (|| {
            if let Some(permissions) = existing {
                handle.set_permissions(permissions)?;
            }
            handle.write_all(content)?;
            handle.sync_all()
        })();
        if let Err(error) = write_result {
            drop(handle);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        drop(handle);

        // Repeat the check immediately before replacement. Rename itself never
        // follows a destination link, but this preserves the legacy refusal if
        // a link appeared while the temporary file was being written.
        if fs::symlink_metadata(file).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            let _ = fs::remove_file(&temp);
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Refusing atomic write to a symlink capture output",
            ));
        }
        if let Err(error) = replace_file(&temp, file) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        match File::open(parent).and_then(|directory| directory.sync_all()) {
            Ok(()) => {}
            Err(error) if ignorable_directory_sync_error(&error) => {}
            Err(error) => return Err(error),
        }
        return Ok(());
    }

    Err(last_collision.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::AlreadyExists,
            "could not reserve a capture temporary file",
        )
    }))
}

fn preserved_permissions(permissions: fs::Permissions) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = permissions;
        permissions.set_mode(permissions.mode() & 0o7777);
        permissions
    }
    #[cfg(not(unix))]
    {
        permissions
    }
}

fn ignorable_directory_sync_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        ErrorKind::InvalidInput | ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(windows)]
    if error.kind() == ErrorKind::PermissionDenied {
        return true;
    }
    false
}

pub(crate) fn atomic_write_with_backup(file: &Path, content: &[u8]) -> io::Result<bool> {
    let backed_up = backup(file)?;
    atomic_write(file, content)?;
    Ok(backed_up)
}

fn backup(file: &Path) -> io::Result<bool> {
    let previous = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if decode_utf8_lossy(&previous)
        .chars()
        .all(|character| character.is_whitespace() || character == '\u{feff}')
    {
        return Ok(false);
    }
    let file_name = file.file_name().unwrap_or_default().to_string_lossy();
    let backup = file.with_file_name(format!("{file_name}.bak-{}", backup_timestamp()));
    fs::write(backup, previous)?;
    Ok(true)
}

pub(crate) fn resolve_user_file_write_target(file: &Path) -> io::Result<PathBuf> {
    let mut target = file.to_owned();
    for _ in 0..40 {
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let name = target.file_name().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "target path has no file name")
        })?;
        let parent = real_write_directory(parent)?;
        let candidate = parent.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link = fs::read_link(&candidate)?;
                target = if link.is_absolute() {
                    link
                } else {
                    parent.join(link)
                };
            }
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(candidate),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

fn real_write_directory(directory: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(directory) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let Some(name) = directory.file_name() else {
                return Err(error);
            };
            if name == ".." {
                return Err(error);
            }
            let Some(parent) = directory.parent() else {
                return Err(error);
            };
            if parent == directory {
                return Err(error);
            }
            Ok(real_write_directory(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn backup_timestamp() -> String {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let days = (milliseconds / 86_400_000) as i64;
    let within_day = milliseconds % 86_400_000;
    let (year, month, day) = civil_from_days(days);
    let hour = within_day / 3_600_000;
    let minute = (within_day / 60_000) % 60;
    let second = (within_day / 1_000) % 60;
    let millis = within_day % 1_000;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}-{millis:03}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let days = days_since_epoch + 719_468;
    let era = days / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

#[cfg(not(windows))]
pub(crate) fn replace_file(temp: &Path, destination: &Path) -> std::io::Result<()> {
    fs::rename(temp, destination)
}

#[cfg(windows)]
pub(crate) fn replace_file(temp: &Path, destination: &Path) -> std::io::Result<()> {
    let from = wide_path(temp);
    let to = wide_path(destination);
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    // SAFETY: both paths are NUL-terminated UTF-16 buffers that remain live for
    // the duration of the call; MoveFileExW does not retain either pointer.
    let moved = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::atomic_write;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "career-ops-atomic-write-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ac_043_failed_atomic_replace_preserves_target_and_removes_temp_file() {
        let root = TempRoot::new();
        let target = root.0.join("profile.md");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.md"), b"original bytes").unwrap();

        assert!(atomic_write(&target, b"replacement bytes").is_err());

        assert_eq!(fs::read(target.join("keep.md")).unwrap(), b"original bytes");
        let entries = fs::read_dir(&root.0)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name(), "profile.md");
    }
}
