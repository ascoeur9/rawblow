//! Lightroom Classic plug-in job format and URL handoff.

use crate::Label;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FORMAT_VERSION: u32 = 1;
pub const TOOLKIT_ID: &str = "net.rawblow.bridge";
pub const QUEUE_SUBDIR: &str = "lr-queue";
pub const JOB_EXT: &str = "rblr";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LrJobEntry {
    pub path: PathBuf,
    pub label: Label,
    pub stars: u8,
}

pub fn pick_status(label: Label) -> i8 {
    match label {
        Label::Pick => 1,
        Label::Reject => -1,
        Label::Hold | Label::Unrated => 0,
    }
}

pub fn clamped_rating(stars: u8) -> u8 {
    stars.min(5)
}

pub fn queue_dir() -> PathBuf {
    crate::config::config_dir().join(QUEUE_SUBDIR)
}

pub const fn is_supported_platform() -> bool {
    cfg!(any(target_os = "windows", target_os = "macos"))
}

fn plugin_path(path: &Path) -> Cow<'_, Path> {
    if cfg!(windows) {
        if let Some(verbatim) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            if let Some(unc) = verbatim.strip_prefix(r"UNC\") {
                return Cow::Owned(PathBuf::from(format!(r"\\{unc}")));
            }
            if verbatim.as_bytes().get(1) == Some(&b':') {
                return Cow::Borrowed(Path::new(verbatim));
            }
        }
    }
    Cow::Borrowed(path)
}

pub fn entries_from_planned(planned: &[(PathBuf, Label, u8)]) -> Vec<LrJobEntry> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (path, label, stars) in planned {
        let absolute = if path.is_relative() {
            path.canonicalize().ok()
        } else {
            None
        };
        let path = plugin_path(absolute.as_deref().unwrap_or(path)).into_owned();
        if seen.insert(path.clone()) {
            entries.push(LrJobEntry {
                path,
                label: *label,
                stars: *stars,
            });
        }
    }
    entries
}

pub fn format_job(entries: &[LrJobEntry]) -> Result<String, String> {
    let mut body = format!("rawblow-lr {FORMAT_VERSION}\n");
    for entry in entries {
        let path = plugin_path(&entry.path);
        let path = path.to_str().ok_or("photo path is not UTF-8")?;
        if path.is_empty() || path.contains(['\r', '\n']) {
            return Err("photo path is empty or contains a line break".into());
        }
        writeln!(
            body,
            "flag={} rating={} path={path}",
            pick_status(entry.label),
            clamped_rating(entry.stars)
        )
        .unwrap();
    }
    Ok(body)
}

pub fn write_job_in(dir: &Path, entries: &[LrJobEntry]) -> Result<PathBuf, String> {
    if entries.is_empty() {
        return Err("no photos to send to Lightroom".into());
    }
    let body = format_job(entries)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Four decimal sequence digits per millisecond. Retain ordering if the clock steps back.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;
    let base = millis * 10_000;
    loop {
        let previous = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                Some(next.max(base) + 1)
            })
            .unwrap();
        let id = previous.max(base);
        let (millis, seq) = (id / 10_000, id % 10_000);
        let path = dir.join(format!("job-{millis:016}-{seq:04}.{JOB_EXT}"));
        // A second RawBlow process can choose the same millisecond and sequence.
        // Reserve the name outside the plug-in's .rblr filter before publishing.
        let claim = path.with_extension("claim");
        match std::fs::File::create_new(&claim) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.to_string()),
        }
        let result = publish_if_unused(&path, body.as_bytes());
        let _ = std::fs::remove_file(claim);
        if result.map_err(|err| err.to_string())? {
            return Ok(path);
        }
    }
}

fn publish_if_unused(path: &Path, body: &[u8]) -> std::io::Result<bool> {
    if path.try_exists()? || path.with_extension("rblr.done").try_exists()? {
        return Ok(false);
    }
    crate::fsio::write_atomic(path, body)?;
    Ok(true)
}

pub fn write_job(entries: &[LrJobEntry]) -> Result<PathBuf, String> {
    write_job_in(&queue_dir(), entries)
}

pub fn percent_encode_query_value(s: &str) -> String {
    let mut encoded = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").unwrap();
        }
    }
    encoded
}

pub fn bridge_url(job_path: &Path) -> Result<String, String> {
    let path = plugin_path(job_path);
    let path = path.to_str().ok_or("job path is not UTF-8")?;
    Ok(format!(
        "lightroom://{TOOLKIT_ID}?job={}",
        percent_encode_query_value(path)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_and_consumed_jobs_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job-0000000000000001-0000.rblr");
        assert!(publish_if_unused(&path, b"first").unwrap());
        assert!(!publish_if_unused(&path, b"second").unwrap());
        let done = path.with_extension("rblr.done");
        std::fs::rename(&path, &done).unwrap();
        assert!(!publish_if_unused(&path, b"second").unwrap());
        assert_eq!(std::fs::read(done).unwrap(), b"first");
        assert!(!path.exists());
    }
}
