//! Workspace tools executing directly in the local host environment.
use crate::{context, fs_util, mcp, patch, Result};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet, VecDeque},
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const FILE_LIMIT: usize = 8 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 400;
const DEFAULT_READ_BYTES: usize = 32 * 1024;
const MAX_LINE_COUNT_SCAN_BYTES: usize = 16 * 1024 * 1024;
const GREP_FILE_LIMIT: u64 = 2 * 1024 * 1024;
const GREP_MAX_SCAN_FILES: usize = 10_000;
const MAX_EDIT_LINES_OPS: usize = 64;
pub(crate) const OUTPUT_LIMIT: usize = 128 * 1024; // per stream (half head + half tail on middle truncation)
pub(crate) const HALF_OUTPUT: usize = OUTPUT_LIMIT / 2;
const DEFAULT_SHELL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SHELL_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn line_hash_byte(line: &str) -> u8 {
    let trimmed = line.trim_end_matches('\r').trim();
    let mut h: u32 = 0x811c_9dc5;
    for &b in trimmed.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    ((h ^ (h >> 8) ^ (h >> 16) ^ (h >> 24)) & 0xff) as u8
}

pub(crate) fn format_hashline(line_no_1based: usize, line: &str) -> String {
    format!("{line_no_1based}:{:02x}|{}", line_hash_byte(line), line.trim_end_matches('\r'))
}

pub(crate) fn format_hash_window(lines: &[String], start_0based: usize, end_0based: usize) -> String {
    let end = end_0based.min(lines.len());
    let start = start_0based.min(end);
    (start..end).map(|i| format_hashline(i + 1, &lines[i])).collect::<Vec<_>>().join("\n")
}

/// Locate the closest window in `lines` matching `query_lines` for recovery diagnostics.
pub(crate) fn find_nearest_window(lines: &[String], query_lines: &[&str], max_lines: usize) -> Option<(usize, usize)> {
    if lines.is_empty() {
        return None;
    }
    let q: Vec<&str> = query_lines.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if q.is_empty() {
        return None;
    }
    let window_len = q.len().min(lines.len()).max(1);
    let mut best_score = 0usize;
    let mut best_pos = 0usize;
    for start in 0..=lines.len().saturating_sub(window_len) {
        let mut score = 0usize;
        for (offset, needle) in q.iter().take(window_len).enumerate() {
            let hay = lines[start + offset].trim();
            if hay == *needle {
                score += 100;
            } else if !hay.is_empty() && (hay.contains(needle) || needle.contains(hay)) {
                score += 35;
            } else {
                let mut shared_words = 0usize;
                for w in needle.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| w.len() >= 3) {
                    if hay.contains(w) {
                        shared_words += 1;
                    }
                }
                score += shared_words * 10;
            }
        }
        if score > best_score {
            best_score = score;
            best_pos = start;
        }
    }
    if best_score == 0 {
        // Fall back to single-line best match anywhere in the file.
        for (idx, line) in lines.iter().enumerate() {
            let hay = line.trim();
            if hay.is_empty() {
                continue;
            }
            for needle in &q {
                if hay == *needle {
                    let s = idx.saturating_sub(3);
                    let e = (idx + 4).min(lines.len());
                    return Some((s, e));
                }
            }
        }
        return None;
    }
    let pad = 3usize;
    let s = best_pos.saturating_sub(pad);
    let e = (best_pos + window_len + pad).min(lines.len());
    let capped_e = e.min(s.saturating_add(max_lines.max(1)));
    Some((s, capped_e))
}

pub(crate) fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ ... final byte 0x40..=0x7E
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() {
                        i = j + 1;
                        continue;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... BEL or ST (ESC \)
                    let mut j = i + 2;
                    while j < bytes.len() {
                        if bytes[j] == 0x07 {
                            j += 1;
                            break;
                        }
                        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
                b'(' | b')' | b'*' | b'+' if i + 2 < bytes.len() => {
                    i += 3;
                    continue;
                }
                c if (0x40..=0x5f).contains(&c) || matches!(c, b'=' | b'>' | b'<') => {
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn field<'a>(action: &'a Value, key: &str) -> Result<&'a str> {
    action[key].as_str().ok_or_else(|| format!("expected string field {key}"))
}

pub(crate) fn resolve_local_path(workspace: &Path, raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("path must be nonempty without NUL bytes".into());
    }
    let expanded = if raw == "~" {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?;
        PathBuf::from(home)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(raw)
    };
    Ok(if expanded.is_absolute() { expanded } else { workspace.join(expanded) })
}

pub(crate) fn open_regular_local(path: &Path) -> Result<(File, Metadata)> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open file: {e}"))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("expected a regular file".into());
    }
    Ok((f, meta))
}

fn load(path: &Path) -> Result<(String, Metadata)> {
    let (f, meta) = open_regular_local(path)?;
    if meta.len() > FILE_LIMIT as u64 {
        return Err("file exceeds 8 MiB; pass offset and limit to read a line range".into());
    }
    let mut bytes = Vec::new();
    f.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|e| format!("read file: {e}"))?;
    if bytes.len() > FILE_LIMIT {
        return Err("file exceeds 8 MiB; pass offset and limit to read a line range".into());
    }
    Ok((String::from_utf8(bytes).map_err(|_| "file is not UTF-8 text")?, meta))
}

fn count_remaining_lines(reader: &mut BufReader<File>, mut prev_ended_with_nl: bool) -> (usize, bool) {
    let mut rem_lines = 0usize;
    let mut scanned = 0usize;
    let mut buf = [0u8; 8192];
    let mut capped = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let slice = &buf[..n];
                for &b in slice {
                    if b == b'\n' {
                        rem_lines += 1;
                    }
                    prev_ended_with_nl = b == b'\n';
                }
                scanned += n;
                if scanned >= MAX_LINE_COUNT_SCAN_BYTES {
                    capped = true;
                    break;
                }
            }
            Err(_) => {
                capped = true;
                break;
            }
        }
    }
    if !prev_ended_with_nl && scanned > 0 {
        rem_lines += 1;
    }
    (rem_lines, capped)
}

fn load_slice(path: &Path, offset: Option<usize>, limit: Option<usize>, line_numbers: bool) -> Result<String> {
    if offset.is_none() && limit.is_none() && !line_numbers {
        return load(path).map(|(text, _)| text);
    }
    let start_line = match offset {
        Some(0) => return Err("read_file offset must be >= 1".into()),
        Some(n) => n,
        None => 1,
    };
    let explicit_limit = limit;
    if explicit_limit == Some(0) {
        return Err("read_file limit must be >= 1".into());
    }
    let auto_cap = line_numbers && explicit_limit.is_none();
    let max_lines = explicit_limit.unwrap_or(if auto_cap { DEFAULT_READ_LINES } else { usize::MAX });
    let max_bytes = if auto_cap { DEFAULT_READ_BYTES } else { FILE_LIMIT };

    let (f, _) = open_regular_local(path)?;
    let mut reader = BufReader::new(f);
    let mut line_buf = Vec::new();
    let mut out = String::new();
    let mut line_no = 0usize;
    let mut end_line = 0usize;
    let mut more = false;
    let mut last_read_ended_nl = true;
    loop {
        line_buf.clear();
        // Bound each individual line read to avoid unbounded allocation on minified files.
        let read = (&mut reader)
            .take(FILE_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("read file: {e}"))?;
        if read == 0 {
            break;
        }
        if line_buf.len() > FILE_LIMIT {
            return Err("file line exceeds 8 MiB".into());
        }
        let line_str = std::str::from_utf8(&line_buf).map_err(|_| "file is not UTF-8 text")?;
        line_no += 1;
        let ended_nl = line_str.ends_with('\n');
        last_read_ended_nl = ended_nl;
        if line_no < start_line {
            continue;
        }
        let emitted = end_line.saturating_sub(start_line.saturating_sub(1));
        if emitted >= max_lines {
            more = true;
            break;
        }
        if line_numbers {
            let clean = line_str.trim_end_matches('\n').trim_end_matches('\r');
            let formatted =
                format!("{line_no}:{:02x}|{clean}{}", line_hash_byte(clean), if ended_nl { "\n" } else { "" });
            if !out.is_empty() && out.len().saturating_add(formatted.len()) > max_bytes {
                more = true;
                break;
            }
            if out.is_empty() && formatted.len() > FILE_LIMIT {
                return Err("selected line exceeds 8 MiB".into());
            }
            out.push_str(&formatted);
            end_line = line_no;
        } else {
            if out.len().saturating_add(line_str.len()) > FILE_LIMIT {
                if out.is_empty() {
                    return Err("selected line exceeds 8 MiB".into());
                }
                more = true;
                break;
            }
            out.push_str(line_str);
            end_line = line_no;
        }
    }
    if line_no == 0 && line_numbers {
        return Ok("(empty file; 0 lines)".into());
    }
    if end_line < start_line && line_numbers {
        return Ok(format!("[offset {start_line} exceeds file length ({line_no} lines)]"));
    }
    if more && end_line >= start_line {
        let next_offset = end_line + 1;
        // `line_no` already includes the peeked line that triggered `more`.
        let (rem_nls, capped) = count_remaining_lines(&mut reader, last_read_ended_nl);
        let total = if !last_read_ended_nl { line_no } else { line_no.saturating_add(rem_nls) };
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let plus = if capped { "+" } else { "" };
        out.push_str(&format!(
            "[showing lines {start_line}-{end_line}; more lines available] (total {total}{plus} lines; pass offset={next_offset} to read more)"
        ));
    }
    Ok(out)
}

struct Staged(PathBuf);
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn version(m: &Metadata) -> (u64, u64, u64, i64, i64) {
    (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())
}

fn split_lines_preserve_eol(text: &str) -> (Vec<String>, &'static str, bool) {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if text.is_empty() {
        return (Vec::new(), eol, true);
    }
    let trailing_nl = text.ends_with('\n');
    let mut lines: Vec<String> = text.split('\n').map(|s| s.strip_suffix('\r').unwrap_or(s).to_owned()).collect();
    if trailing_nl && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    (lines, eol, trailing_nl)
}

fn join_lines_with_eol(lines: &[String], eol: &str, trailing_nl: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join(eol);
    if trailing_nl {
        out.push_str(eol);
    }
    out
}

fn resolve_edit_target(path: &Path) -> Result<PathBuf> {
    // Resolve symlinks so edits modify the underlying target rather than replacing the link.
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path).map_err(|e| format!("resolve symlink: {e}")),
        Ok(_) => Ok(path.to_path_buf()),
        Err(e) => Err(format!("open file: {e}")),
    }
}

fn atomic_publish_file(target: &Path, updated: &str, original: Option<&Metadata>) -> Result<()> {
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).ok_or("path must name a file")?;
    let tmp = parent.join(format!(".teamagents-{}", uuid::Uuid::new_v4()));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("stage edit: {e}"))?;
    let staged = Staged(tmp);
    f.write_all(updated.as_bytes()).map_err(|e| format!("stage edit: {e}"))?;
    if let Some(meta) = original {
        f.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o777))
            .map_err(|e| format!("set file mode: {e}"))?;
        let now = fs::symlink_metadata(target).map_err(|e| format!("check file before replacing: {e}"))?;
        if version(&now) != version(meta) {
            return Err("file changed while editing; not replaced".into());
        }
        fs::rename(&staged.0, target).map_err(|e| format!("publish edit: {e}"))?;
    } else {
        // Publish the complete inode only if the name is still absent, even against external creators.
        fs::hard_link(&staged.0, target).map_err(|e| format!("create file (must be absent): {e}"))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct LineAnchor {
    line: usize,
    hash: u8,
}

fn parse_line_anchor(raw: &str) -> Result<LineAnchor> {
    let trimmed = raw.trim();
    let (num_str, hex_str) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('#'))
        .ok_or_else(|| format!("invalid line anchor {raw:?}; expected LINE:HASH (e.g. \"12:a3\")"))?;
    let line = num_str
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| format!("invalid 1-based line number in anchor {raw:?}"))?;
    let hex_str = hex_str.trim();
    if hex_str.len() != 2 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid 2-hex-digit hash in anchor {raw:?}"));
    }
    let hash = u8::from_str_radix(hex_str, 16).map_err(|_| format!("invalid hex hash in anchor {raw:?}"))?;
    Ok(LineAnchor { line, hash })
}

fn strip_echoed_hash_prefix(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && i < 7 && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i + 3 >= bytes.len() {
        return None;
    }
    if !matches!(bytes[i], b':' | b'#')
        || !bytes[i + 1].is_ascii_hexdigit()
        || !bytes[i + 2].is_ascii_hexdigit()
        || bytes[i + 3] != b'|'
    {
        return None;
    }
    Some(&line[i + 4..])
}

fn split_replacement_lines(content: &str) -> Vec<String> {
    let stripped_eol = content.strip_suffix("\r\n").or_else(|| content.strip_suffix('\n')).unwrap_or(content);
    let mut raw_lines: Vec<&str> = stripped_eol.split('\n').map(|s| s.strip_suffix('\r').unwrap_or(s)).collect();
    let has_nonempty = raw_lines.iter().any(|l| !l.trim().is_empty());
    if has_nonempty && raw_lines.iter().all(|l| l.trim().is_empty() || strip_echoed_hash_prefix(l).is_some()) {
        raw_lines = raw_lines.into_iter().map(|l| strip_echoed_hash_prefix(l).unwrap_or(l)).collect();
    }
    raw_lines.into_iter().map(str::to_owned).collect()
}

fn edit_lines(path: &Path, display_path: &str, edits_val: &Value) -> Result<String> {
    let edits_arr = edits_val.as_array().ok_or("edit_lines requires edits array")?;
    if edits_arr.is_empty() || edits_arr.len() > MAX_EDIT_LINES_OPS {
        return Err(format!("edit_lines requires 1 to {MAX_EDIT_LINES_OPS} edits"));
    }
    let target = resolve_edit_target(path)?;
    let (original, meta) = load(&target)?;
    let (mut lines, eol, mut trailing_nl) = split_lines_preserve_eol(&original);

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Mode {
        InsertBefore,
        Replace,
        Delete,
        InsertAfter,
    }
    struct ParsedEdit {
        mode: Mode,
        start_idx: usize, // 0-based line index for splice/check
        end_idx: usize,   // 0-based exclusive end for replace/delete, or == start_idx for inserts
        raw_start: usize,
        raw_end: usize,
        replacement: Vec<String>,
    }

    let validate_anchor = |raw: &str| -> Result<usize> {
        let a = parse_line_anchor(raw)?;
        if a.line > lines.len() {
            let s = lines.len().saturating_sub(6);
            let ctx = format_hash_window(&lines, s, lines.len());
            return Err(format!(
                "line {} out of bounds (file has {} lines). Tail of file:\n{ctx}",
                a.line,
                lines.len()
            ));
        }
        let actual = line_hash_byte(&lines[a.line - 1]);
        if actual != a.hash {
            let s = (a.line - 1).saturating_sub(4);
            let e = (a.line + 5).min(lines.len());
            let ctx = format_hash_window(&lines, s, e);
            return Err(format!(
                "stale hash mismatch at {raw} (expected current hash {:02x} for line {}). Current lines:\n{ctx}",
                actual, a.line
            ));
        }
        Ok(a.line)
    };

    let mut parsed = Vec::with_capacity(edits_arr.len());
    for item in edits_arr {
        let mode_str = item.get("mode").and_then(Value::as_str).unwrap_or("replace");
        let mode = match mode_str {
            "replace" => Mode::Replace,
            "insert_after" => Mode::InsertAfter,
            "insert_before" => Mode::InsertBefore,
            "delete" => Mode::Delete,
            other => return Err(format!("invalid edit_lines mode {other:?}")),
        };
        let start_raw = item.get("start").and_then(Value::as_str).ok_or("edit_lines entry requires start anchor")?;
        let start_line = validate_anchor(start_raw)?;
        let end_line = match item.get("end").filter(|v| !v.is_null()).and_then(Value::as_str) {
            Some(end_raw) => {
                let end_line = validate_anchor(end_raw)?;
                if end_line < start_line {
                    return Err(format!("edit_lines end line {end_line} precedes start line {start_line}"));
                }
                if matches!(mode, Mode::InsertAfter | Mode::InsertBefore) && end_line != start_line {
                    return Err("insert_before and insert_after edits cannot span multiple lines".into());
                }
                end_line
            }
            None => start_line,
        };
        let replacement = match mode {
            Mode::Delete => Vec::new(),
            Mode::Replace | Mode::InsertAfter | Mode::InsertBefore => {
                let content = item
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("edit_lines {mode_str} requires content string"))?;
                split_replacement_lines(content)
            }
        };
        let (start_idx, end_idx) = match mode {
            Mode::InsertBefore => (start_line - 1, start_line - 1),
            Mode::InsertAfter => (start_line, start_line),
            Mode::Replace | Mode::Delete => (start_line - 1, end_line),
        };
        parsed.push(ParsedEdit { mode, start_idx, end_idx, raw_start: start_line, raw_end: end_line, replacement });
    }

    // Check conflicts before mutating: disallow overlapping replace/delete ranges, inserts inside
    // replaced/deleted ranges, or duplicate insertion mode at the exact same line.
    for i in 0..parsed.len() {
        for j in (i + 1)..parsed.len() {
            let (a, b) = (&parsed[i], &parsed[j]);
            match (a.mode, b.mode) {
                (Mode::Replace | Mode::Delete, Mode::Replace | Mode::Delete) => {
                    if a.raw_start <= b.raw_end && b.raw_start <= a.raw_end {
                        return Err(format!(
                            "overlapping edits at lines {}-{} and {}-{}",
                            a.raw_start, a.raw_end, b.raw_start, b.raw_end
                        ));
                    }
                }
                (Mode::Replace | Mode::Delete, Mode::InsertBefore | Mode::InsertAfter) => {
                    if b.raw_start >= a.raw_start && b.raw_start <= a.raw_end {
                        return Err(format!(
                            "conflicting insert at line {} inside modified range {}-{}",
                            b.raw_start, a.raw_start, a.raw_end
                        ));
                    }
                }
                (Mode::InsertBefore | Mode::InsertAfter, Mode::Replace | Mode::Delete) => {
                    if a.raw_start >= b.raw_start && a.raw_start <= b.raw_end {
                        return Err(format!(
                            "conflicting insert at line {} inside modified range {}-{}",
                            a.raw_start, b.raw_start, b.raw_end
                        ));
                    }
                }
                _ => {
                    if a.mode == b.mode && a.raw_start == b.raw_start {
                        return Err(format!("duplicate insert at line {}", a.raw_start));
                    }
                }
            }
        }
    }

    // Apply bottom-up so earlier line indices remain valid, and when `insert_after(L)` and
    // `insert_before(L+1)` share splice index `L`, applying `insert_before` first keeps order `[insert_after, insert_before]`.
    let order_key = |e: &ParsedEdit| (e.start_idx, matches!(e.mode, Mode::InsertBefore) as u8, e.mode as u8);
    parsed.sort_by_key(|a| std::cmp::Reverse(order_key(a)));

    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut focus_start = usize::MAX;
    let mut focus_end = 0usize;
    for edit in parsed {
        let removed = edit.end_idx - edit.start_idx;
        let added = edit.replacement.len();
        dels += removed;
        adds += added;
        focus_start = focus_start.min(edit.start_idx);
        let delta = added as isize - removed as isize;
        focus_end = ((focus_end as isize + delta).max((edit.start_idx + added) as isize)) as usize;
        lines.splice(edit.start_idx..edit.end_idx, edit.replacement);
    }
    if lines.is_empty() {
        trailing_nl = false;
    } else if original.is_empty() {
        trailing_nl = true;
    }
    let updated = join_lines_with_eol(&lines, eol, trailing_nl);
    if updated.len() > FILE_LIMIT {
        return Err("edited file exceeds 8 MiB".into());
    }
    atomic_publish_file(&target, &updated, Some(&meta))?;

    let preview_s = focus_start.saturating_sub(1);
    let preview_e = (focus_end + 1).min(lines.len()).min(preview_s + 40);
    let snippet = format_hash_window(&lines, preview_s, preview_e);
    if snippet.is_empty() {
        Ok(format!("Updated {display_path} (+{adds}/-{dels}, {} lines total)", lines.len()))
    } else {
        Ok(format!("Updated {display_path} (+{adds}/-{dels}, {} lines total)\n{snippet}", lines.len()))
    }
}

fn unique_trailing_ws_range(text: &str, old: &str) -> Option<(usize, usize)> {
    let old_norm = old.replace("\r\n", "\n");
    let old_has_trailing_nl = old_norm.ends_with('\n');
    let mut old_lines: Vec<&str> = old_norm.split('\n').collect();
    if old_has_trailing_nl && old_lines.last().is_some_and(|l| l.is_empty()) {
        old_lines.pop();
    }
    if old_lines.is_empty() {
        return None;
    }
    // Split `text` tracking exact byte offsets of each line.
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0usize;
    for part in text.split('\n') {
        let len = part.len();
        let clean = part.strip_suffix('\r').unwrap_or(part);
        spans.push((pos, pos + len, clean));
        pos += len + 1;
    }
    if text.ends_with('\n') && spans.last().is_some_and(|s| s.2.is_empty()) {
        spans.pop();
    }
    if old_lines.len() > spans.len() {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for start in 0..=spans.len() - old_lines.len() {
        let matches = (0..old_lines.len()).all(|k| spans[start + k].2.trim_end() == old_lines[k].trim_end());
        if matches {
            if found.is_some() {
                return None; // ambiguous
            }
            let byte_start = spans[start].0;
            let mut byte_end = spans[start + old_lines.len() - 1].1;
            if old_has_trailing_nl && text[byte_end..].starts_with('\n') {
                byte_end += 1;
            }
            found = Some((byte_start, byte_end));
        }
    }
    found
}

fn edit(path: &Path, old: &str, new: &str, replace_all: bool) -> Result<String> {
    if old.len() > FILE_LIMIT || new.len() > FILE_LIMIT {
        return Err("edit exceeds 8 MiB".into());
    }
    if old.is_empty() {
        let _ = path.file_name().ok_or("path must name a file")?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or("path must name a file")?;
        if fs::symlink_metadata(path).is_ok() {
            return Err("create file (must be absent): already exists".into());
        }
        fs::create_dir_all(parent).map_err(|e| format!("create parent dirs: {e}"))?;
        atomic_publish_file(path, new, None)?;
        let line_cnt = new.lines().count();
        return Ok(format!("wrote {} bytes ({line_cnt} lines)", new.len()));
    }

    let target = resolve_edit_target(path)?;
    let (mut text, meta) = load(&target)?;
    let (replaced_from_start, replaced_end_in_new) = if replace_all {
        let count = text.matches(old).count();
        if count == 0 {
            let (lines, _, _) = split_lines_preserve_eol(&text);
            let q: Vec<&str> = old.lines().collect();
            let hint = find_nearest_window(&lines, &q, 16)
                .map(|(s, e)| format!("\nClosest region:\n{}", format_hash_window(&lines, s, e)))
                .unwrap_or_default();
            return Err(format!("old text was not found in {}{hint}", path.display()));
        }
        let updated = text.replace(old, new);
        if updated.len() > FILE_LIMIT {
            return Err("edited file exceeds 8 MiB".into());
        }
        let updated_len = updated.len();
        atomic_publish_file(&target, &updated, Some(&meta))?;
        return Ok(format!("wrote {updated_len} bytes ({count} occurrences replaced)"));
    } else if let Some(start) = text.find(old) {
        // Count overlapping matches too (e.g. 'aa' in 'aaa').
        let step = old.chars().next().map_or(0, char::len_utf8);
        if text[start + step..].contains(old) {
            let mut match_lines = Vec::new();
            let mut search_pos = 0usize;
            while let Some(rel) = text[search_pos..].find(old) {
                let abs = search_pos + rel;
                let line_1based = text[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                match_lines.push(line_1based.to_string());
                if match_lines.len() >= 20 {
                    match_lines.push("...".into());
                    break;
                }
                search_pos = abs + step.max(1);
            }
            return Err(format!(
                "old text is not unique (matches at lines {}); add surrounding context, pass replace_all:true, or use edit_lines",
                match_lines.join(", ")
            ));
        }
        if text.len() - old.len() + new.len() > FILE_LIMIT {
            return Err("edited file exceeds 8 MiB".into());
        }
        text.replace_range(start..start + old.len(), new);
        (start, start + new.len())
    } else if text.contains("\r\n") && !old.contains('\r') {
        let old_crlf = old.replace('\n', "\r\n");
        let new_crlf = if !new.contains("\r\n") { new.replace('\n', "\r\n") } else { new.to_owned() };
        let start = text.find(&old_crlf);
        if let Some(s) = start {
            let step = old_crlf.chars().next().map_or(0, char::len_utf8);
            if text[s + step..].contains(&old_crlf) {
                return Err("old text is not unique (multiple CRLF matches); add context or use edit_lines".into());
            }
            if text.len() - old_crlf.len() + new_crlf.len() > FILE_LIMIT {
                return Err("edited file exceeds 8 MiB".into());
            }
            text.replace_range(s..s + old_crlf.len(), &new_crlf);
            (s, s + new_crlf.len())
        } else if let Some((s, e)) = unique_trailing_ws_range(&text, old) {
            let rep =
                if text.contains("\r\n") && !new.contains('\r') { new.replace('\n', "\r\n") } else { new.to_owned() };
            if text.len() - (e - s) + rep.len() > FILE_LIMIT {
                return Err("edited file exceeds 8 MiB".into());
            }
            text.replace_range(s..e, &rep);
            (s, s + rep.len())
        } else {
            let (lines, _, _) = split_lines_preserve_eol(&text);
            let q: Vec<&str> = old.lines().collect();
            let hint = find_nearest_window(&lines, &q, 16)
                .map(|(s, e)| format!("\nClosest region:\n{}", format_hash_window(&lines, s, e)))
                .unwrap_or_default();
            return Err(format!(
                "old text was not found in {}{hint}\nRe-read or use edit_lines with exact LINE:HASH anchors.",
                path.display()
            ));
        }
    } else if let Some((s, e)) = unique_trailing_ws_range(&text, old) {
        if text.len() - (e - s) + new.len() > FILE_LIMIT {
            return Err("edited file exceeds 8 MiB".into());
        }
        text.replace_range(s..e, new);
        (s, s + new.len())
    } else {
        let (lines, _, _) = split_lines_preserve_eol(&text);
        let q: Vec<&str> = old.lines().collect();
        let hint = find_nearest_window(&lines, &q, 16)
            .map(|(s, e)| format!("\nClosest region:\n{}", format_hash_window(&lines, s, e)))
            .unwrap_or_default();
        return Err(format!(
            "old text was not found in {}{hint}\nRe-read or use edit_lines with exact LINE:HASH anchors.",
            path.display()
        ));
    };

    atomic_publish_file(&target, &text, Some(&meta))?;
    let bytes = text.len();
    let start_line_0 = text[..replaced_from_start.min(bytes)].bytes().filter(|&b| b == b'\n').count();
    let end_line_0 = text[..replaced_end_in_new.min(bytes)].bytes().filter(|&b| b == b'\n').count();
    let (lines, _, _) = split_lines_preserve_eol(&text);
    let w_start = start_line_0.saturating_sub(1);
    let w_end = (end_line_0 + 2).min(lines.len()).min(w_start + 24);
    let snippet = format_hash_window(&lines, w_start, w_end);
    if snippet.is_empty() {
        Ok(format!("wrote {bytes} bytes"))
    } else {
        Ok(format!("wrote {bytes} bytes\n{snippet}"))
    }
}

fn pipe() -> io::Result<(UnixStream, Stdio)> {
    let (r, w) = UnixStream::pair()?;
    r.set_nonblocking(true)?;
    Ok((r, Stdio::from(OwnedFd::from(w))))
}

#[derive(Default)]
pub(crate) struct StreamBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_bytes: usize,
    omitted_lines: usize,
}

impl StreamBuffer {
    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize, usize, usize) {
        (self.head.len(), self.tail.len(), self.omitted_bytes, self.omitted_lines)
    }

    pub(crate) fn push(&mut self, mut chunk: &[u8]) {
        if self.head.len() < HALF_OUTPUT {
            let take = chunk.len().min(HALF_OUTPUT - self.head.len());
            self.head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= HALF_OUTPUT {
            let skip = chunk.len() - HALF_OUTPUT;
            self.omitted_bytes = self.omitted_bytes.saturating_add(self.tail.len()).saturating_add(skip);
            self.omitted_lines = self
                .omitted_lines
                .saturating_add(self.tail.iter().filter(|&&b| b == b'\n').count())
                .saturating_add(chunk[..skip].iter().filter(|&&b| b == b'\n').count());
            self.tail.clear();
            self.tail.extend(&chunk[skip..]);
        } else {
            let overflow = self.tail.len().saturating_add(chunk.len()).saturating_sub(HALF_OUTPUT);
            for _ in 0..overflow {
                if let Some(b) = self.tail.pop_front() {
                    self.omitted_bytes = self.omitted_bytes.saturating_add(1);
                    if b == b'\n' {
                        self.omitted_lines = self.omitted_lines.saturating_add(1);
                    }
                }
            }
            self.tail.extend(chunk);
        }
    }

    pub(crate) fn finish(self, label: &str) -> String {
        self.finish_with_stats(label).0
    }

    pub(crate) fn finish_with_stats(mut self, label: &str) -> (String, usize, usize, usize, usize) {
        if self.omitted_bytes == 0 {
            self.head.extend(self.tail);
            let len = self.head.len();
            return (String::from_utf8_lossy(&self.head).into_owned(), len, 0, 0, 0);
        }
        // Avoid splitting multi-byte UTF-8 sequences at the middle splice point.
        let mut head_end = self.head.len();
        if head_end > 0 {
            let mut back = 0;
            while back < 4 && head_end - back > 0 && (self.head[head_end - back - 1] & 0xC0) == 0x80 {
                back += 1;
            }
            if back > 0 && head_end > back {
                let lead = self.head[head_end - back - 1];
                let expected = lead.leading_ones() as usize;
                if back + 1 < expected {
                    head_end = head_end - back - 1;
                    self.omitted_bytes += back + 1;
                }
            } else if head_end > 0 && self.head[head_end - 1].leading_ones() >= 2 {
                head_end -= 1;
                self.omitted_bytes += 1;
            }
        }
        while self.tail.front().is_some_and(|&b| (b & 0xC0) == 0x80) {
            self.tail.pop_front();
            self.omitted_bytes += 1;
        }
        let tail_len = self.tail.len();
        let head = String::from_utf8_lossy(&self.head[..head_end]);
        let (tail_a, tail_b) = self.tail.as_slices();
        let mut tail_vec = Vec::with_capacity(tail_a.len() + tail_b.len());
        tail_vec.extend_from_slice(tail_a);
        tail_vec.extend_from_slice(tail_b);
        let tail = String::from_utf8_lossy(&tail_vec);
        let rendered = format!(
            "{head}\n[... {} bytes ({} lines) omitted from {label} ...]\n{tail}",
            self.omitted_bytes, self.omitted_lines
        );
        (rendered, head_end, tail_len, self.omitted_bytes, self.omitted_lines)
    }
}

const DRAIN_BATCH_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainState {
    Eof,
    WouldBlock,
    More,
}

// No blocking reader threads: even a descendant that escapes the group and inherits a writer cannot hold us open.
// Oversize output uses middle-truncation (head + tail preserved) so commands always finish with real exit codes.
// Bounding each drain batch prevents a saturated pipe from starving the opposite stream or timeout checks.
pub(crate) type ChunkCallback<'a> = &'a dyn Fn(&[u8]);

fn drain(
    stream: &mut UnixStream,
    buffer: &mut StreamBuffer,
    label: &str,
    on_chunk: Option<ChunkCallback<'_>>,
) -> Result<DrainState> {
    let mut buf = [0; 8192];
    let mut read_bytes = 0usize;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return Ok(DrainState::Eof),
            Ok(n) => {
                if let Some(cb) = on_chunk {
                    cb(&buf[..n]);
                }
                buffer.push(&buf[..n]);
                read_bytes += n;
                if read_bytes >= DRAIN_BATCH_BYTES {
                    return Ok(DrainState::More);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(DrainState::WouldBlock),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read shell {label}: {e}")),
        }
    }
}

fn exited(child: &Child) -> io::Result<bool> {
    // SAFETY: valid pid of our unreaped child and writable siginfo. WNOWAIT pins its group id through cleanup.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(libc::P_PID, child.id(), &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.si_pid() != 0)
        }
    }
}

fn poll_streams(out: Option<RawFd>, err: Option<RawFd>, wait: Duration) -> Result<()> {
    let mut fds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 2];
    let mut len = 0;
    for fd in [out, err].into_iter().flatten() {
        fds[len] = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        len += 1;
    }
    if len == 0 {
        thread::sleep(wait);
        return Ok(());
    }
    let ms = wait.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: `fds[..len]` holds valid open pipe fds for the duration of `poll`.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), len as libc::nfds_t, ms) };
    if rc == -1 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll shell output: {e}"));
        }
    }
    Ok(())
}

enum Payload<'a> {
    Shell(&'a str),
    Skill(PathBuf, Option<&'static str>, Vec<&'a str>),
}

fn run_host_command(
    workspace: &Path,
    payload: Payload<'_>,
    timeout: Duration,
    on_chunk: Option<ChunkCallback<'_>>,
) -> Result<String> {
    if !workspace.is_dir() {
        return Err("workspace is not a directory".into());
    }
    let (mut stdout, out_fd) = pipe().map_err(|e| format!("shell stdout: {e}"))?;
    let (mut stderr, err_fd) = pipe().map_err(|e| format!("shell stderr: {e}"))?;
    let mut cmd = match &payload {
        Payload::Shell(command) => {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", command]);
            c
        }
        Payload::Skill(script_path, interpreter, args) => {
            let mut c = match interpreter {
                Some(interp) => {
                    let mut c = Command::new(interp);
                    c.arg(script_path);
                    c
                }
                None => Command::new(script_path),
            };
            c.args(args);
            c
        }
    };
    cmd.current_dir(workspace).process_group(0).stdin(Stdio::null()).stdout(out_fd).stderr(err_fd);
    // SAFETY: close_range is async-signal-safe and marks inherited descriptors >= 3 CLOEXEC before exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ENOSYS) {
                    return Err(err);
                }
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("start command: {e}"))?;
    drop(cmd);
    let start = Instant::now();
    let (mut out, mut err) = (StreamBuffer::default(), StreamBuffer::default());
    let mut failure = (|| -> Result<()> {
        let (mut out_state, mut err_state) = (DrainState::WouldBlock, DrainState::WouldBlock);
        loop {
            if out_state != DrainState::Eof {
                out_state = drain(&mut stdout, &mut out, "stdout", on_chunk)?;
            }
            if err_state != DrainState::Eof {
                err_state = drain(&mut stderr, &mut err, "stderr", on_chunk)?;
            }
            if exited(&child).map_err(|e| format!("poll shell: {e}"))? {
                return Ok(());
            }
            let Some(remaining) = timeout.checked_sub(start.elapsed()) else {
                return Err(format!("shell timed out after {}ms (exit 124)", timeout.as_millis()));
            };
            if remaining.is_zero() {
                return Err(format!("shell timed out after {}ms (exit 124)", timeout.as_millis()));
            }
            if out_state != DrainState::More && err_state != DrainState::More {
                poll_streams(
                    (out_state != DrainState::Eof).then_some(stdout.as_raw_fd()),
                    (err_state != DrainState::Eof).then_some(stderr.as_raw_fd()),
                    remaining.min(Duration::from_millis(10)),
                )?;
            }
        }
    })()
    .err();
    // Stop background group members before reaping the leader so escaped processes cannot hang capture.
    // SAFETY: process_group(0) made the child's pid the pgid; waitid did not reap it.
    if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            failure = Some(format!("shell group cleanup failed: {error}"));
            let _ = child.kill();
        }
    }
    let status = child.wait().map_err(|e| format!("wait for shell: {e}"))?;
    if failure.is_none() {
        // Capture bytes already written, but never wait indefinitely for escaped writers.
        let end = Instant::now() + Duration::from_millis(200);
        failure = (|| -> Result<()> {
            let (mut out_state, mut err_state) = (DrainState::WouldBlock, DrainState::WouldBlock);
            loop {
                if out_state != DrainState::Eof {
                    out_state = drain(&mut stdout, &mut out, "stdout", on_chunk)?;
                }
                if err_state != DrainState::Eof {
                    err_state = drain(&mut stderr, &mut err, "stderr", on_chunk)?;
                }
                if out_state == DrainState::Eof && err_state == DrainState::Eof {
                    return Ok(());
                }
                if Instant::now() >= end {
                    return Err("shell descendants still hold output open; capture incomplete".into());
                }
                if out_state != DrainState::More && err_state != DrainState::More {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        })()
        .err();
    }
    let out_text = strip_ansi(&out.finish("stdout"));
    let err_text = strip_ansi(&err.finish("stderr"));
    let text = format!("stdout:\n{out_text}\nstderr:\n{err_text}");
    if let Some(e) = failure {
        Err(format!("{e}\n{text}"))
    } else if !status.success() {
        Err(format!("shell failed ({status})\n{text}"))
    } else {
        Ok(text)
    }
}

#[cfg(test)]
fn shell(workspace: &Path, command: &str, timeout: Duration) -> Result<String> {
    run_host_command(workspace, Payload::Shell(command), timeout, None)
}

fn opt_str<'a>(action: &'a Value, key: &str) -> Result<Option<&'a str>> {
    let Some(v) = action.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    v.as_str().ok_or_else(|| format!("expected string field {key}")).map(Some)
}

fn opt_bool(action: &Value, key: &str) -> Result<Option<bool>> {
    let Some(v) = action.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    v.as_bool().ok_or_else(|| format!("expected boolean field {key}")).map(Some)
}

fn glob_match_chars(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti, mut star, mut match_ti) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi + 2 < p.len() && p[pi] == '*' && p[pi + 1] == '*' && p[pi + 2] == '/' {
            // `**/` matches zero or more path segments.
            if glob_match_chars(&p[pi + 3..], &t[ti..]) {
                return true;
            }
            pi += 2;
            continue;
        }
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_match(pat: &str, text: &str) -> bool {
    if let (Some(open), Some(close)) = (pat.find('{'), pat.find('}')) {
        if open < close && !pat[open + 1..close].contains('{') {
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            return pat[open + 1..close]
                .split(',')
                .take(32)
                .any(|alt| glob_match(&format!("{prefix}{alt}{suffix}"), text));
        }
    }
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), text.chars().collect());
    glob_match_chars(&p, &t)
}

fn is_noise_dir(name: &str, path: &Path) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".tox"
            | ".ruff_cache"
            | ".next"
            | ".nuxt"
            | ".cache"
            | "dist"
            | "build"
    ) || (name == "target" && has_cache_tag(path))
}

fn list_dir(
    workspace: &Path,
    rel_path: Option<&str>,
    max_depth: usize,
    limit: usize,
    glob: Option<&str>,
) -> Result<String> {
    let clean_arg = rel_path.filter(|s| !s.trim().is_empty());
    let start_dir = match clean_arg {
        Some(p) => resolve_local_path(workspace, p)?,
        None => workspace.to_path_buf(),
    };
    let start_meta = fs::metadata(&start_dir).map_err(|e| format!("list dir: {e}"))?;
    if !start_meta.is_dir() {
        return Err("expected a directory".into());
    }
    let max_depth = max_depth.clamp(1, 8);
    let limit = limit.clamp(1, 1000);
    let prefix = clean_arg.filter(|&s| s != ".").map(PathBuf::from).unwrap_or_default();

    let mut items: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut visited = HashSet::new();
    visited.insert((start_meta.dev(), start_meta.ino()));
    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        dir: &Path,
        rel: &Path,
        depth: usize,
        max_depth: usize,
        limit: usize,
        glob: Option<&str>,
        visited: &mut HashSet<(u64, u64)>,
        items: &mut Vec<String>,
        truncated: &mut bool,
    ) -> Result<()> {
        if depth > max_depth || items.len() >= limit {
            if items.len() >= limit {
                *truncated = true;
            }
            return Ok(());
        }
        let mut children: BTreeMap<String, (PathBuf, bool, u64, (u64, u64))> = BTreeMap::new();
        for entry in fs::read_dir(dir).map_err(|e| format!("read dir: {e}"))? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".teamagents-") {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = fs::metadata(&p) else { continue };
            if !meta.is_dir() && !meta.is_file() {
                continue;
            }
            if meta.is_dir() && is_noise_dir(&name_str, &p) {
                continue;
            }
            children.insert(name_str.into_owned(), (p, meta.is_dir(), meta.len(), (meta.dev(), meta.ino())));
        }
        for (name_str, (p, is_dir, size, id)) in children {
            if items.len() >= limit {
                *truncated = true;
                return Ok(());
            }
            let child_rel = if rel.as_os_str().is_empty() { PathBuf::from(&name_str) } else { rel.join(&name_str) };
            if is_dir {
                if glob.is_none() {
                    items.push(format!("{}/", child_rel.display()));
                }
                if visited.insert(id) {
                    walk_dir(&p, &child_rel, depth + 1, max_depth, limit, glob, visited, items, truncated)?;
                }
            } else {
                let glob_ok = glob.is_none_or(|g| {
                    let rel_str = child_rel.to_string_lossy();
                    let target = if g.contains('/') { rel_str.as_ref() } else { name_str.as_str() };
                    glob_match(g, target)
                });
                if glob_ok {
                    items.push(format!("{} ({size} B)", child_rel.display()));
                }
            }
        }
        Ok(())
    }

    walk_dir(&start_dir, &prefix, 1, max_depth, limit, glob, &mut visited, &mut items, &mut truncated)?;
    if items.is_empty() {
        return Ok(match glob {
            Some(g) => format!("(no files matching `{g}`)"),
            None => "(empty directory)".into(),
        });
    }
    if truncated {
        items.push(format!("[truncated at {limit} entries]"));
    }
    Ok(items.join("\n"))
}

fn has_cache_tag(dir: &Path) -> bool {
    const TAG: [u8; 43] = *b"Signature: 8a477f597d28d172789f06886806bc55";
    let Ok(mut f) = File::open(dir.join("CACHEDIR.TAG")) else {
        return false;
    };
    let mut buf = [0u8; 43];
    f.read_exact(&mut buf).is_ok() && buf == TAG
}

fn clip_grep_line(line: &str) -> String {
    let trimmed = line.trim_end();
    if trimmed.len() > 300 {
        format!("{}...", &trimmed[..trimmed.floor_char_boundary(300)])
    } else {
        trimmed.to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
fn grep_single_file(
    path: &Path,
    display: &Path,
    needle: &str,
    case_insensitive: bool,
    context: usize,
    files_only: bool,
    limit: usize,
    matches: &mut Vec<String>,
    match_count: &mut usize,
    truncated: &mut bool,
) {
    let Ok((file, meta)) = open_regular_local(path) else { return };
    if meta.len() > GREP_FILE_LIMIT {
        return;
    }
    let mut raw = Vec::new();
    if file.take(GREP_FILE_LIMIT + 1).read_to_end(&mut raw).is_err()
        || raw.len() as u64 > GREP_FILE_LIMIT
        || raw.contains(&0)
    {
        return;
    }
    let Ok(text) = String::from_utf8(raw) else { return };
    let lines: Vec<&str> = text.lines().collect();
    if files_only {
        let hit = lines.iter().any(|line| {
            if case_insensitive {
                line.to_ascii_lowercase().contains(needle)
            } else {
                line.contains(needle)
            }
        });
        if hit {
            matches.push(display.display().to_string());
            *match_count += 1;
            if *match_count >= limit {
                *truncated = true;
            }
        }
        return;
    }
    if context == 0 {
        for (idx, line) in lines.iter().enumerate() {
            let hit = if case_insensitive { line.to_ascii_lowercase().contains(needle) } else { line.contains(needle) };
            if hit {
                matches.push(format!("{}:{}: {}", display.display(), idx + 1, clip_grep_line(line)));
                *match_count += 1;
                if *match_count >= limit {
                    *truncated = true;
                    break;
                }
            }
        }
        return;
    }
    let mut last_emitted_end: Option<usize> = None;
    for idx in 0..lines.len() {
        let hit = if case_insensitive {
            lines[idx].to_ascii_lowercase().contains(needle)
        } else {
            lines[idx].contains(needle)
        };
        if !hit {
            continue;
        }
        *match_count += 1;
        let win_start = idx.saturating_sub(context);
        let win_end = (idx + context + 1).min(lines.len());
        let actual_start = match last_emitted_end {
            Some(prev_end) if win_start <= prev_end => prev_end,
            Some(_) => {
                matches.push("--".into());
                win_start
            }
            None => win_start,
        };
        for (j, line_val) in lines.iter().enumerate().take(win_end).skip(actual_start) {
            let sep = if j == idx { ':' } else { '-' };
            matches.push(format!("{}:{}{sep} {}", display.display(), j + 1, clip_grep_line(line_val)));
        }
        last_emitted_end = Some(win_end);
        if *match_count >= limit {
            *truncated = true;
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_rg_grep(
    workspace: &Path,
    pattern: &str,
    rel_path: Option<&str>,
    start_path: &Path,
    is_single_file: bool,
    glob: Option<&str>,
    case_insensitive: bool,
    regex: bool,
    context: usize,
    files_only: bool,
    limit: usize,
) -> Option<Result<String>> {
    let mut cmd = Command::new("rg");
    cmd.current_dir(workspace).args([
        "--no-heading",
        "--color=never",
        "--no-messages",
        "--follow",
        "--max-filesize=2M",
    ]);
    if files_only {
        cmd.arg("--files-with-matches");
    } else {
        cmd.args(["--line-number", "--with-filename"]);
        if context > 0 {
            cmd.arg("-C").arg(context.to_string());
        }
    }
    if !regex {
        cmd.arg("-F");
    }
    if case_insensitive {
        cmd.arg("-i");
    }
    if let Some(g) = glob {
        cmd.arg("-g").arg(g);
    }
    let clean_arg = rel_path.filter(|s| !s.trim().is_empty() && *s != ".");
    let explicit_hidden = clean_arg.is_some_and(|p| p.split('/').any(|seg| seg.starts_with('.') && seg != "."));
    if is_single_file || explicit_hidden {
        cmd.args(["--no-ignore", "--hidden"]);
    } else {
        for noise in [".git", "node_modules", "__pycache__", ".venv", "venv", ".pytest_cache", ".mypy_cache"] {
            cmd.arg("-g").arg(format!("!{noise}/**"));
        }
    }
    let search_arg: Cow<'_, str> = match clean_arg {
        Some(p) if !Path::new(p).is_absolute() && !p.starts_with('~') => Cow::Borrowed(p),
        Some(_) => Cow::Owned(start_path.display().to_string()),
        None => Cow::Borrowed("."),
    };
    cmd.arg("--").arg(pattern).arg(search_arg.as_ref());
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return None,
    };
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let mut reader = BufReader::new(stdout);
    let mut out_lines = Vec::new();
    let mut hit_count = 0usize;
    let mut truncated = false;
    let mut line = String::new();
    let ws_prefix_slash = clean_arg.is_none().then_some("./");
    loop {
        line.clear();
        match (&mut reader).take(64 * 1024).read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let raw = line.trim_end_matches(['\r', '\n']);
                if raw == "--" {
                    if !out_lines.is_empty() {
                        out_lines.push("--".into());
                    }
                    continue;
                }
                if files_only {
                    let display = ws_prefix_slash.and_then(|p| raw.strip_prefix(p)).unwrap_or(raw);
                    if let Some(g) = glob {
                        let name = Path::new(display).file_name().and_then(|n| n.to_str()).unwrap_or(display);
                        let target = if g.contains('/') { display } else { name };
                        if !glob_match(g, target) && is_single_file {
                            continue;
                        }
                    }
                    out_lines.push(display.to_owned());
                    hit_count += 1;
                    if hit_count >= limit {
                        truncated = true;
                        break;
                    }
                    continue;
                }
                // Parse `path:line:text` or `path-line-text` cleanly using digits heuristic.
                let parsed = parse_rg_line(raw);
                if let Some((path_part, lno, is_match, content)) = parsed {
                    let display = ws_prefix_slash.and_then(|p| path_part.strip_prefix(p)).unwrap_or(path_part);
                    let sep = if is_match { ':' } else { '-' };
                    out_lines.push(format!("{display}:{lno}{sep} {}", clip_grep_line(content)));
                    if is_match {
                        hit_count += 1;
                        if hit_count >= limit {
                            truncated = true;
                            break;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    if truncated {
        let _ = child.kill();
    }
    let status = match child.wait() {
        Ok(s) => s,
        Err(_) => return None,
    };
    let mut err_text = String::new();
    let _ = stderr.take(4096).read_to_string(&mut err_text);
    if out_lines.is_empty() {
        if status.code() == Some(2) && !err_text.trim().is_empty() {
            return Some(Err(format!("grep_files error: {}", err_text.trim())));
        }
        if status.code() == Some(1) || status.success() {
            return Some(Ok(format!("No matches for `{pattern}`.")));
        }
        return None;
    }
    if truncated {
        out_lines.push(format!("[showing first {limit} matches]"));
    }
    Some(Ok(out_lines.join("\n")))
}

fn parse_rg_line(raw: &str) -> Option<(&str, &str, bool, &str)> {
    // Match `path:123:text` first (match line), else `path-123-text` (context line).
    let bytes = raw.as_bytes();
    for sep in *b":-" {
        for (idx, &b) in bytes.iter().enumerate() {
            if b == sep && idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
                let mut end = idx + 1;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == sep {
                    return Some((&raw[..idx], &raw[idx + 1..end], sep == b':', &raw[end + 1..]));
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn grep_files(
    workspace: &Path,
    pattern: &str,
    rel_path: Option<&str>,
    glob: Option<&str>,
    case_insensitive: bool,
    regex: bool,
    context: usize,
    files_only: bool,
    limit: usize,
) -> Result<String> {
    if pattern.is_empty() {
        return Err("grep_files requires nonempty pattern".into());
    }
    let clean_arg = rel_path.filter(|s| !s.trim().is_empty());
    let start_path = match clean_arg {
        Some(p) => resolve_local_path(workspace, p)?,
        None => workspace.to_path_buf(),
    };
    let start_meta = fs::metadata(&start_path).map_err(|e| format!("grep path: {e}"))?;
    let limit = limit.clamp(1, 500);
    let context = context.min(5);

    if let Some(rg_res) = try_rg_grep(
        workspace,
        pattern,
        clean_arg,
        &start_path,
        start_meta.is_file(),
        glob,
        case_insensitive,
        regex,
        context,
        files_only,
        limit,
    ) {
        return rg_res;
    }
    if regex {
        return Err(
            "regex search requires `rg` (ripgrep) on PATH; retry with regex:false for literal substring search".into(),
        );
    }

    let prefix = clean_arg.filter(|&s| s != ".").map(PathBuf::from).unwrap_or_default();
    let needle = if case_insensitive { pattern.to_ascii_lowercase() } else { pattern.to_owned() };

    let mut scanned = 0usize;
    let mut matches = Vec::new();
    let mut match_count = 0usize;
    let mut truncated = false;
    if start_meta.is_file() {
        let display = if prefix.as_os_str().is_empty() { start_path.clone() } else { prefix };
        let glob_ok = glob.is_none_or(|g| {
            let rel_str = display.to_string_lossy();
            let target = if g.contains('/') {
                rel_str.as_ref()
            } else {
                display.file_name().and_then(|n| n.to_str()).unwrap_or(rel_str.as_ref())
            };
            glob_match(g, target)
        });
        if glob_ok {
            grep_single_file(
                &start_path,
                &display,
                &needle,
                case_insensitive,
                context,
                files_only,
                limit,
                &mut matches,
                &mut match_count,
                &mut truncated,
            );
        }
    } else if start_meta.is_dir() {
        let mut visited = HashSet::new();
        visited.insert((start_meta.dev(), start_meta.ino()));
        let mut stack = vec![(start_path, prefix)];
        while let Some((dir, rel)) = stack.pop() {
            if match_count >= limit {
                truncated = true;
                break;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            let mut entries = Vec::new();
            for e in rd.flatten() {
                entries.push(e);
            }
            entries.sort_by_key(|e| e.file_name());
            let mut subdirs = Vec::new();
            for entry in entries {
                if scanned >= GREP_MAX_SCAN_FILES || match_count >= limit {
                    if match_count >= limit {
                        truncated = true;
                    }
                    break;
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with(".teamagents-") {
                    continue;
                }
                let child_rel = if rel.as_os_str().is_empty() { PathBuf::from(&name) } else { rel.join(&name) };
                let p = entry.path();
                let Ok(meta) = fs::metadata(&p) else { continue };
                if meta.is_dir() {
                    if is_noise_dir(&name_str, &p) {
                        continue;
                    }
                    if visited.insert((meta.dev(), meta.ino())) {
                        subdirs.push((p, child_rel));
                    }
                    continue;
                }
                if !meta.is_file() || meta.len() > GREP_FILE_LIMIT {
                    continue;
                }
                if let Some(g) = glob {
                    let rel_str = child_rel.to_string_lossy();
                    let target = if g.contains('/') { rel_str.as_ref() } else { name_str.as_ref() };
                    if !glob_match(g, target) {
                        continue;
                    }
                }
                scanned += 1;
                grep_single_file(
                    &p,
                    &child_rel,
                    &needle,
                    case_insensitive,
                    context,
                    files_only,
                    limit,
                    &mut matches,
                    &mut match_count,
                    &mut truncated,
                );
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    } else {
        return Err("grep path must be a regular file or directory".into());
    }
    if matches.is_empty() {
        return Ok(format!("No matches for `{pattern}`."));
    }
    if truncated {
        matches.push(format!("[showing first {limit} matches]"));
    }
    Ok(matches.join("\n"))
}

fn opt_usize(action: &Value, key: &str) -> Result<Option<usize>> {
    let Some(v) = action.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let n = v.as_u64().ok_or_else(|| format!("expected positive integer for {key}"))?;
    usize::try_from(n).map(Some).map_err(|_| format!("{key} out of range"))
}

fn shell_timeout(action: &Value) -> Result<Duration> {
    let Some(v) = action.get("timeout_ms").filter(|v| !v.is_null()) else {
        return Ok(DEFAULT_SHELL_TIMEOUT);
    };
    let ms = v.as_u64().ok_or("expected integer timeout_ms")?;
    if ms == 0 {
        return Err("timeout_ms must be positive".into());
    }
    Ok(Duration::from_millis(ms.clamp(100, MAX_SHELL_TIMEOUT.as_millis() as u64)))
}

fn resolve_skill_script(dir: &File, path: &str) -> Result<(PathBuf, Option<&'static str>)> {
    if !path.starts_with("scripts/")
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        || path.chars().any(char::is_control)
    {
        return Err("expected a relative skill path under scripts/".into());
    }
    let rel = Path::new(path);
    let parent_rel = rel.parent().ok_or("expected a relative skill path under scripts/")?;
    let file_name = rel.file_name().ok_or("expected a relative skill path under scripts/")?;
    let mut cur = dir.try_clone().map_err(|e| format!("open skill dir: {e}"))?;
    for comp in parent_rel.components() {
        let Component::Normal(part) = comp else {
            return Err("expected a relative skill path under scripts/".into());
        };
        cur = fs_util::checked_dir(dir, &cur, part)?;
    }
    let target = fs_util::fd_path(&cur).join(file_name);
    let file = fs_util::open_regular(dir, &target)?;
    let mode = file.metadata().map_err(|e| e.to_string())?.mode();
    let script_path = fs::read_link(fs_util::fd_path(&file)).map_err(|e| format!("resolve skill script: {e}"))?;
    drop(file);
    let interpreter = if mode & 0o111 != 0 {
        None
    } else {
        match rel.extension().and_then(OsStr::to_str) {
            Some("sh") => Some("/bin/sh"),
            Some("py") => Some("python3"),
            _ => return Err("skill script must be executable or a .sh or .py file".into()),
        }
    };
    Ok((script_path, interpreter))
}

pub(crate) fn execute_skill(
    workspace: &Path,
    action: &Value,
    on_chunk: Option<ChunkCallback<'_>>,
    activated: &[String],
) -> Result<String> {
    let dir = context::authorized_skill_dir(workspace, field(action, "name")?, activated)?;
    match field(action, "op")? {
        "run_skill_script" => {
            let args = match action.get("args").filter(|v| !v.is_null()) {
                None => Vec::new(),
                Some(value) => value
                    .as_array()
                    .ok_or("expected args to be an array of strings")?
                    .iter()
                    .map(|v| v.as_str().filter(|s| !s.contains('\0')).ok_or("invalid skill script argument"))
                    .collect::<std::result::Result<Vec<_>, _>>()?,
            };
            let (script_path, interpreter) = resolve_skill_script(&dir, field(action, "path")?)?;
            drop(dir);
            run_host_command(workspace, Payload::Skill(script_path, interpreter, args), DEFAULT_SHELL_TIMEOUT, on_chunk)
        }
        "read_skill" => context::read_open_skill(&dir, opt_str(action, "path")?),
        _ => Err("expected a skill operation".into()),
    }
}

pub(crate) fn execute_with_options(
    workspace: &Path,
    action: &Value,
    on_chunk: Option<ChunkCallback<'_>>,
) -> Result<String> {
    let op = field(action, "op")?;
    match op {
        "read_file" => {
            let offset = opt_usize(action, "offset")?;
            let limit = opt_usize(action, "limit")?;
            let line_numbers = opt_bool(action, "line_numbers")?.unwrap_or(true);
            let target = resolve_local_path(workspace, field(action, "path")?)?;
            load_slice(&target, offset, limit, line_numbers)
        }
        "edit_file" => {
            let target = resolve_local_path(workspace, field(action, "path")?)?;
            let replace_all = opt_bool(action, "replace_all")?.unwrap_or(false);
            edit(&target, field(action, "old")?, field(action, "new")?, replace_all)
        }
        "edit_lines" => {
            let raw_path = field(action, "path")?;
            let target = resolve_local_path(workspace, raw_path)?;
            edit_lines(&target, raw_path, &action["edits"])
        }
        "apply_patch" => patch::apply_patch(workspace, field(action, "patch")?),
        "list_dir" => {
            let rel_path = opt_str(action, "path")?;
            let glob = opt_str(action, "glob")?;
            let depth = opt_usize(action, "depth")?.unwrap_or(if glob.is_some() { 6 } else { 2 });
            let limit = opt_usize(action, "limit")?.unwrap_or(200);
            list_dir(workspace, rel_path, depth, limit, glob)
        }
        "grep_files" => {
            let pattern = field(action, "pattern")?;
            let rel_path = opt_str(action, "path")?;
            let glob = opt_str(action, "glob")?;
            let ci = opt_bool(action, "case_insensitive")?.unwrap_or(false);
            let regex = opt_bool(action, "regex")?.unwrap_or(false);
            let context = opt_usize(action, "context")?.unwrap_or(0);
            let files_only = opt_bool(action, "files_only")?.unwrap_or(false);
            let limit = opt_usize(action, "limit")?.unwrap_or(100);
            grep_files(workspace, pattern, rel_path, glob, ci, regex, context, files_only, limit)
        }
        "shell" => {
            run_host_command(workspace, Payload::Shell(field(action, "command")?), shell_timeout(action)?, on_chunk)
        }
        "read_skill" | "run_skill_script" => execute_skill(workspace, action, on_chunk, &[]),
        "mcp_list" => mcp::list_tools_text(opt_str(action, "server")?),
        "mcp_resources" => {
            mcp::resources_text(field(action, "server")?, opt_bool(action, "templates")?.unwrap_or(false))
        }
        "mcp_read_resource" => mcp::read_resource_text(field(action, "server")?, field(action, "uri")?),
        "mcp_call" => mcp::call_tool_text_bound(
            field(action, "server")?,
            field(action, "tool")?,
            action.get("arguments"),
            field(action, "server_revision")?,
        ),
        _ => Err("unknown workspace tool".into()),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn execute(workspace: &Path, action: &Value) -> Result<String> {
    execute_with_options(workspace, action, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{os::unix::fs::symlink, process::Command};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("teamagents-tools-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn edit(&self, path: &str, old: &str, new: &str) -> Result<String> {
            execute(&self.0, &json!({"op":"edit_file", "path":path,"old":old,"new":new}))
        }
        fn read(&self, path: &str) -> Result<String> {
            execute(&self.0, &json!({"op":"read_file","path":path,"line_numbers":false}))
        }
        fn read_hashlines(&self, path: &str) -> Result<String> {
            execute(&self.0, &json!({"op":"read_file","path":path}))
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unique_replacement_no_clobber_and_overlapping_matches() {
        let t = Temp::new();
        fs::create_dir(t.0.join("src")).unwrap();
        let p = "src/file";
        t.edit(p, "", "aaa beta").unwrap();
        assert!(t.edit(p, "", "overwrite").is_err());
        assert!(t.edit(p, "aa", "X").is_err());
        assert!(t.edit(p, "missing", "X").is_err());
        fs::set_permissions(t.0.join(p), fs::Permissions::from_mode(0o750)).unwrap();
        t.edit(p, "beta", "alpha").unwrap();
        assert_eq!(t.read(p).unwrap(), "aaa alpha");
        assert_eq!(fs::metadata(t.0.join(p)).unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::read_dir(t.0.join("src")).unwrap().count(), 1);
    }

    #[test]
    fn direct_local_paths_symlinks_hardlinks_and_special_or_large_files() {
        let (t, outside) = (Temp::new(), Temp::new());
        outside.edit("private", "", "untouched").unwrap();
        let abs_private = outside.0.join("private");
        symlink(&outside.0, t.0.join("dir")).unwrap();
        symlink(&abs_private, t.0.join("file_link")).unwrap();
        fs::hard_link(&abs_private, t.0.join("hard_alias")).unwrap();
        fs::create_dir_all(t.0.join(".git")).unwrap();
        fs::write(t.0.join(".git/config"), "[core]\n\tbare = false\n").unwrap();

        // Relative .., absolute paths, symlinks, hard links, and .git are directly accessible.
        let rel_outside = format!("../{}/private", outside.0.file_name().unwrap().to_str().unwrap());
        assert_eq!(t.read(&rel_outside).unwrap(), "untouched");
        assert_eq!(t.read(abs_private.to_str().unwrap()).unwrap(), "untouched");
        assert_eq!(t.read("dir/private").unwrap(), "untouched");
        assert_eq!(t.read("file_link").unwrap(), "untouched");
        assert_eq!(t.read("hard_alias").unwrap(), "untouched");
        assert!(t.read(".git/config").unwrap().contains("bare = false"));

        // Editing through a symlink modifies the target while keeping the symlink intact.
        t.edit("file_link", "untouched", "updated").unwrap();
        assert!(fs::symlink_metadata(t.0.join("file_link")).unwrap().file_type().is_symlink());
        assert_eq!(outside.read("private").unwrap(), "updated");
        t.edit(".git/config", "bare = false", "bare = true").unwrap();
        assert!(t.read(".git/config").unwrap().contains("bare = true"));
        t.edit("dir/created", "", "made").unwrap();
        assert_eq!(outside.read("created").unwrap(), "made");

        // `~` and `~/...` expand via HOME when set.
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home_path = PathBuf::from(&home);
            assert_eq!(resolve_local_path(&t.0, "~").unwrap(), home_path);
            assert_eq!(resolve_local_path(&t.0, "~/sub/file").unwrap(), home_path.join("sub/file"));
        }

        // Directories, FIFOs, oversized unpaginated reads, offset 0, and non-UTF-8 files are refused.
        assert!(t.read(".").is_err());
        assert!(t.edit(".", "", "bad").is_err());
        assert!(Command::new("mkfifo").arg(t.0.join("fifo")).status().unwrap().success());
        assert!(t.read("fifo").is_err());
        fs::write(t.0.join("big"), vec![b'x'; FILE_LIMIT + 1]).unwrap();
        assert!(t.read("big").unwrap_err().contains("8 MiB"));
        let mut sliced = String::new();
        for idx in 1..=130_000 {
            sliced.push_str(&format!("line-{idx:06}-payload-0123456789abcdef0123456789abcdef0123456789abcdef\n"));
        }
        assert!(sliced.len() > FILE_LIMIT);
        fs::write(t.0.join("sliced"), &sliced).unwrap();
        let page = execute(&t.0, &json!({"op":"read_file","path":"sliced","offset":129_990,"limit":5})).unwrap();
        assert!(
            page.contains("line-129990")
                && page.contains("line-129994")
                && !page.contains("line-129995")
                && page.contains("[showing lines 129990-129994; more lines available]")
        );
        assert!(execute(&t.0, &json!({"op":"read_file","path":"sliced","offset":0,"limit":5})).is_err());
        fs::write(t.0.join("binary"), [0xff]).unwrap();
        assert!(t.read("binary").is_err());
    }

    #[test]
    fn racing_creators_do_not_overwrite() {
        let t = Temp::new();
        let results = thread::scope(|s| {
            let a = s.spawn(|| t.edit("shared", "", "one"));
            let b = s.spawn(|| t.edit("shared", "", "two"));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(results.0.is_ok(), results.1.is_ok());
        assert_eq!(t.read("shared").unwrap(), if results.0.is_ok() { "one" } else { "two" });
    }

    #[test]
    fn shell_uses_workspace_and_reports_both_streams_and_exit() {
        let t = Temp::new();
        let canon = t.0.canonicalize().unwrap();
        let value = execute(&t.0, &json!({"op":"shell","command":"pwd; printf problem >&2; exit 7"})).unwrap_err();
        assert!(
            value.contains("status: 7")
                && value.contains(canon.to_str().unwrap())
                && value.contains("stderr:\nproblem"),
            "{value}"
        );
        let value = shell(&t.0, "env", Duration::from_secs(2)).unwrap();
        if let Ok(path_val) = std::env::var("PATH") {
            assert!(value.contains(&format!("PATH={path_val}")), "{value}");
        }
        if let Ok(home_val) = std::env::var("HOME") {
            assert!(value.contains(&format!("HOME={home_val}")), "{value}");
        }
    }

    #[test]
    fn output_and_hanging_process_trees_are_bounded() {
        let t = Temp::new();
        let start = Instant::now();
        // Large finite stdout/stderr succeeds via middle truncation, preserving head, tail, and real exit status.
        let flood = "printf 'HEAD-OUT\\n'; seq 1 30000; printf 'TAIL-OUT\\n'; \
             printf 'HEAD-ERR\\n' >&2; seq 1 30000 >&2; printf 'TAIL-ERR\\n' >&2"
            .to_string();
        let ok = shell(&t.0, &flood, Duration::from_secs(5)).unwrap();
        assert!(
            ok.contains("HEAD-OUT")
                && ok.contains("TAIL-OUT")
                && ok.contains("omitted from stdout")
                && ok.contains("HEAD-ERR")
                && ok.contains("TAIL-ERR")
                && ok.contains("omitted from stderr")
                && ok.len() < OUTPUT_LIMIT * 2 + 512,
            "{}",
            ok.chars().take(1000).collect::<String>()
        );
        for command in ["yes x", "yes x >&2"] {
            let flood_start = Instant::now();
            let err = shell(&t.0, command, Duration::from_millis(150)).unwrap_err();
            assert!(
                err.contains("timed out")
                    && err.contains("exit 124")
                    && err.len() < OUTPUT_LIMIT * 2 + 512
                    && flood_start.elapsed() < Duration::from_secs(2),
                "{}",
                err.chars().take(1000).collect::<String>()
            );
        }
        let err = execute(&t.0, &json!({"op":"shell","command":"(sleep 0.5; touch leaked) & wait","timeout_ms":100}))
            .unwrap_err();
        assert!(err.contains("timed out"));
        shell(&t.0, "(sleep 0.5; touch orphan) &", Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(600));
        assert!(!t.0.join("leaked").exists() && !t.0.join("orphan").exists());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn native_read_list_and_grep_work_with_local_paths_and_symlinks() {
        let (t, outside) = (Temp::new(), Temp::new());
        fs::create_dir_all(t.0.join("src")).unwrap();
        fs::create_dir_all(t.0.join(".git")).unwrap();
        fs::write(t.0.join(".git/config"), "Needle in git\n").unwrap();
        fs::write(t.0.join("src/main.rs"), "fn main() {\n    let Needle = 42;\n}\n").unwrap();
        fs::write(t.0.join("src/bin.dat"), b"\x00\x01binary").unwrap();
        fs::write(outside.0.join("ext.rs"), "let Needle = 99;\n").unwrap();
        symlink(&t.0, t.0.join("src/loop_self")).unwrap();
        symlink(outside.0.join("ext.rs"), t.0.join("src/ext.rs")).unwrap();

        let numbered = execute(&t.0, &json!({"op":"read_file","path":"src/main.rs"})).unwrap();
        let expected_numbered = format!(
            "1:{:02x}|fn main() {{\n2:{:02x}|    let Needle = 42;\n3:{:02x}|}}\n",
            line_hash_byte("fn main() {"),
            line_hash_byte("    let Needle = 42;"),
            line_hash_byte("}")
        );
        assert_eq!(numbered, expected_numbered);

        let listed = execute(&t.0, &json!({"op":"list_dir","depth":3})).unwrap();
        assert!(
            listed.contains("src/\n")
                && listed.contains("src/main.rs")
                && !listed.contains(".git/")
                && listed.contains("src/loop_self/"),
            "{listed}"
        );
        // Explicit path inside `.git` and `glob` filtering both work cleanly.
        let dot_git = execute(&t.0, &json!({"op":"list_dir","path":".git"})).unwrap();
        assert!(dot_git.contains(".git/config"), "{dot_git}");
        let rs_only = execute(&t.0, &json!({"op":"list_dir","glob":"*.rs"})).unwrap();
        assert!(rs_only.contains("src/main.rs") && !rs_only.contains("bin.dat"), "{rs_only}");

        let hits = execute(&t.0, &json!({"op":"grep_files","pattern":"needle","glob":"*.rs","case_insensitive":true}))
            .unwrap();
        assert!(hits.contains("src/main.rs:2:     let Needle = 42;"), "{hits}");
        assert!(hits.contains("src/ext.rs:1: let Needle = 99;"), "{hits}");
        assert!(!hits.contains(".git/config"), "{hits}");

        // Targeting a single file or .git directly also works.
        let git_hits = execute(&t.0, &json!({"op":"grep_files","pattern":"Needle","path":".git/config"})).unwrap();
        assert_eq!(git_hits, ".git/config:1: Needle in git");
    }

    #[test]
    fn hashline_edit_lines_ansi_strip_and_rich_edit_diagnostics_work() {
        let t = Temp::new();
        let mut big = String::new();
        for i in 1..=450 {
            big.push_str(&format!("line_{i}\n"));
        }
        fs::write(t.0.join("big.txt"), &big).unwrap();
        let page1 = t.read_hashlines("big.txt").unwrap();
        assert!(
            page1.contains("400:")
                && !page1.contains("401:")
                && page1.contains("[showing lines 1-400; more lines available]")
                && page1.contains("total 450 lines")
        );

        let code = "alpha\nbeta\ngamma\ndelta\n";
        fs::write(t.0.join("code.rs"), code).unwrap();
        let view = t.read_hashlines("code.rs").unwrap();
        let lines_tags: Vec<&str> = view.lines().map(|l| l.split('|').next().unwrap()).collect();

        // Batch edit_lines: insert_before line 1, replace lines 2-3 (with echoed prefix stripped), delete line 4.
        let res = execute(
            &t.0,
            &json!({
                "op": "edit_lines",
                "path": "code.rs",
                "edits": [
                    { "start": lines_tags[0], "mode": "insert_before", "content": "// header" },
                    {
                        "start": lines_tags[1],
                        "end": lines_tags[2],
                        "mode": "replace",
                        "content": format!("{}|BETA_NEW\n{}|GAMMA_NEW\n", lines_tags[1], lines_tags[2])
                    },
                    { "start": lines_tags[3], "mode": "delete" }
                ]
            }),
        )
        .unwrap();
        assert!(res.contains("Updated code.rs"), "{res}");
        assert_eq!(t.read("code.rs").unwrap(), "// header\nalpha\nBETA_NEW\nGAMMA_NEW\n");

        // Stale hash returns current hashlines window for instant self-recovery.
        let stale_err = execute(
            &t.0,
            &json!({
                "op": "edit_lines",
                "path": "code.rs",
                "edits": [{ "start": "3:00", "content": "nope" }]
            }),
        )
        .unwrap_err();
        assert!(stale_err.contains("stale hash mismatch") && stale_err.contains("BETA_NEW"), "{stale_err}");

        // edit_file supports replace_all, CRLF preservation, unique line numbers on ambiguity, and nearest window on miss.
        fs::write(t.0.join("win.txt"), "foo = 1\r\nbar = 2   \r\nfoo = 1\r\n").unwrap();
        let ambig = t.edit("win.txt", "foo = 1", "foo = 2").unwrap_err();
        assert!(ambig.contains("lines 1, 3"), "{ambig}");
        execute(&t.0, &json!({"op":"edit_file","path":"win.txt","old":"foo = 1","new":"foo = 2","replace_all":true}))
            .unwrap();
        t.edit("win.txt", "bar = 2\n", "bar = 3\n").unwrap();
        assert_eq!(t.read("win.txt").unwrap(), "foo = 2\r\nbar = 3\r\nfoo = 2\r\n");
        let miss = t.edit("win.txt", "bar = 999", "bar = 4").unwrap_err();
        assert!(miss.contains("Closest region:") && miss.contains("bar = 3"), "{miss}");

        // glob braces & **/, regex + context + files_only grep, and ANSI stripping in shell.
        assert!(glob_match("src/**/*.{rs,toml}", "src/main.rs"));
        assert!(glob_match("src/**/*.{rs,toml}", "src/a/b/Cargo.toml"));
        // Regex search depends on `rg`; without it the tool must explain the literal fallback.
        let rg_ctx =
            execute(&t.0, &json!({"op":"grep_files","pattern":"BETA_[A-Z]+","regex":true,"context":1,"glob":"*.rs"}));
        if Command::new("rg").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
            let rg_ctx = rg_ctx.unwrap();
            assert!(rg_ctx.contains("code.rs:2- alpha") && rg_ctx.contains("code.rs:3: BETA_NEW"), "{rg_ctx}");
        } else {
            let err = rg_ctx.unwrap_err();
            assert!(err.contains("requires `rg`") && err.contains("regex:false"), "{err}");
        }
        let literal = execute(&t.0, &json!({"op":"grep_files","pattern":"BETA_NEW","glob":"*.rs"})).unwrap();
        assert!(literal.contains("code.rs:3:") && literal.contains("BETA_NEW"), "{literal}");
        let files = execute(&t.0, &json!({"op":"grep_files","pattern":"foo = 2","files_only":true})).unwrap();
        assert_eq!(files, "win.txt");

        let ansi_out = shell(&t.0, r"printf '\033[31mRED_ERR\033[0m\n'", Duration::from_secs(2)).unwrap();
        assert!(ansi_out.contains("RED_ERR") && !ansi_out.contains('\x1b'), "{ansi_out}");
    }

    #[test]
    fn skill_scripts_execute_directly_with_exact_args_and_enforce_explicit_policy() {
        let t = Temp::new();
        let bundle = t.0.join(".teamagents/skills/fixture");
        fs::create_dir_all(bundle.join("scripts")).unwrap();
        fs::write(bundle.join("SKILL.md"), "---\nname: fixture\ndescription: Fixture\n---\nBody").unwrap();
        fs::write(
            bundle.join("scripts/args with spaces.sh"),
            "set -eu\nprintf '%s\\n' \"$1\"\nif [ \"$2\" = write ]; then printf '%s' \"$1\" > receipt; fi\n",
        )
        .unwrap();
        fs::write(bundle.join("scripts/exec_tool"), "#!/bin/sh\nprintf 'exec-ok'\n").unwrap();
        fs::set_permissions(bundle.join("scripts/exec_tool"), fs::Permissions::from_mode(0o755)).unwrap();

        let id = crate::context::discover_skills(&t.0)
            .into_iter()
            .find(|e| e.path == bundle.join("SKILL.md").to_str().unwrap())
            .unwrap()
            .id;

        let literal = "$(touch injected); 'one argument'";
        let out = execute(
            &t.0,
            &json!({"op":"run_skill_script","name":id,"path":"scripts/args with spaces.sh","args":[literal,"write"]}),
        )
        .unwrap();
        assert!(out.contains(literal), "{out}");
        assert_eq!(fs::read_to_string(t.0.join("receipt")).unwrap(), literal);
        assert!(!t.0.join("injected").exists());

        let exec_out = execute(&t.0, &json!({"op":"run_skill_script","name":id,"path":"scripts/exec_tool"})).unwrap();
        assert!(exec_out.contains("exec-ok"), "{exec_out}");

        for invalid in [
            "scripts",
            "scripts/",
            "/scripts/args with spaces.sh",
            "../SKILL.md",
            "scripts/./exec_tool",
            "other/run.sh",
        ] {
            assert!(execute(&t.0, &json!({"op":"run_skill_script","name":id,"path":invalid})).is_err(), "{invalid}");
        }

        fs::create_dir(bundle.join("agents")).unwrap();
        fs::write(bundle.join("agents/openai.yaml"), "policy:\n  allow_implicit_invocation: false\n").unwrap();
        let gated = json!({"op":"run_skill_script","name":id,"path":"scripts/exec_tool"});
        assert!(execute(&t.0, &gated).unwrap_err().contains("explicit"));
        assert!(execute_skill(&t.0, &gated, None, std::slice::from_ref(&id)).unwrap().contains("exec-ok"));
    }
}
