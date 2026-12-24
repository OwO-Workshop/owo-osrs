// SPDX-License-Identifier: Apache-2.0

//! Zero-TCC screenshot path allocation (`0600` under `${OWO_HOME}/global/captures/`),
//! strict PNG validation (magic, `IHDR` `1..=4096`, `IDAT`, `IEND`, chunk CRC-32, `<= 16 MiB`),
//! SHA-256 hashing, and `owo_ctl::CaptureResult` assembly.

use std::ffi::CString;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::CaptureResult;
use serde_json::Map;

use crate::error::OsrsError;
use crate::launcher::validate_path_syntax;
use crate::state::now_unix_ms;

/// Standard 8-byte PNG signature (`\x89PNG\r\n\x1a\n`).
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Maximum allowed screenshot PNG dimension (`1..=4096`).
pub const MAX_PNG_DIM: u32 = 4_096;

/// Maximum allowed screenshot PNG file size (`16 MiB`).
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Validated PNG metadata extracted from a capture artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPng {
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

/// Allocated capture path along with whether `owo-osrsd` auto-created it (safe to unlink on error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocatedCapturePath {
    pub path: PathBuf,
    pub auto_allocated: bool,
}

fn fchmod_dir_0700(dir: &Path) -> Result<(), OsrsError> {
    let cpath = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        OsrsError::InvalidParams(format!("path '{}' contains NUL byte", dir.display()))
    })?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` safely opens a
    // non-symlink directory FD without following symlinks.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(OsrsError::PermissionDenied(format!(
            "capture directory '{}' failed O_NOFOLLOW open: {err}",
            dir.display()
        )));
    }
    // SAFETY: `raw_fd` is a fresh open directory descriptor owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `fchmod` operates on the verified open directory FD (zero path TOCTOU).
    if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(OsrsError::Internal(format!(
            "failed enforcing 0700 on '{}': {err}",
            dir.display()
        )));
    }
    Ok(())
}

/// Ensures `${OWO_HOME}/global/captures` exists with `0700` permissions and zero symlinks.
pub fn ensure_captures_dir(owo_home: &Path) -> Result<PathBuf, OsrsError> {
    validate_path_syntax(owo_home, "owo_home")?;
    let global_dir = owo_home.join("global");
    let captures_dir = global_dir.join("captures");

    for dir in [owo_home, &global_dir, &captures_dir] {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(OsrsError::PermissionDenied(format!(
                    "capture directory '{}' must be a regular non-symlink directory",
                    dir.display()
                )));
            }
            if (meta.permissions().mode() & 0o002) != 0 {
                return Err(OsrsError::PermissionDenied(format!(
                    "capture directory '{}' is world-writable",
                    dir.display()
                )));
            }
        } else {
            fs::create_dir_all(dir).map_err(|err| {
                OsrsError::Internal(format!(
                    "failed creating capture directory '{}': {err}",
                    dir.display()
                ))
            })?;
            fchmod_dir_0700(dir)?;
        }
    }

    fchmod_dir_0700(&captures_dir)?;
    Ok(captures_dir)
}

/// Validates a caller-supplied `out_path` without modifying or truncating any existing file.
pub fn validate_requested_out_path(raw: &str) -> Result<PathBuf, OsrsError> {
    owo_ctl::validate_artifact_path(raw)
        .map_err(|err| OsrsError::InvalidParams(format!("invalid out_path: {err}")))?;
    let target = PathBuf::from(raw);
    validate_path_syntax(&target, "out_path")?;
    let is_png = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(OsrsError::InvalidParams(format!(
            "out_path '{}' must end with .png",
            target.display()
        )));
    }

    let parent = target.parent().ok_or_else(|| {
        OsrsError::InvalidParams(format!(
            "out_path '{}' must have a parent directory",
            target.display()
        ))
    })?;
    let parent_lmeta = fs::symlink_metadata(parent).map_err(|err| {
        OsrsError::InvalidParams(format!(
            "out_path parent '{}' unavailable: {err}",
            parent.display()
        ))
    })?;
    if parent_lmeta.file_type().is_symlink() || !parent_lmeta.is_dir() {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path parent '{}' must be a non-symlink directory",
            parent.display()
        )));
    }
    if (parent_lmeta.permissions().mode() & 0o002) != 0 {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path parent '{}' is world-writable",
            parent.display()
        )));
    }

    if let Ok(existing) = fs::symlink_metadata(&target)
        && (existing.file_type().is_symlink() || !existing.is_file())
    {
        return Err(OsrsError::PermissionDenied(format!(
            "out_path '{}' refuses symlink or non-regular target",
            target.display()
        )));
    }

    Ok(target)
}

/// Validates an optional caller-supplied `out_path` (preserving any pre-existing file until the
/// bridge writes it) or allocates a unique atomic `0600` PNG inside `${OWO_HOME}/global/captures/`.
pub fn allocate_capture_path(
    owo_home: &Path,
    requested_out_path: Option<&str>,
) -> Result<AllocatedCapturePath, OsrsError> {
    if let Some(raw) = requested_out_path {
        let target = validate_requested_out_path(raw)?;
        let existed = fs::symlink_metadata(&target).is_ok();
        if !existed {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&target)
                .map_err(|err| {
                    OsrsError::PermissionDenied(format!(
                        "failed creating out_path '{}': {err}",
                        target.display()
                    ))
                })?;
            file.set_permissions(Permissions::from_mode(0o600))
                .map_err(|err| {
                    OsrsError::Internal(format!(
                        "failed setting 0600 on '{}': {err}",
                        target.display()
                    ))
                })?;
        }
        return Ok(AllocatedCapturePath {
            path: target,
            auto_allocated: !existed,
        });
    }

    let captures_dir = ensure_captures_dir(owo_home)?;
    let ts_ms = now_unix_ms();
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = captures_dir.join(format!("osrs-{ts_ms}-{pid}-{seq}.png"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(file) => {
                file.set_permissions(Permissions::from_mode(0o600))
                    .map_err(|err| {
                        OsrsError::Internal(format!(
                            "failed enforcing 0600 on '{}': {err}",
                            candidate.display()
                        ))
                    })?;
                return Ok(AllocatedCapturePath {
                    path: candidate,
                    auto_allocated: true,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(OsrsError::Internal(format!(
                    "failed allocating capture file '{}': {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(OsrsError::Internal(
        "exhausted retries allocating unique capture PNG path".to_owned(),
    ))
}

/// Validates PNG bytes strictly:
/// - `<= 16 MiB`
/// - PNG magic `\x89PNG\r\n\x1a\n`
/// - First chunk is unique 13-byte `IHDR` with `width` and `height` in `1..=4096`
/// - Every chunk CRC-32 matches `owo_ctl::crc32`
/// - At least one `IDAT` chunk present, ending with zero-length `IEND` and zero trailing bytes
/// - Computes lowercase hex SHA-256 digest
pub fn validate_png_bytes(bytes: &[u8]) -> Result<ValidatedPng, OsrsError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(OsrsError::InvalidParams(format!(
            "PNG size {} exceeds {} byte cap",
            bytes.len(),
            MAX_PNG_BYTES
        )));
    }
    if bytes.len() < PNG_MAGIC.len() + 25 {
        return Err(OsrsError::InvalidParams(
            "PNG payload is truncated or too small".to_owned(),
        ));
    }
    if bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err(OsrsError::InvalidParams(
            "invalid PNG magic header".to_owned(),
        ));
    }

    let mut offset = PNG_MAGIC.len();
    let mut ihdr_dims: Option<(u32, u32)> = None;
    let mut saw_idat = false;
    let mut saw_iend = false;

    while offset < bytes.len() {
        let Some(header_end) = offset.checked_add(8) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk offset overflow".to_owned(),
            ));
        };
        if header_end > bytes.len() {
            return Err(OsrsError::InvalidParams(
                "truncated PNG chunk header".to_owned(),
            ));
        }

        let len_bytes: [u8; 4] = [
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ];
        let chunk_len = usize::try_from(u32::from_be_bytes(len_bytes))
            .map_err(|_| OsrsError::InvalidParams("PNG chunk length overflow".to_owned()))?;
        let chunk_type = &bytes[offset + 4..offset + 8];

        let Some(data_end) = header_end.checked_add(chunk_len) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk data overflow".to_owned(),
            ));
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return Err(OsrsError::InvalidParams(
                "PNG chunk CRC overflow".to_owned(),
            ));
        };
        if crc_end > bytes.len() {
            return Err(OsrsError::InvalidParams(
                "truncated PNG chunk data or CRC".to_owned(),
            ));
        }

        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        let computed_crc = owo_ctl::crc32(&bytes[offset + 4..data_end]);
        if computed_crc != expected_crc {
            return Err(OsrsError::InvalidParams(
                "PNG chunk CRC-32 mismatch".to_owned(),
            ));
        }

        let data = &bytes[header_end..data_end];
        if ihdr_dims.is_none() {
            if chunk_type != b"IHDR" || chunk_len != 13 {
                return Err(OsrsError::InvalidParams(
                    "first PNG chunk must be a 13-byte IHDR".to_owned(),
                ));
            }
            let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            if !(1..=MAX_PNG_DIM).contains(&width) || !(1..=MAX_PNG_DIM).contains(&height) {
                return Err(OsrsError::InvalidParams(format!(
                    "PNG IHDR dimensions {width}x{height} outside 1..={MAX_PNG_DIM}"
                )));
            }
            ihdr_dims = Some((width, height));
        } else if chunk_type == b"IHDR" {
            return Err(OsrsError::InvalidParams(
                "duplicate PNG IHDR chunk".to_owned(),
            ));
        } else if chunk_type == b"IDAT" {
            saw_idat = true;
        } else if chunk_type == b"IEND" {
            if chunk_len != 0 {
                return Err(OsrsError::InvalidParams(
                    "PNG IEND chunk must have zero length".to_owned(),
                ));
            }
            saw_iend = true;
            offset = crc_end;
            break;
        }

        offset = crc_end;
    }

    let Some((width, height)) = ihdr_dims else {
        return Err(OsrsError::InvalidParams(
            "PNG missing IHDR chunk".to_owned(),
        ));
    };
    if !saw_idat {
        return Err(OsrsError::InvalidParams(
            "PNG missing IDAT image data chunk".to_owned(),
        ));
    }
    if !saw_iend {
        return Err(OsrsError::InvalidParams(
            "PNG missing IEND terminator chunk".to_owned(),
        ));
    }
    if offset != bytes.len() {
        return Err(OsrsError::InvalidParams(
            "unexpected trailing bytes after PNG IEND chunk".to_owned(),
        ));
    }

    Ok(ValidatedPng {
        width,
        height,
        sha256: owo_ctl::sha256_hex(bytes),
    })
}

/// Reads and validates a screenshot PNG file via `O_NOFOLLOW | O_NONBLOCK`, verifying via
/// `fstat` that it is a regular file `<= 16 MiB` and enforcing `0600` on the opened FD.
pub fn validate_png_file(path: &Path) -> Result<ValidatedPng, OsrsError> {
    validate_path_syntax(path, "capture png_path")?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                OsrsError::NotFound(format!("capture PNG '{}' not found: {err}", path.display()))
            } else {
                OsrsError::PermissionDenied(format!(
                    "failed opening capture PNG '{}': {err}",
                    path.display()
                ))
            }
        })?;

    let meta = file.metadata().map_err(|err| {
        OsrsError::Internal(format!(
            "failed fstat on capture PNG '{}': {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(OsrsError::PermissionDenied(format!(
            "capture PNG '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > u64::try_from(MAX_PNG_BYTES).unwrap_or(u64::MAX) {
        return Err(OsrsError::InvalidParams(format!(
            "capture PNG '{}' size {} exceeds {} byte cap",
            path.display(),
            meta.len(),
            MAX_PNG_BYTES
        )));
    }

    // Re-enforce 0600 on the opened inode in case the bridge replaced the file via temp+rename.
    if (meta.permissions().mode() & 0o777) != 0o600 {
        let _ = file.set_permissions(Permissions::from_mode(0o600));
    }

    let mut bytes = Vec::new();
    let cap = u64::try_from(MAX_PNG_BYTES + 1).unwrap_or(u64::MAX);
    file.take(cap).read_to_end(&mut bytes).map_err(|err| {
        OsrsError::Internal(format!(
            "failed reading capture PNG '{}': {err}",
            path.display()
        ))
    })?;

    validate_png_bytes(&bytes)
}

/// Builds and validates a wire-compliant `owo_ctl::CaptureResult` from a validated PNG file.
pub fn build_capture_result(
    png_path: &Path,
    validated: &ValidatedPng,
    docked: bool,
    render_ms: u64,
) -> Result<CaptureResult, OsrsError> {
    let result = CaptureResult {
        png_path: png_path.to_string_lossy().into_owned(),
        width: validated.width,
        height: validated.height,
        scale: 1.0,
        sha256: validated.sha256.clone(),
        skin: "runelite".to_owned(),
        display_mode: if docked {
            "docked".to_owned()
        } else {
            "windowed".to_owned()
        },
        render_ms,
        layout_rects: None,
        artifact: None,
        extra: Map::new(),
    };
    result
        .validate()
        .map_err(|err| OsrsError::Internal(format!("CaptureResult validation failed: {err}")))?;
    Ok(result)
}

/// Builds a minimal valid PNG payload of dimensions `width x height` for testing.
#[cfg(test)]
pub(crate) fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
    fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        let len = u32::try_from(data.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        let crc = owo_ctl::crc32(&crc_input);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut out = Vec::new();
    out.extend_from_slice(&PNG_MAGIC);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(
        &mut out,
        b"IDAT",
        &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
    );
    push_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn png_validator_checks_magic_crc_ihdr_idat_iend_and_size_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let valid = synthetic_png(765, 503);
        let parsed = validate_png_bytes(&valid)?;
        assert_eq!(parsed.width, 765);
        assert_eq!(parsed.height, 503);
        assert_eq!(parsed.sha256, owo_ctl::sha256_hex(&valid));

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = 0x00;
        assert!(validate_png_bytes(&bad_magic).is_err());

        // Bad CRC-32
        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xff;
        assert!(validate_png_bytes(&bad_crc).is_err());

        // Zero width / oversized width (> 4096)
        assert!(validate_png_bytes(&synthetic_png(0, 100)).is_err());
        assert!(validate_png_bytes(&synthetic_png(4097, 100)).is_err());
        assert!(validate_png_bytes(&synthetic_png(100, 4097)).is_err());
        assert!(validate_png_bytes(&synthetic_png(4096, 4096)).is_ok());

        // Truncated (missing IEND)
        let truncated = &valid[..valid.len() - 12];
        assert!(validate_png_bytes(truncated).is_err());

        // Trailing garbage after IEND
        let mut trailing = valid.clone();
        trailing.push(0x42);
        assert!(validate_png_bytes(&trailing).is_err());

        // Oversized (> 16 MiB)
        let mut huge = vec![0u8; MAX_PNG_BYTES + 1];
        huge[..8].copy_from_slice(&PNG_MAGIC);
        assert!(validate_png_bytes(&huge).is_err());

        Ok(())
    }

    #[test]
    fn allocate_capture_path_preserves_existing_file_and_enforces_0600()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-cap-test-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, Permissions::from_mode(0o700))?;

        let allocated = allocate_capture_path(&root, None)?;
        assert!(allocated.auto_allocated);
        let meta = fs::symlink_metadata(&allocated.path)?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(allocated.path.starts_with(root.join("global/captures")));

        // Existing user PNG is NOT truncated upfront and marked auto_allocated = false.
        let existing_png = root.join("existing.png");
        let original_bytes = synthetic_png(32, 32);
        fs::write(&existing_png, &original_bytes)?;
        let req_alloc =
            allocate_capture_path(&root, Some(&existing_png.to_string_lossy()))?;
        assert!(!req_alloc.auto_allocated);
        assert_eq!(fs::read(&existing_png)?, original_bytes);

        // Traversal rejected
        let trav = format!("{}/../escape.png", root.display());
        assert!(allocate_capture_path(&root, Some(&trav)).is_err());

        // Non-PNG rejected
        let bad_ext = root.join("not-a-png.jpg");
        assert!(
            allocate_capture_path(&root, Some(&bad_ext.to_string_lossy())).is_err()
        );

        // Target symlink rejected
        let sym_target = root.join("sym.png");
        symlink(&existing_png, &sym_target)?;
        assert!(
            allocate_capture_path(&root, Some(&sym_target.to_string_lossy())).is_err()
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
