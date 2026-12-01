//! Permanent label event log and regenerable per-backbone embedding cache.

use crate::personalize::types::{
    embed_cache_dir, l2_norm, l2_normalize, personalize_dir, BackboneId, SignalKind, VaultEntry,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const VAULT_FORMAT_VERSION: u32 = 1;
pub const EMBED_CACHE_MAGIC: &[u8; 4] = b"RBEM";
pub const EMBED_CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum VaultEvent {
    Header {
        version: u32,
    },
    Upsert {
        entry: VaultEntry,
    },
    Remove {
        backbone: BackboneId,
        photo_key: String,
    },
    MarkFolderCompleted {
        folder_id: String,
        completed_at_secs: i64,
    },
    ClearBackbone {
        backbone: BackboneId,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct FolderPhotoRef {
    pub photo_key: String,
    pub embedding: Vec<f32>,
    pub shot_time: Option<i64>,
    pub dhash: Option<u64>,
    pub burst_group: Option<String>,
    pub genre_portrait: Option<f32>,
}

#[derive(Debug, Default)]
pub struct LabelVault {
    entries: HashMap<(BackboneId, String), VaultEntry>,
    completed_folders: HashMap<String, i64>,
    event_count: usize,
    corrupt_lines_skipped: usize,
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn write_line(buf: &mut Vec<u8>, event: &VaultEvent) -> io::Result<()> {
    serde_json::to_writer(&mut *buf, event)?;
    buf.push(b'\n');
    Ok(())
}

fn append_lines(path: &Path, mut buf: Vec<u8>) -> io::Result<()> {
    ensure_parent(path)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    if file.metadata()?.len() != 0 {
        // Isolate a torn final record so it cannot swallow the next valid event.
        file.seek(SeekFrom::End(-1))?;
        let mut tail = [0];
        file.read_exact(&mut tail)?;
        if tail[0] != b'\n' {
            buf.insert(0, b'\n');
        }
    }
    file.write_all(&buf)?;
    file.sync_data()
}

impl LabelVault {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn default_path() -> PathBuf {
        personalize_dir().join("label-vault.jsonl")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let mut vault = Self::new();
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vault),
            Err(e) => return Err(e.to_string()),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?
                == 0
            {
                break;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let event = serde_json::from_slice(&line);
            match event {
                Ok(VaultEvent::Header { .. }) => {}
                Ok(VaultEvent::Remove {
                    backbone,
                    photo_key,
                }) => {
                    vault.entries.remove(&(backbone, photo_key));
                }
                Ok(VaultEvent::ClearBackbone { backbone }) => {
                    vault.entries.retain(|(b, _), _| b != &backbone);
                }
                Ok(VaultEvent::MarkFolderCompleted {
                    folder_id,
                    completed_at_secs,
                }) => {
                    vault.completed_folders.insert(folder_id, completed_at_secs);
                }
                Ok(VaultEvent::Upsert { entry }) => {
                    if vault.upsert(entry).is_err() {
                        vault.corrupt_lines_skipped += 1;
                    }
                    continue;
                }
                Err(_) => {
                    vault.corrupt_lines_skipped += 1;
                    continue;
                }
            }
            vault.event_count += 1;
        }
        Ok(vault)
    }

    pub fn append_event(path: &Path, event: &VaultEvent) -> io::Result<()> {
        let mut buf = Vec::new();
        write_line(&mut buf, event)?;
        append_lines(path, buf)
    }

    pub fn save_compacted(&self, path: &Path) -> io::Result<()> {
        ensure_parent(path)?;
        let mut buf = Vec::new();
        write_line(
            &mut buf,
            &VaultEvent::Header {
                version: VAULT_FORMAT_VERSION,
            },
        )?;
        let mut folders: Vec<_> = self.completed_folders.iter().collect();
        folders.sort_unstable_by_key(|&(id, _)| id);
        for (id, &time) in folders {
            write_line(
                &mut buf,
                &VaultEvent::MarkFolderCompleted {
                    folder_id: id.clone(),
                    completed_at_secs: time,
                },
            )?;
        }
        let mut entries: Vec<_> = self.entries.values().collect();
        entries.sort_unstable_by_key(|e| {
            (
                e.backbone.id_str(),
                e.labeled_at_secs,
                &e.photo_key,
                matches!(e.backbone, BackboneId::Custom(_)),
            )
        });
        for entry in entries {
            write_line(
                &mut buf,
                &VaultEvent::Upsert {
                    entry: entry.clone(),
                },
            )?;
        }
        crate::fsio::write_atomic(path, &buf)
    }

    pub fn compact(&mut self, path: &Path) -> io::Result<()> {
        self.save_compacted(path)?;
        self.corrupt_lines_skipped = 0;
        self.event_count = 1 + self.completed_folders.len() + self.entries.len();
        Ok(())
    }

    fn insert_normalized(&mut self, entry: VaultEntry) {
        self.entries
            .insert((entry.backbone.clone(), entry.photo_key.clone()), entry);
        self.event_count += 1;
    }

    pub fn upsert(&mut self, entry: VaultEntry) -> Result<(), String> {
        self.insert_normalized(entry.normalized()?);
        Ok(())
    }

    pub fn upsert_and_append(&mut self, path: &Path, entry: VaultEntry) -> Result<(), String> {
        let normalized = entry.normalized()?;
        Self::append_event(
            path,
            &VaultEvent::Upsert {
                entry: normalized.clone(),
            },
        )
        .map_err(|e| e.to_string())?;
        self.insert_normalized(normalized);
        Ok(())
    }

    pub fn remove(&mut self, backbone: &BackboneId, photo_key: &str) -> bool {
        let removed = self
            .entries
            .remove(&(backbone.clone(), photo_key.to_owned()))
            .is_some();
        self.event_count += usize::from(removed);
        removed
    }

    pub fn remove_and_append(
        &mut self,
        path: &Path,
        backbone: &BackboneId,
        photo_key: &str,
    ) -> Result<bool, String> {
        if self.get(backbone, photo_key).is_none() {
            return Ok(false);
        }
        Self::append_event(
            path,
            &VaultEvent::Remove {
                backbone: backbone.clone(),
                photo_key: photo_key.to_owned(),
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(self.remove(backbone, photo_key))
    }

    pub fn clear_backbone(&mut self, backbone: &BackboneId) -> usize {
        let before = self.len();
        self.entries.retain(|(b, _), _| b != backbone);
        let removed = before - self.len();
        self.event_count += usize::from(removed > 0);
        removed
    }

    pub fn clear_backbone_and_append(
        &mut self,
        path: &Path,
        backbone: &BackboneId,
    ) -> Result<usize, String> {
        if !self.entries.keys().any(|(b, _)| b == backbone) {
            return Ok(0);
        }
        Self::append_event(
            path,
            &VaultEvent::ClearBackbone {
                backbone: backbone.clone(),
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(self.clear_backbone(backbone))
    }

    pub fn mark_folder_completed(&mut self, folder_id: impl Into<String>, completed_at_secs: i64) {
        self.completed_folders
            .insert(folder_id.into(), completed_at_secs);
        self.event_count += 1;
    }

    pub fn mark_folder_completed_and_append(
        &mut self,
        path: &Path,
        folder_id: impl Into<String>,
        completed_at_secs: i64,
    ) -> Result<(), String> {
        let folder_id = folder_id.into();
        Self::append_event(
            path,
            &VaultEvent::MarkFolderCompleted {
                folder_id: folder_id.clone(),
                completed_at_secs,
            },
        )
        .map_err(|e| e.to_string())?;
        self.mark_folder_completed(folder_id, completed_at_secs);
        Ok(())
    }

    pub fn is_folder_completed(&self, folder_id: &str) -> bool {
        self.completed_folders.contains_key(folder_id)
    }

    pub fn folder_completed_at(&self, folder_id: &str) -> Option<i64> {
        self.completed_folders.get(folder_id).copied()
    }

    pub fn ingest_folder_completion(
        &mut self,
        folder_id: &str,
        backbone: &BackboneId,
        unpicked_photos: &[FolderPhotoRef],
        completed_at_secs: i64,
    ) -> Result<usize, String> {
        self.ingest(
            None,
            folder_id,
            backbone,
            unpicked_photos,
            completed_at_secs,
        )
    }

    pub fn ingest_folder_completion_and_append(
        &mut self,
        path: &Path,
        folder_id: &str,
        backbone: &BackboneId,
        unpicked_photos: &[FolderPhotoRef],
        completed_at_secs: i64,
    ) -> Result<usize, String> {
        self.ingest(
            Some(path),
            folder_id,
            backbone,
            unpicked_photos,
            completed_at_secs,
        )
    }

    fn ingest(
        &mut self,
        path: Option<&Path>,
        folder_id: &str,
        backbone: &BackboneId,
        photos: &[FolderPhotoRef],
        completed_at_secs: i64,
    ) -> Result<usize, String> {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for photo in photos {
            if self.get(backbone, &photo.photo_key).is_some() || !seen.insert(&photo.photo_key) {
                continue;
            }
            entries.push(
                VaultEntry {
                    photo_key: photo.photo_key.clone(),
                    embedding: photo.embedding.clone(),
                    backbone: backbone.clone(),
                    labeled_at_secs: completed_at_secs,
                    folder_id: Some(folder_id.to_owned()),
                    signal: SignalKind::FolderCompletedUnpicked,
                    dhash: photo.dhash,
                    shot_time: photo.shot_time,
                    burst_group: photo.burst_group.clone(),
                    genre_portrait: photo.genre_portrait,
                }
                .normalized()?,
            );
        }
        if let Some(path) = path {
            let mut buf = Vec::new();
            write_line(
                &mut buf,
                &VaultEvent::MarkFolderCompleted {
                    folder_id: folder_id.to_owned(),
                    completed_at_secs,
                },
            )
            .map_err(|e| e.to_string())?;
            for entry in &entries {
                write_line(
                    &mut buf,
                    &VaultEvent::Upsert {
                        entry: entry.clone(),
                    },
                )
                .map_err(|e| e.to_string())?;
            }
            append_lines(path, buf).map_err(|e| e.to_string())?;
        }
        self.mark_folder_completed(folder_id, completed_at_secs);
        let count = entries.len();
        for entry in entries {
            self.insert_normalized(entry);
        }
        Ok(count)
    }

    pub fn get(&self, backbone: &BackboneId, photo_key: &str) -> Option<&VaultEntry> {
        self.entries.get(&(backbone.clone(), photo_key.to_owned()))
    }

    pub fn entries_for_backbone(&self, backbone: &BackboneId) -> Vec<VaultEntry> {
        let mut entries: Vec<_> = self
            .entries
            .values()
            .filter(|e| &e.backbone == backbone)
            .cloned()
            .collect();
        entries.sort_unstable_by(|a, b| {
            (a.labeled_at_secs, &a.photo_key).cmp(&(b.labeled_at_secs, &b.photo_key))
        });
        entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn count_for_backbone(&self, backbone: &BackboneId) -> usize {
        self.entries.keys().filter(|(b, _)| b == backbone).count()
    }
    pub fn event_count(&self) -> usize {
        self.event_count
    }
    pub fn corrupt_lines_skipped(&self) -> usize {
        self.corrupt_lines_skipped
    }
    pub fn needs_compaction(&self) -> bool {
        self.corrupt_lines_skipped > 0
            || self.event_count > self.len().saturating_mul(2).saturating_add(64)
    }
}

#[derive(Debug, Clone)]
pub struct EmbeddingCache {
    dir: PathBuf,
}

impl EmbeddingCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    pub fn default_cache() -> Self {
        Self::new(embed_cache_dir())
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn cache_key(backbone: &BackboneId, photo_key: &str) -> String {
        let id = backbone.id_str().as_bytes();
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        // Length-prefix the variable backbone ID to keep custom IDs and keys unambiguous.
        for bytes in [
            &EMBED_CACHE_VERSION.to_le_bytes()[..],
            &(id.len() as u64).to_le_bytes(),
            id,
            photo_key.as_bytes(),
        ] {
            for &byte in bytes {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        format!("{hash:016x}")
    }
    fn path(&self, backbone: &BackboneId, photo_key: &str) -> PathBuf {
        self.dir
            .join(format!("{}.emb", Self::cache_key(backbone, photo_key)))
    }

    pub fn store(
        &self,
        backbone: &BackboneId,
        photo_key: &str,
        embedding: &[f32],
    ) -> Result<(), String> {
        if photo_key.trim().is_empty() {
            return Err("photo_key must not be empty".into());
        }
        if backbone
            .expected_dim()
            .is_some_and(|dim| dim != embedding.len())
        {
            return Err(format!(
                "unexpected embedding dimension for {}",
                backbone.id_str()
            ));
        }
        let dim = u32::try_from(embedding.len()).map_err(|e| e.to_string())?;
        let id = backbone.id_str().as_bytes();
        let id_len = u32::try_from(id.len()).map_err(|e| e.to_string())?;
        let normalized = l2_normalize(embedding).ok_or("invalid embedding")?;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(EMBED_CACHE_MAGIC);
        bytes.extend_from_slice(&EMBED_CACHE_VERSION.to_le_bytes());
        bytes.extend_from_slice(&dim.to_le_bytes());
        bytes.extend_from_slice(&id_len.to_le_bytes());
        bytes.extend_from_slice(id);
        for value in normalized {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        crate::fsio::write_atomic_nosync(&self.path(backbone, photo_key), &bytes)
            .map_err(|e| e.to_string())
    }

    pub fn load(&self, backbone: &BackboneId, photo_key: &str) -> Option<Vec<f32>> {
        let bytes = fs::read(self.path(backbone, photo_key)).ok()?;
        let header = bytes.get(..16)?;
        if &header[..4] != EMBED_CACHE_MAGIC || header[4..8] != EMBED_CACHE_VERSION.to_le_bytes() {
            return None;
        }
        let dim = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
        let id_len = u32::from_le_bytes(header[12..16].try_into().ok()?) as usize;
        if backbone.expected_dim().is_some_and(|d| d != dim) || id_len != backbone.id_str().len() {
            return None;
        }
        let (id, data) = bytes[16..].split_at_checked(id_len)?;
        if id != backbone.id_str().as_bytes() || data.len() != dim.checked_mul(4)? {
            return None;
        }
        let embedding: Vec<_> = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&bytes| f32::from_le_bytes(bytes))
            .collect();
        let norm = l2_norm(&embedding);
        (norm.is_finite() && norm >= 1e-12).then_some(embedding)
    }

    pub fn exists(&self, backbone: &BackboneId, photo_key: &str) -> bool {
        self.path(backbone, photo_key).is_file()
    }
    pub fn remove(&self, backbone: &BackboneId, photo_key: &str) {
        let _ = fs::remove_file(self.path(backbone, photo_key));
    }
    pub fn trim(&self, max_bytes: u64) {
        crate::cache::trim_ext(&self.dir, max_bytes, "emb")
    }
    pub fn clear(&self) -> io::Result<()> {
        let files = match fs::read_dir(&self.dir) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for file in files {
            let file = file?;
            let path = file.path();
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("emb"))
                && file.file_type()?.is_file()
            {
                match fs::remove_file(path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn custom() -> BackboneId {
        BackboneId::Custom("unit-test".into())
    }

    fn entry(b: &BackboneId, key: &str, time: i64, folder: &str, signal: SignalKind) -> VaultEntry {
        let mut embedding = vec![0.0; b.expected_dim().unwrap_or(2)];
        embedding[..2].copy_from_slice(&[3.0, 4.0]);
        VaultEntry {
            backbone: b.clone(),
            photo_key: key.into(),
            embedding,
            signal,
            labeled_at_secs: time,
            folder_id: Some(folder.into()),
            shot_time: Some(42),
            dhash: Some(123),
            burst_group: Some("burst".into()),
            genre_portrait: Some(0.7),
        }
    }

    #[test]
    fn missing_file_loads_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing/vault");
        let v = LabelVault::load(&path).unwrap();
        assert!(v.is_empty());
        assert_eq!((v.event_count(), v.corrupt_lines_skipped()), (0, 0));
        assert!(!v.needs_compaction());
        assert!(!path.exists());
    }

    #[test]
    fn append_across_folders_replaces_and_orders_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("new/vault");
        let b = custom();
        let mut v = LabelVault::new();
        for item in [
            entry(&b, "a", 3, "one", SignalKind::Pick),
            entry(&b, "z", 2, "two", SignalKind::Reject),
            entry(&b, "m", 1, "one", SignalKind::Pick),
            entry(&b, "a", 2, "one", SignalKind::Exported),
        ] {
            v.upsert_and_append(&path, item).unwrap();
        }
        let v = LabelVault::load(&path).unwrap();
        let entries = v.entries_for_backbone(&b);
        assert_eq!(v.event_count(), 4);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.photo_key.as_str())
                .collect::<Vec<_>>(),
            ["m", "a", "z"]
        );
        assert_eq!(
            entries[1],
            entry(&b, "a", 2, "one", SignalKind::Exported)
                .normalized()
                .unwrap()
        );
        assert_eq!(entries[2].folder_id.as_deref(), Some("two"));
    }

    #[test]
    fn undo_survives_reload_and_compaction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault");
        let b = custom();
        let mut v = LabelVault::new();
        for t in 0..70 {
            v.upsert_and_append(&path, entry(&b, "undo", t, "A", SignalKind::Pick))
                .unwrap();
        }
        v.mark_folder_completed_and_append(&path, "z", 45).unwrap();
        v.mark_folder_completed_and_append(&path, "a", 42).unwrap();
        assert!(v.remove_and_append(&path, &b, "undo").unwrap());
        assert!(!v.remove_and_append(&path, &b, "undo").unwrap());
        let mut v = LabelVault::load(&path).unwrap();
        assert!(v.is_empty());
        assert_eq!(v.event_count(), 73);
        assert!(v.needs_compaction());
        let before = fs::metadata(&path).unwrap().len();
        v.compact(&path).unwrap();
        assert!(fs::metadata(&path).unwrap().len() < before);
        assert!(!v.needs_compaction());
        assert_eq!(v.event_count(), 3);
        let events: Vec<VaultEvent> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(
            events,
            [
                VaultEvent::Header {
                    version: VAULT_FORMAT_VERSION
                },
                VaultEvent::MarkFolderCompleted {
                    folder_id: "a".into(),
                    completed_at_secs: 42
                },
                VaultEvent::MarkFolderCompleted {
                    folder_id: "z".into(),
                    completed_at_secs: 45
                },
            ]
        );
        assert!(LabelVault::load(&path).unwrap().is_empty());
    }

    #[test]
    fn backbone_isolation_survives_compaction_and_clear() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault");
        let (b, l) = (BackboneId::ClipViTB32, BackboneId::ClipViTL14);
        let mut v = LabelVault::new();
        for backbone in [&l, &b] {
            v.upsert(entry(backbone, "same", 1, "A", SignalKind::Pick))
                .unwrap();
        }
        let mut wrong = entry(&b, "wrong", 2, "A", SignalKind::Pick);
        wrong.backbone = l.clone();
        assert!(v.upsert(wrong).is_err());
        v.compact(&path).unwrap();
        let mut v = LabelVault::load(&path).unwrap();
        assert_eq!(v.entries_for_backbone(&l)[0].embedding.len(), 768);
        assert_eq!(v.entries_for_backbone(&b)[0].embedding.len(), 512);
        assert_eq!(v.count_for_backbone(&l), 1);
        assert_eq!(v.clear_backbone_and_append(&path, &b).unwrap(), 1);
        assert_eq!(v.clear_backbone_and_append(&path, &b).unwrap(), 0);
        let v = LabelVault::load(&path).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v.get(&b, "same").is_none());
        assert!(v.get(&l, "same").is_some());
    }

    #[test]
    fn replay_skips_corruption_and_compact_heals_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault");
        let b = custom();
        let mut v = LabelVault::new();
        v.upsert_and_append(&path, entry(&b, "first", 1, "A", SignalKind::Pick))
            .unwrap();
        for bad in [vec![0., 0.], vec![f32::NAN, 1.]] {
            let mut e = entry(&b, "bad", 2, "A", SignalKind::Reject);
            e.embedding = bad;
            LabelVault::append_event(&path, &VaultEvent::Upsert { entry: e }).unwrap();
        }
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n\xff\n{\"op\":")
            .unwrap();
        v.upsert_and_append(&path, entry(&b, "last", 3, "A", SignalKind::Exported))
            .unwrap();
        LabelVault::append_event(
            &path,
            &VaultEvent::Remove {
                backbone: b.clone(),
                photo_key: "absent".into(),
            },
        )
        .unwrap();
        let mut v = LabelVault::load(&path).unwrap();
        assert_eq!(
            (v.len(), v.event_count(), v.corrupt_lines_skipped()),
            (2, 3, 4)
        );
        assert!(v.needs_compaction());
        let saved = v.entries_for_backbone(&b);
        assert_eq!(saved[0].photo_key, "first");
        assert_eq!(saved[1].photo_key, "last");
        v.compact(&path).unwrap();
        for v in [v, LabelVault::load(&path).unwrap()] {
            assert_eq!((v.event_count(), v.corrupt_lines_skipped()), (3, 0));
            assert!(!v.needs_compaction());
            assert_eq!(v.entries_for_backbone(&b), saved);
        }
    }

    fn photo(key: &str) -> FolderPhotoRef {
        FolderPhotoRef {
            photo_key: key.into(),
            embedding: vec![3., 4.],
            shot_time: Some(42),
            dhash: Some(123),
            burst_group: Some("burst".into()),
            genre_portrait: Some(0.7),
        }
    }

    #[test]
    fn folder_completion_validates_batch_and_preserves_explicit_labels() {
        let b = custom();
        for persist in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("vault");
            let mut v = LabelVault::new();
            let labels = [
                ("pick", SignalKind::Pick),
                ("reject", SignalKind::Reject),
                ("export", SignalKind::Exported),
                ("star", SignalKind::Star4),
            ];
            for (k, s) in labels {
                v.upsert_and_append(&path, entry(&b, k, 1, "A", s)).unwrap();
            }
            let ingest = |v: &mut LabelVault, photos: &[FolderPhotoRef]| {
                if persist {
                    v.ingest_folder_completion_and_append(&path, "A", &b, photos, 9)
                } else {
                    v.ingest_folder_completion("A", &b, photos, 9)
                }
            };
            let before = fs::read(&path).unwrap();
            let mut bad = photo("bad");
            bad.embedding[1] = f32::NAN;
            assert!(ingest(&mut v, &[photo("new"), bad]).is_err());
            assert_eq!(v.len(), 4);
            assert_eq!(v.event_count(), 4);
            assert!(!v.is_folder_completed("A"));
            assert_eq!(fs::read(&path).unwrap(), before);
            let photos = ["pick", "reject", "export", "star", "new", "new"].map(photo);
            assert_eq!(ingest(&mut v, &photos).unwrap(), 1);
            assert_eq!(ingest(&mut v, &photos).unwrap(), 0);
            if persist {
                v = LabelVault::load(&path).unwrap();
            }
            assert_eq!(v.folder_completed_at("A"), Some(9));
            assert_eq!(v.event_count(), 7);
            for (k, s) in labels {
                assert_eq!(v.get(&b, k).unwrap().signal, s);
            }
            assert_eq!(
                v.get(&b, "new").unwrap(),
                &entry(&b, "new", 9, "A", SignalKind::FolderCompletedUnpicked)
                    .normalized()
                    .unwrap()
            );
        }
    }

    #[test]
    fn disk_failures_leave_memory_intact() {
        let dir = tempdir().unwrap();
        let path = dir.path(); // Opening a directory for append must fail.
        let b = custom();
        let mut v = LabelVault::new();
        v.upsert(entry(&b, "a", 1, "A", SignalKind::Pick)).unwrap();
        assert!(v
            .upsert_and_append(path, entry(&b, "a", 2, "A", SignalKind::Exported))
            .is_err());
        assert!(v.remove_and_append(path, &b, "a").is_err());
        assert!(v.clear_backbone_and_append(path, &b).is_err());
        assert!(v.mark_folder_completed_and_append(path, "A", 9).is_err());
        assert!(v
            .ingest_folder_completion_and_append(path, "A", &b, &[photo("new")], 9)
            .is_err());
        assert_eq!((v.event_count(), v.len()), (1, 1));
        assert_eq!(v.get(&b, "a").unwrap().signal, SignalKind::Pick);
        assert!(!v.is_folder_completed("A"));
    }

    #[test]
    fn cache_roundtrip_and_store_validation() {
        let dir = tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path().join("embeddings"));
        let b = custom();
        cache.store(&b, "key", &[3., 4.]).unwrap();
        assert!(cache.exists(&b, "key"));
        assert_eq!(cache.load(&b, "key"), Some(vec![0.6, 0.8]));
        assert!(cache.load(&BackboneId::ClipViTB32, "key").is_none());
        assert!(cache.store(&BackboneId::ClipViTB32, "key", &[1.]).is_err());
        assert!(cache.store(&b, "", &[1.]).is_err());
        for values in [&[][..], &[0.0], &[f32::INFINITY], &[f32::NAN]] {
            assert!(cache.store(&b, "key", values).is_err());
        }
        assert_eq!(cache.load(&b, "key"), Some(vec![0.6, 0.8]));
        cache.remove(&b, "key");
        assert!(!cache.exists(&b, "key"));
    }

    #[test]
    fn cache_rejects_damaged_headers_and_payloads() {
        let dir = tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path());
        let b = custom();
        cache.store(&b, "key", &[1., 0.]).unwrap();
        let path = cache.path(&b, "key");
        let original = fs::read(&path).unwrap();
        let payload = 16 + b.id_str().len();
        assert_eq!(&original[..4], b"RBEM");
        assert_eq!(&original[4..8], &1u32.to_le_bytes());
        assert_eq!(&original[8..12], &2u32.to_le_bytes());
        assert_eq!(&original[16..payload], b.id_str().as_bytes());
        for len in [0, 15, payload - 1, original.len() - 1] {
            fs::write(&path, &original[..len]).unwrap();
            assert_eq!(cache.load(&b, "key"), None);
        }
        for (offset, replacement) in [
            (0, b"XXXX".to_vec()),
            (4, 2u32.to_le_bytes().to_vec()),
            (8, u32::MAX.to_le_bytes().to_vec()),
            (12, u32::MAX.to_le_bytes().to_vec()),
            (16, vec![b'!']),
            (payload, vec![0; 8]),
            (payload, f32::NAN.to_le_bytes().to_vec()),
        ] {
            let mut bytes = original.clone();
            bytes[offset..offset + replacement.len()].copy_from_slice(&replacement);
            fs::write(&path, bytes).unwrap();
            assert_eq!(cache.load(&b, "key"), None);
        }
        let mut extra = original;
        extra.push(0);
        fs::write(&path, extra).unwrap();
        assert_eq!(cache.load(&b, "key"), None);
    }

    #[test]
    fn trim_evicts_oldest_and_clear_preserves_other_files() {
        let dir = tempdir().unwrap();
        let cache = EmbeddingCache::new(dir.path());
        let b = custom();
        for key in ["old", "new"] {
            cache.store(&b, key, &[1.]).unwrap();
        }
        let old = cache.path(&b, "old");
        File::open(&old)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
            .unwrap();
        let unrelated = dir.path().join("labels.jsonl");
        fs::write(&unrelated, b"keep").unwrap();
        cache.trim(fs::metadata(old).unwrap().len());
        assert!(!cache.exists(&b, "old"));
        assert!(cache.exists(&b, "new"));
        cache.clear().unwrap();
        assert!(!cache.exists(&b, "new"));
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    }
}
