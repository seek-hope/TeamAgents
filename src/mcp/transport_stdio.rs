use super::{remaining, WireError, WireResult};
use crate::Result;
use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Instant,
};

// Both directions must obey the deadline, including a full pipe when a server stops reading.
fn nonblocking(fd: RawFd) -> Result<()> {
    // SAFETY: fd borrows a live pipe; these fcntl commands operate on integer flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(format!("configure MCP pipe: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn wait(fd: RawFd, events: i16, deadline: Instant) -> Result<()> {
    let mut fd = libc::pollfd { fd, events, revents: 0 };
    loop {
        let ms = remaining(deadline)?.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: fd is a single initialized pollfd referencing an open pipe.
        let rc = unsafe { libc::poll(&mut fd, 1, ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll MCP pipe: {}", io::Error::last_os_error()));
        }
    }
}

pub(super) struct StdioPeer {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioPeer {
    pub(super) fn open(command: &str, args: &[String], env_vars: &[String], cwd: &Path) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.current_dir(cwd)
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(home) = env::var_os("HOME") {
            cmd.env("HOME", home);
        }
        for var in env_vars {
            let val = env::var_os(var).ok_or_else(|| format!("MCP environment variable {var} is not set"))?;
            cmd.env(var, val);
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn MCP server `{command}`: {e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let peer = Self { child, stdin, stdout };
        nonblocking(peer.stdin.as_raw_fd())?;
        nonblocking(peer.stdout.get_ref().as_raw_fd())?;
        Ok(peer)
    }

    pub(super) fn send(&mut self, frame: &[u8], deadline: Instant) -> WireResult<()> {
        let mut sent = 0;
        let classify = |sent, error| if sent == 0 { WireError::Local(error) } else { WireError::Lost(error) };
        while sent < frame.len() {
            remaining(deadline).map_err(|e| classify(sent, e))?;
            match self.stdin.write(&frame[sent..]) {
                Ok(0) => return Err(classify(sent, "MCP server closed stdin".into())),
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait(self.stdin.as_raw_fd(), libc::POLLOUT, deadline).map_err(|e| classify(sent, e))?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(classify(sent, format!("write MCP stdin: {e}"))),
            }
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, budget: &mut usize, deadline: Instant) -> Result<serde_json::Value> {
        let mut frame = Vec::new();
        loop {
            remaining(deadline)?;
            match self.stdout.fill_buf() {
                Ok([]) => return Err("MCP server closed stdout before its response".into()),
                Ok(buf) => {
                    let end = buf.iter().position(|b| *b == b'\n');
                    let len = end.map_or(buf.len(), |i| i + 1);
                    *budget = budget.checked_sub(len).ok_or("MCP response exceeds 2 MiB")?;
                    frame.extend_from_slice(&buf[..len]);
                    self.stdout.consume(len);
                    if end.is_some() {
                        if frame.iter().all(u8::is_ascii_whitespace) {
                            frame.clear();
                            continue;
                        }
                        return serde_json::from_slice(&frame).map_err(|e| format!("invalid MCP stdio JSON: {e}"));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    wait(self.stdout.get_ref().as_raw_fd(), libc::POLLIN, deadline)?
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read MCP stdout: {e}")),
            }
        }
    }
}

impl Drop for StdioPeer {
    fn drop(&mut self) {
        // SAFETY: process_group(0) created this child's group and we have not reaped its pid.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}
