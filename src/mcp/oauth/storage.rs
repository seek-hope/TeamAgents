//! Directory descriptors pin every path component. Lock the per-server directory inode
//! across load, exchange, atomic replacement, and logout, including across processes.
use super::{Grant, Result, JSON_LIMIT};
use crate::fs_util::fd_path;
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path},
    time::{Duration, Instant},
};

const STORE_ERR: &str = "Cannot access the private MCP OAuth credential store";
const UNSAFE: &str = "Unsafe ownership, permissions or links in MCP OAuth credential store";
const FILE: &str = "grant.json";
const TEMP: &str = "grant.tmp";

fn dir(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

fn trusted_home(home: &Path) -> Result<File> {
    if !home.is_absolute() || home.parent().is_none() {
        return Err(UNSAFE.into());
    }
    let uid = unsafe { libc::geteuid() };
    let mut d = dir(Path::new("/")).map_err(|_| STORE_ERR)?;
    for c in home.components() {
        let name = match c {
            Component::RootDir => continue,
            Component::Normal(n) => n,
            _ => return Err(UNSAFE.into()),
        };
        d = dir(&fd_path(&d).join(name)).map_err(|_| STORE_ERR)?;
        let m = d.metadata().map_err(|_| STORE_ERR)?;
        if (m.uid() != uid && m.uid() != 0) || (m.mode() & 0o022 != 0 && !(m.uid() == 0 && m.mode() & 0o1000 != 0)) {
            return Err(UNSAFE.into());
        }
    }
    let m = d.metadata().map_err(|_| STORE_ERR)?;
    if m.uid() != uid || m.mode() & 0o022 != 0 {
        return Err(UNSAFE.into());
    }
    Ok(d)
}

fn child(parent: &File, name: &str, create: bool) -> Result<Option<File>> {
    let path = fd_path(parent).join(name);
    if create {
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => parent.sync_all().map_err(|_| STORE_ERR)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(STORE_ERR.into()),
        }
    }
    let d = match dir(&path) {
        Ok(d) => d,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(STORE_ERR.into()),
    };
    let m = d.metadata().map_err(|_| STORE_ERR)?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o700 {
        return Err(UNSAFE.into());
    }
    Ok(Some(d))
}

pub(super) struct Locked(File);

impl Locked {
    pub(super) fn open(home: &Path, name: &str, create: bool) -> Result<Option<Self>> {
        crate::mcp::valid_server_name(name).map_err(|_| "Invalid MCP OAuth server name")?;
        let mut d = trusted_home(home)?;
        for part in [".teamagents-auth", "mcp", name] {
            let Some(next) = child(&d, part, create)? else { return Ok(None) };
            d = next;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match d.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(TryLockError::WouldBlock) => return Err("MCP OAuth credentials are busy; retry shortly".into()),
                Err(_) => return Err(STORE_ERR.into()),
            }
        }
        remove(&d, TEMP)?;
        Ok(Some(Self(d)))
    }

    pub(super) fn load(&self) -> Result<Option<Grant>> {
        let f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(fd_path(&self.0).join(FILE))
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(STORE_ERR.into()),
        };
        let m = f.metadata().map_err(|_| STORE_ERR)?;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o7777 != 0o600
            || m.len() > JSON_LIMIT
        {
            return Err(UNSAFE.into());
        }
        let mut bytes = Vec::new();
        f.take(JSON_LIMIT + 1).read_to_end(&mut bytes).map_err(|_| STORE_ERR)?;
        if bytes.len() as u64 > JSON_LIMIT {
            return Err(STORE_ERR.into());
        }
        serde_json::from_slice(&bytes).map(Some).map_err(|_| STORE_ERR.into())
    }

    pub(super) fn save(&self, grant: &Grant) -> Result<()> {
        let bytes = serde_json::to_vec(grant).map_err(|_| STORE_ERR)?;
        if bytes.len() as u64 > JSON_LIMIT {
            return Err(STORE_ERR.into());
        }
        let root = fd_path(&self.0);
        let temp = root.join(TEMP);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)
            .map_err(|_| STORE_ERR)?;
        let saved = file
            .write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, root.join(FILE)))
            .and_then(|_| self.0.sync_all());
        if saved.is_err() {
            let _ = fs::remove_file(temp);
        }
        saved.map_err(|_| STORE_ERR.into())
    }

    pub(super) fn clear(&self) -> Result<()> {
        remove(&self.0, FILE)
    }
}

fn remove(root: &File, name: &str) -> Result<()> {
    match fs::remove_file(fd_path(root).join(name)) {
        Ok(()) => root.sync_all().map_err(|_| STORE_ERR.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(STORE_ERR.into()),
    }
}
