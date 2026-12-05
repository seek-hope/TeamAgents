//! Descriptor-pinned file and metadata checks for private credential stores, MCP configs, and skills.
use crate::Result;
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const CACHE_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

fn err(e: io::Error) -> String {
    format!("filesystem check: {e}")
}

pub(crate) fn fd_path(f: &File) -> PathBuf {
    format!("/proc/self/fd/{}", f.as_raw_fd()).into()
}

pub(crate) fn pin(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)
}

fn mount(f: &File) -> Result<u64> {
    // SAFETY: statx receives an open fd, an empty pathname, and writable storage.
    unsafe {
        let mut s: libc::statx = std::mem::zeroed();
        if libc::statx(f.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH, libc::STATX_MNT_ID, &mut s) == -1 {
            return Err(err(io::Error::last_os_error()));
        }
        if s.stx_mask & libc::STATX_MNT_ID == 0 {
            return Err("Linux mount IDs unavailable".into());
        }
        Ok(s.stx_mnt_id)
    }
}

pub(crate) fn regular(m: &Metadata) -> Result<()> {
    if m.is_file() && m.nlink() == 1 {
        Ok(())
    } else {
        Err("requires a single-link regular file".into())
    }
}

pub(crate) fn same_mount(f: &File, root: &File) -> Result<()> {
    if mount(f)? != mount(root)? || f.metadata().map_err(err)?.dev() != root.metadata().map_err(err)?.dev() {
        return Err("refuses nested mounts and subvolumes".into());
    }
    Ok(())
}

fn exists(p: &Path) -> Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(err(e)),
    }
}

pub(crate) fn admin_dir(p: &Path) -> Result<bool> {
    // Bare and separately named Git administrative directories must not be treated as ordinary packages.
    Ok(exists(&p.join("HEAD"))? && (exists(&p.join("objects"))? || exists(&p.join("commondir"))?))
}

pub(crate) fn cached_target(p: &Path, dir: &File) -> Result<bool> {
    if p.file_name() != Some(OsStr::new("target")) {
        return Ok(false);
    }
    let tag = match pin(&fd_path(dir).join("CACHEDIR.TAG")) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(err(e)),
    };
    same_mount(&tag, dir)?;
    regular(&tag.metadata().map_err(err)?)?;
    let mut prefix = vec![0; CACHE_TAG.len()];
    let mut tag = File::open(fd_path(&tag)).map_err(err)?;
    match tag.read_exact(&mut prefix) {
        Ok(()) => Ok(prefix == CACHE_TAG),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(err(e)),
    }
}

pub(crate) fn reserved(p: &Path) -> bool {
    p.components().any(|c| {
        let name = c.as_os_str();
        name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".teamagents-auth")
    })
}

pub(crate) fn checked_dir(root: &File, parent: &File, name: &OsStr) -> Result<File> {
    let child = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(fd_path(parent).join(name))
        .map_err(err)?;
    same_mount(&child, root)?;
    if admin_dir(&fd_path(&child))? || cached_target(Path::new(name), &child)? {
        return Err("reserved directory".into());
    }
    Ok(child)
}

pub(crate) fn open_regular(dir: &File, path: &Path) -> Result<File> {
    let f = pin(path).map_err(err)?;
    regular(&f.metadata().map_err(err)?)?;
    same_mount(&f, dir)?;
    File::open(fd_path(&f)).map_err(err)
}
