//! The connection and its queue form a single private, atomic file. No
//! credentials or track names in config.toml, ui-state.json or diagnostics.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use super::Profile;

pub(super) fn read(path: &Path) -> io::Result<Option<Profile>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    let bytes = am_platform::secret::unprotect(bytes)?;
    let mut profile: Profile = serde_json::from_slice(&bytes)?;
    if path.with_extension("off").try_exists()? {
        profile.session.clear();
    }
    Ok(Some(profile))
}

pub(super) fn save(path: &Path, profile: &Profile) -> io::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(profile)?;
    #[cfg(windows)]
    let bytes = am_platform::secret::protect(bytes)?;
    // A new, random file with mode 0600 on Unix, even before the first write.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.persist(path)?;
    remove_if_present(&path.with_extension("off"))
}

/// Even if a damaged connection file becomes readable after signing out,
/// a future launch must not send the old queue without fresh approval.
pub(super) fn require_reconnect(path: &Path) {
    let _ = fs::File::create_new(path.with_extension("off"));
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    if let Err(error) = remove_if_present(path) {
        require_reconnect(path);
        return Err(error);
    }
    remove_if_present(&path.with_extension("off"))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
