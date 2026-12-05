//! All reads start at an opened directory. Never turn a model-supplied path into a host pathname.
use crate::{fs_util, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path},
};

pub(super) const TEXT_LIMIT: usize = 128 * 1024;

// The trusted base (workspace, home, or explicitly configured directory) can live on
// another mount. Refuse symlinks in its path, then enforce its mount for all descendants.
pub(super) fn open_base(path: &Path) -> Result<File> {
    if !path.is_absolute() || fs_util::reserved(path) {
        return Err("invalid skill discovery base".into());
    }
    let mut dir = File::open("/").map_err(|e| e.to_string())?;
    for part in path.components() {
        match part {
            Component::RootDir => continue,
            Component::Normal(name) => {
                dir = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(fs_util::fd_path(&dir).join(name))
                    .map_err(|e| e.to_string())?;
                if fs_util::admin_dir(&fs_util::fd_path(&dir))? || fs_util::cached_target(Path::new(name), &dir)? {
                    return Err("reserved skill discovery base".into());
                }
            }
            _ => return Err("invalid skill discovery base".into()),
        }
    }
    Ok(dir)
}

pub(super) fn subdir(base: &File, relative: &Path) -> Result<File> {
    if fs_util::reserved(relative) {
        return Err("reserved skill directory".into());
    }
    let mut dir = base.try_clone().map_err(|e| e.to_string())?;
    for part in relative.components() {
        let Component::Normal(name) = part else { return Err("invalid skill directory".into()) };
        dir = fs_util::checked_dir(base, &dir, name)?;
    }
    Ok(dir)
}

pub(super) fn read_text(dir: &File, relative: &str, limit: usize) -> Result<String> {
    let mut remaining = limit;
    read_budgeted(dir, relative, limit, &mut remaining)
}

pub(super) fn read_budgeted(dir: &File, relative: &str, limit: usize, remaining: &mut usize) -> Result<String> {
    let path = Path::new(relative);
    if relative.is_empty()
        || relative.split('/').any(|part| matches!(part, "" | "." | ".."))
        || relative.chars().any(char::is_control)
        || fs_util::reserved(path)
    {
        return Err("expected an unreserved file path relative to the skill".into());
    }
    let parent = subdir(dir, path.parent().ok_or("expected a skill file")?)?;
    let target = fs_util::fd_path(&parent).join(path.file_name().ok_or("expected a skill file")?);
    let file = fs_util::open_regular(dir, &target)?;
    let limit = limit.min(*remaining);
    if limit == 0 || file.metadata().map_err(|e| e.to_string())?.len() > limit as u64 {
        return Err(format!("skill file exceeds {limit} bytes"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    *remaining = remaining.saturating_sub(bytes.len());
    if bytes.len() > limit || bytes.contains(&0) {
        return Err("skill file is binary or too large".into());
    }
    String::from_utf8(bytes).map_err(|_| "skill file must be UTF-8 text".into())
}

/// A missing optional file is different from an unreadable one (especially for policy).
pub(super) fn exists(dir: &File, name: &str) -> Result<bool> {
    match fs::symlink_metadata(fs_util::fd_path(dir).join(name)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}
