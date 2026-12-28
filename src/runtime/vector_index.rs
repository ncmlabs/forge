// FORGE vector index — issue #50
// In-memory vector store with cosine similarity search and JSON persistence.
// Brute-force approach is sufficient for < 10K documents (typical agent scale).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::runtime::executor::RuntimeError;
use crate::runtime::persistence::{write_file_atomic, WriteFileError};

pub type SharedVectorIndex = Arc<Mutex<VectorIndex>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorEntry {
    pub id: String,
    pub content: String,
    pub embedding: Vec<f32>,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub id: String,
    pub content: String,
    pub score: f32,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug)]
pub struct VectorIndex {
    entries: Vec<VectorEntry>,
    dimensions: usize,
    store_path: Option<PathBuf>,
}

impl VectorIndex {
    pub fn new(dimensions: usize, store_path: Option<&Path>) -> Result<Self, RuntimeError> {
        let mut index = Self {
            entries: Vec::new(),
            dimensions,
            store_path: store_path.map(|p| p.to_path_buf()),
        };
        // Try loading persisted data. A missing file is an empty index; any
        // existing file that cannot be read or parsed is damage.
        if let Some(ref path) = index.store_path {
            match fs::read_to_string(path) {
                Ok(data) => {
                    let entries = serde_json::from_str::<Vec<VectorEntry>>(&data).map_err(|e| {
                        index.storage_error(format!(
                            "failed to parse vector index '{}': {}",
                            path.display(),
                            e
                        ))
                    })?;
                    index.entries = entries;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(path).is_ok() {
                        return Err(index.storage_error(format!(
                            "failed to read vector index '{}': dangling symlink",
                            path.display()
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {}
                Err(e) => {
                    return Err(index.storage_error(format!(
                        "failed to read vector index '{}': {}",
                        path.display(),
                        e
                    )));
                }
            }
        }
        Ok(index)
    }

    /// Insert a vector entry. The embedding is normalized to unit length for fast cosine search.
    pub fn insert(
        &mut self,
        id: &str,
        content: &str,
        mut embedding: Vec<f32>,
        metadata: HashMap<String, String>,
    ) -> Result<(), RuntimeError> {
        if embedding.len() != self.dimensions {
            return Err(RuntimeError::FlowError(format!(
                "embedding dimension mismatch: expected {}, got {}",
                self.dimensions,
                embedding.len()
            )));
        }

        // Normalize to unit vector (pre-compute for fast dot-product search)
        let norm: f32 = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut embedding {
                *x /= norm;
            }
        }

        // Remove existing entry with same ID (upsert), remembering it so a
        // failed write restores the previous in-memory state exactly.
        let previous = self
            .entries
            .iter()
            .position(|e| e.id == id)
            .map(|pos| (pos, self.entries.remove(pos)));
        self.entries.push(VectorEntry {
            id: id.to_string(),
            content: content.to_string(),
            embedding,
            metadata,
        });

        match self.persist() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.entries.pop();
                if let Some((pos, old)) = previous {
                    self.entries.insert(pos, old);
                }
                Err(e)
            }
        }
    }

    /// Search for the top-k most similar entries by cosine similarity.
    /// Assumes embeddings are pre-normalized, so cosine = dot product.
    pub fn search(&self, query_embedding: &[f32], top_k: usize) -> Vec<SearchResult> {
        if query_embedding.len() != self.dimensions || self.entries.is_empty() {
            return Vec::new();
        }

        // Normalize query
        let norm: f32 = query_embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        let query_norm: Vec<f32> = if norm > 0.0 {
            query_embedding.iter().map(|x| x / norm).collect()
        } else {
            return Vec::new();
        };

        // Brute-force dot product (= cosine similarity for unit vectors)
        let mut scored: Vec<(usize, f32)> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let dot: f32 = entry
                    .embedding
                    .iter()
                    .zip(query_norm.iter())
                    .map(|(a, b)| a * b)
                    .sum();
                (i, dot)
            })
            .collect();

        // Sort descending by score
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        scored
            .into_iter()
            .take(top_k)
            .map(|(i, score)| {
                let entry = &self.entries[i];
                SearchResult {
                    id: entry.id.clone(),
                    content: entry.content.clone(),
                    score,
                    metadata: entry.metadata.clone(),
                }
            })
            .collect()
    }

    pub fn delete(&mut self, id: &str) -> Result<bool, RuntimeError> {
        let positions: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.id == id).then_some(i))
            .collect();
        if positions.is_empty() {
            return Ok(false);
        }
        let mut removed: Vec<(usize, VectorEntry)> = positions
            .into_iter()
            .rev()
            .map(|i| (i, self.entries.remove(i)))
            .collect();
        match self.persist() {
            Ok(()) => Ok(true),
            Err(e) => {
                for (i, entry) in removed.drain(..).rev() {
                    self.entries.insert(i, entry);
                }
                Err(e)
            }
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn storage_error(&self, message: String) -> RuntimeError {
        RuntimeError::Storage {
            key: self
                .store_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            message,
        }
    }

    fn persist(&self) -> Result<(), RuntimeError> {
        let Some(ref path) = self.store_path else {
            return Ok(());
        };
        let data = serde_json::to_string(&self.entries).map_err(|e| {
            self.storage_error(format!(
                "failed to serialize vector index '{}': {}",
                path.display(),
                e
            ))
        })?;
        write_file_atomic(path, path, data.as_bytes()).map_err(|e| match e {
            WriteFileError::CreateDirectory { directory, source } => self.storage_error(format!(
                "failed to create vector index directory '{}' for '{}': {}",
                directory.display(),
                path.display(),
                source
            )),
            WriteFileError::ResolveSymlink { path, source } => self.storage_error(format!(
                "failed to resolve vector index symlink '{}': {}",
                path.display(),
                source
            )),
            WriteFileError::ReadOnly { path } => self.storage_error(format!(
                "failed to write vector index '{}': permission denied (file is read-only)",
                path.display()
            )),
            WriteFileError::Inspect { path, source } => self.storage_error(format!(
                "failed to inspect vector index '{}': {}",
                path.display(),
                source
            )),
            WriteFileError::Write { path, source } => self.storage_error(format!(
                "failed to write vector index '{}': {}",
                path.display(),
                source
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_search() {
        let mut index = VectorIndex::new(3, None).unwrap();

        index
            .insert("a", "hello world", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        index
            .insert("b", "goodbye world", vec![0.0, 1.0, 0.0], HashMap::new())
            .unwrap();
        index
            .insert("c", "similar to hello", vec![0.9, 0.1, 0.0], HashMap::new())
            .unwrap();

        let results = index.search(&[1.0, 0.0, 0.0], 2);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "a"); // exact match first
        assert_eq!(results[1].id, "c"); // similar second
        assert!(results[0].score > results[1].score);
    }

    #[test]
    fn dimension_mismatch_rejected() {
        let mut index = VectorIndex::new(3, None).unwrap();
        assert!(index
            .insert("x", "test", vec![1.0, 0.0], HashMap::new())
            .is_err());
    }

    #[test]
    fn upsert_replaces_existing() {
        let mut index = VectorIndex::new(3, None).unwrap();
        index
            .insert("a", "v1", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        index
            .insert("a", "v2", vec![0.0, 1.0, 0.0], HashMap::new())
            .unwrap();
        assert_eq!(index.entry_count(), 1);

        let results = index.search(&[0.0, 1.0, 0.0], 1);
        assert_eq!(results[0].content, "v2");
    }

    #[test]
    fn delete_entry() {
        let mut index = VectorIndex::new(3, None).unwrap();
        index
            .insert("a", "test", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        assert!(index.delete("a").unwrap());
        assert!(!index.delete("a").unwrap());
        assert_eq!(index.entry_count(), 0);
    }

    #[test]
    fn persistence_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.json");

        {
            let mut index = VectorIndex::new(3, Some(&path)).unwrap();
            index
                .insert("a", "persisted", vec![1.0, 0.0, 0.0], HashMap::new())
                .unwrap();
        }

        let index = VectorIndex::new(3, Some(&path)).unwrap();
        assert_eq!(index.entry_count(), 1);
        let results = index.search(&[1.0, 0.0, 0.0], 1);
        assert_eq!(results[0].content, "persisted");
    }

    #[test]
    fn empty_index_search() {
        let index = VectorIndex::new(3, None).unwrap();
        let results = index.search(&[1.0, 0.0, 0.0], 5);
        assert!(results.is_empty());
    }

    #[test]
    fn insert_into_unwritable_path_errors_naming_path() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let path = blocker.join("vectors.json");
        let path_str = path.display().to_string();
        let mut index = VectorIndex::new(3, Some(&path)).unwrap();

        let err = index
            .insert("a", "test", vec![1.0, 0.0, 0.0], HashMap::new())
            .expect_err("insert into an unwritable path must fail");

        match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, path_str);
                assert!(
                    message.contains(&path_str),
                    "message must name the path '{path_str}', got: {message}"
                );
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(
            index.entry_count(),
            0,
            "failed insert must not stay in memory"
        );
    }

    #[test]
    fn insert_into_readonly_file_errors_and_preserves_file_and_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.json");
        let path_str = path.display().to_string();
        let mut index = VectorIndex::new(3, Some(&path)).unwrap();
        index
            .insert("a", "old", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        let before = fs::read(&path).unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();

        let err = index
            .insert("a", "new", vec![0.0, 1.0, 0.0], HashMap::new())
            .expect_err("a read-only target must reject the write");
        let after = fs::read(&path).unwrap();
        fs::set_permissions(&path, permissions).unwrap();

        match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, path_str);
                assert!(message.contains("read-only"), "got: {message}");
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(after, before, "failed write must leave the file intact");
        assert_eq!(index.entry_count(), 1);
        let results = index.search(&[1.0, 0.0, 0.0], 1);
        assert_eq!(
            results[0].content, "old",
            "failed upsert must restore the old vector"
        );
    }

    #[test]
    fn failed_delete_restores_entry_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.json");
        let mut index = VectorIndex::new(3, Some(&path)).unwrap();
        index
            .insert("a", "keep", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();
        index
            .insert("b", "other", vec![0.0, 1.0, 0.0], HashMap::new())
            .unwrap();
        let before = fs::read(&path).unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();

        let err = index
            .delete("a")
            .expect_err("delete from a read-only target must fail");
        let after = fs::read(&path).unwrap();
        fs::set_permissions(&path, permissions).unwrap();

        assert!(matches!(err, RuntimeError::Storage { .. }));
        assert_eq!(after, before);
        assert_eq!(index.entry_count(), 2);
        assert_eq!(
            index.search(&[1.0, 0.0, 0.0], 1)[0].content,
            "keep",
            "failed delete must restore the entry"
        );
    }

    #[test]
    fn damaged_file_errors_repeatably_and_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.json");
        let damaged = b"[{\"id\":\"partial\"";
        fs::write(&path, damaged).unwrap();
        let path_str = path.display().to_string();

        for _ in 0..2 {
            let err = VectorIndex::new(3, Some(&path))
                .expect_err("damaged JSON must not load as an empty index");
            match err {
                RuntimeError::Storage { key, message } => {
                    assert_eq!(key, path_str);
                    assert!(
                        message.contains(&path_str),
                        "message must name the path '{path_str}', got: {message}"
                    );
                }
                other => panic!("expected Storage error, got: {other:?}"),
            }
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_errors_naming_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.json");
        let missing = dir.path().join("missing.json");
        symlink(&missing, &path).unwrap();
        let path_str = path.display().to_string();

        let err = VectorIndex::new(3, Some(&path))
            .expect_err("a dangling link must not load as an empty index");
        assert!(
            matches!(&err, RuntimeError::Storage { key, message }
                if key == &path_str && message.contains("dangling symlink")),
            "expected dangling-symlink Storage error naming the path, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_file_survives_writes() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_path = dir.path().join("real.json");
        let link_path = dir.path().join("vectors.json");
        fs::write(&real_path, "[]").unwrap();
        symlink(&real_path, &link_path).unwrap();

        let mut index = VectorIndex::new(3, Some(&link_path)).unwrap();
        index
            .insert("a", "linked", vec![1.0, 0.0, 0.0], HashMap::new())
            .unwrap();

        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link_path).unwrap(), real_path);
        assert_eq!(
            VectorIndex::new(3, Some(&link_path)).unwrap().entry_count(),
            1
        );
        let reloaded = VectorIndex::new(3, Some(&real_path)).unwrap();
        assert_eq!(reloaded.search(&[1.0, 0.0, 0.0], 1)[0].content, "linked");
    }
}
