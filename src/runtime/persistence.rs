// Shared atomic JSON-file persistence for runtime stores (#589, #708).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// Failure modes of [`write_file_atomic`]. Callers keep their own error
/// wording and storage-error context.
#[derive(Debug)]
pub(crate) enum WriteFileError {
    CreateDirectory {
        directory: PathBuf,
        source: io::Error,
    },
    ResolveSymlink {
        path: PathBuf,
        source: io::Error,
    },
    ReadOnly {
        path: PathBuf,
    },
    Inspect {
        path: PathBuf,
        source: io::Error,
    },
    Write {
        path: PathBuf,
        source: io::Error,
    },
}

/// Write `contents` to `json_path` through a temporary file in the same
/// directory and rename it into place. An existing symlink is followed so the
/// link survives and its target is updated; an existing file's read-only bit
/// rejects the write and its permissions are preserved on replacement.
pub(crate) fn write_file_atomic(
    json_path: &Path,
    display_json: &Path,
    contents: &[u8],
) -> Result<(), WriteFileError> {
    if let Some(parent) = json_path.parent() {
        let display_directory = display_json
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // Windows can return Access is denied when another thread creates the
        // same directory at the same time, even when the directory ends up
        // present. Skip creation when the directory exists; otherwise treat an
        // error as success if the path is a directory afterwards.
        if !parent.is_dir() {
            if let Err(source) = fs::create_dir_all(parent) {
                if !parent.is_dir() {
                    return Err(WriteFileError::CreateDirectory {
                        directory: display_directory.to_path_buf(),
                        source,
                    });
                }
            }
        }
    }

    // Resolve an existing symlink so rename replaces its target file and
    // the symlink itself survives.
    let target = match fs::symlink_metadata(json_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(json_path).map_err(|source| WriteFileError::ResolveSymlink {
                path: display_json.to_path_buf(),
                source,
            })?
        }
        _ => json_path.to_path_buf(),
    };

    // Rename can replace a read-only file on Unix, unlike fs::write.
    let existing_permissions = match fs::metadata(&target) {
        Ok(meta) => {
            if meta.permissions().readonly() {
                return Err(WriteFileError::ReadOnly {
                    path: display_json.to_path_buf(),
                });
            }
            Some(meta.permissions())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(WriteFileError::Inspect {
                path: display_json.to_path_buf(),
                source,
            });
        }
    };

    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "knowledge.json".to_string());
    let temp_path = parent.join(format!(".{}.{}.tmp", file_name, Uuid::new_v4()));

    let write_result = (|| -> io::Result<()> {
        fs::write(&temp_path, contents)?;
        if let Some(permissions) = existing_permissions {
            fs::set_permissions(&temp_path, permissions)?;
        }
        fs::rename(&temp_path, &target)
    })();

    if let Err(source) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(WriteFileError::Write {
            path: display_json.to_path_buf(),
            source,
        });
    }

    Ok(())
}
