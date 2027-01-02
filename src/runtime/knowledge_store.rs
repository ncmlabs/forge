// FORGE knowledge store — progressive learning agent support
// Persistent, searchable knowledge store for agents.
// Uses TF-IDF for retrieval (v1), JSON for persistence.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ast::{DurationUnit, Expr, KnowledgeDecl, Program, TemplatePart, TopLevel};
use crate::runtime::confidence::{combine_confidence, ConfidentValue, Value};
use crate::runtime::executor::RuntimeError;
use crate::runtime::persistence::{write_file_atomic, WriteFileError};
use crate::types::ConfidenceSource;

/// Resolve the declared store path and project scope the same way the runtime
/// does at agent init (#359, #710). A templated path keeps its literal text
/// parts; any other path expression falls back to `.forge-knowledge/default`.
/// A project id resolves only from a fully literal template, otherwise `None`.
pub fn resolve_store_config(kd: &KnowledgeDecl) -> (String, Option<String>) {
    let store_path = match &kd.store_path.node {
        Expr::Template(parts) => parts
            .iter()
            .filter_map(|p| match &p.node {
                TemplatePart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<String>(),
        _ => ".forge-knowledge/default".to_string(),
    };
    let project_id = kd.project_id.as_ref().and_then(|p| match &p.node {
        Expr::Template(parts) => {
            let mut out = String::new();
            for tp in parts {
                match &tp.node {
                    TemplatePart::Text(t) => out.push_str(t),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    });
    (store_path, project_id)
}

// ── Knowledge Entry ────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeEntry {
    pub id: String,
    pub content: String,
    pub source: KnowledgeSource,
    pub confidence: Option<f32>,
    #[serde(default)]
    pub category: Option<String>,
    /// Id of the current revision that replaced this entry, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Repo / project identifier this entry was learned for.
    /// `None` for legacy entries written before per-project scoping (see issue #359).
    #[serde(default)]
    pub project_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_accessed: DateTime<Utc>,
    pub access_count: u64,
    pub success_associations: u64,
}

impl KnowledgeEntry {
    /// Whether this entry is current (not superseded).
    pub fn is_current(&self) -> bool {
        self.superseded_by.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum KnowledgeSource {
    Direct,
    Interaction {
        question: String,
        answer: String,
        confidence: Option<f32>,
    },
    Document {
        path: String,
    },
    AgentTransfer {
        source_agent: String,
    },
}

// ── Knowledge Store ────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct KnowledgeStore {
    /// Root directory for the store (the path declared in `knowledge store:`).
    store_path: String,
    /// Optional repo/project scope. When `Some`, persistence and reads are
    /// confined to `{store_path}/{project_id}/`, isolating per-repo learning.
    /// When `None`, behaves identically to the pre-#359 unscoped layout.
    project_id: Option<String>,
    entries: Vec<KnowledgeEntry>,
    max_entries: usize,
    retention_days: Option<u64>,
    /// Inverted index: term -> list of (entry_index, term_frequency)
    tf_index: HashMap<String, Vec<(usize, f32)>>,
    /// Document count for IDF calculation
    doc_count: usize,
    /// Printed a warning already after recall's access-counter save failed.
    save_warning_emitted: bool,
    /// Resolved on-disk path for shared stores (#719). `None` keeps the
    /// declared path used by `new` / `new_scoped`.
    shared_json_path: Option<PathBuf>,
}

/// Shared, thread-safe handle to a KnowledgeStore.
/// Used by both agent context and endpoint executor to ensure
/// learn and recall operate on the same instance.
pub type SharedKnowledgeStore = Arc<Mutex<KnowledgeStore>>;

/// Open every agent-declared knowledge store for a server in source order
/// (#721). Each distinct live instance is returned once (`Arc::ptr_eq`); the
/// first error is returned as is. With more than one distinct store, prints
/// one stderr line naming the first, which endpoint recall and mastery use.
pub fn open_server_stores(program: &Program) -> Result<Vec<SharedKnowledgeStore>, RuntimeError> {
    let mut stores: Vec<SharedKnowledgeStore> = Vec::new();
    let first_declared = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(agent) => agent.knowledge.as_ref(),
            _ => None,
        })
        .map(|knowledge| resolve_store_config(&knowledge.node));
    for item in &program.items {
        let TopLevel::Agent(agent) = &item.node else {
            continue;
        };
        let Some(knowledge) = agent.knowledge.as_ref() else {
            continue;
        };
        let store = KnowledgeStore::open_declared(&knowledge.node)?;
        if !stores.iter().any(|existing| Arc::ptr_eq(existing, &store)) {
            stores.push(store);
        }
    }
    if stores.len() > 1 {
        if let Some((store_path, project_id)) = first_declared {
            match project_id {
                Some(project_id) => eprintln!(
                    "  Endpoint recall and mastery use knowledge store '{}' (project_id: '{}')",
                    store_path, project_id
                ),
                None => eprintln!(
                    "  Endpoint recall and mastery use knowledge store '{}'",
                    store_path
                ),
            }
        }
    }
    Ok(stores)
}

type SharedStoreRegistry = Mutex<HashMap<PathBuf, Weak<Mutex<KnowledgeStore>>>>;

const DEFAULT_MAX_ENTRIES: usize = 10_000;

static SHARED_STORES: OnceLock<SharedStoreRegistry> = OnceLock::new();

fn shared_store_registry() -> &'static SharedStoreRegistry {
    SHARED_STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn expand_store_path(store_path: &str) -> String {
    if store_path.starts_with("~/") {
        dirs::home_dir()
            .map(|h| h.join(&store_path[2..]).to_string_lossy().to_string())
            .unwrap_or_else(|| store_path.to_string())
    } else {
        store_path.to_string()
    }
}

fn declared_json_path(store_path: &str, project_id: Option<&str>) -> PathBuf {
    let root = Path::new(store_path);
    match project_id {
        Some(pid) => root.join(pid).join("knowledge.json"),
        None => root.join("knowledge.json"),
    }
}

/// Decision 2: walk the absolute path one component at a time. Prefix and root
/// are pushed, `..` pops, and a normal component is pushed and, if it exists,
/// replaced by its canonical path. A directory component that is a dangling
/// link is an error; a dangling file link stays a load error. Existing symlinks
/// are followed before any remaining `..` is applied, matching the OS.
fn resolve_shared_json_path(declared_json: &Path) -> std::io::Result<PathBuf> {
    let candidate = declared_json.to_path_buf();
    let absolute = if candidate.is_relative() {
        std::env::current_dir()?.join(candidate)
    } else {
        candidate
    };

    let components: Vec<Component<'_>> = absolute.components().collect();
    let mut resolved = PathBuf::new();
    for (idx, component) in components.iter().enumerate() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(segment) => {
                resolved.push(segment);
                match fs::canonicalize(&resolved) {
                    Ok(canonical) => resolved = canonical,
                    Err(_) if idx + 1 < components.len() => {
                        if fs::symlink_metadata(&resolved)
                            .is_ok_and(|meta| meta.file_type().is_symlink())
                        {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                format!("dangling directory symlink '{}'", resolved.display()),
                            ));
                        }
                    }
                    Err(_) => {}
                }
            }
        }
    }
    Ok(resolved)
}

/// Best-effort directory creation that lets the on-disk directory decide the
/// key spelling on case-insensitive file systems.
fn prepare_shared_store_path(resolved: PathBuf) -> PathBuf {
    let Some(parent) = resolved.parent() else {
        return resolved;
    };
    if crate::runtime::persistence::ensure_directory(parent).is_err() {
        return resolved;
    }
    let Ok(canonical_parent) = fs::canonicalize(parent) else {
        return resolved;
    };
    let Some(file_name) = resolved.file_name() else {
        return resolved;
    };
    let candidate = canonical_parent.join(file_name);
    fs::canonicalize(&candidate).unwrap_or(candidate)
}

fn retention_days_from_decl(kd: &KnowledgeDecl) -> Option<u64> {
    kd.retention.as_ref().map(|r| {
        let dur = &r.node;
        match dur.unit {
            DurationUnit::Days => dur.value,
            DurationUnit::Hours => dur.value / 24,
            DurationUnit::Minutes => dur.value / (24 * 60),
            DurationUnit::Seconds => dur.value / (24 * 60 * 60),
        }
    })
}

impl KnowledgeStore {
    pub fn new(
        store_path: &str,
        max_entries: Option<usize>,
        retention_days: Option<u64>,
    ) -> Result<Self, RuntimeError> {
        Self::new_scoped(store_path, None, max_entries, retention_days)
    }

    /// Per-repo scoped constructor (issue #359 / T8.4). When `project_id` is
    /// `Some`, persistence resolves to `{store_path}/{project_id}/knowledge.json`
    /// and recall results are filtered to that project.
    pub fn new_scoped(
        store_path: &str,
        project_id: Option<&str>,
        max_entries: Option<usize>,
        retention_days: Option<u64>,
    ) -> Result<Self, RuntimeError> {
        let expanded_path = expand_store_path(store_path);
        Self::from_config(expanded_path, project_id, max_entries, retention_days, None)
    }

    /// Open the process-wide live instance for the resolved store file (#719).
    /// Replacing the store's directory or file with a link, or making an
    /// unwritable parent writable while a run holds stores in it whose
    /// spellings differ only in case, is not supported.
    ///
    /// Lock order is always registry map, then store mutex. Code holding a
    /// store mutex must never lock the registry.
    pub fn open_shared(
        store_path: &str,
        project_id: Option<&str>,
        max_entries: Option<usize>,
        retention_days: Option<u64>,
    ) -> Result<SharedKnowledgeStore, RuntimeError> {
        let expanded_store_path = expand_store_path(store_path);
        let requested_max_entries = max_entries.unwrap_or(DEFAULT_MAX_ENTRIES);
        let declared_json = declared_json_path(&expanded_store_path, project_id);

        let mut registry = shared_store_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.retain(|_, weak| weak.strong_count() > 0);

        let resolved_json =
            resolve_shared_json_path(&declared_json).map_err(|e| RuntimeError::Storage {
                key: expanded_store_path.clone(),
                message: format!(
                    "failed to resolve knowledge store '{}' at '{}': {}",
                    expanded_store_path,
                    declared_json.display(),
                    e
                ),
            })?;
        let resolved_json = prepare_shared_store_path(resolved_json);

        if let Some(existing) = registry.get(&resolved_json).and_then(Weak::upgrade) {
            let store = existing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if store.project_id.as_deref() != project_id {
                return Err(RuntimeError::Storage {
                    key: expanded_store_path.clone(),
                    message: format!(
                        "knowledge store '{}' at '{}' is already open with project_id {:?}; requested {:?}",
                        expanded_store_path,
                        declared_json.display(),
                        store.project_id,
                        project_id
                    ),
                });
            }
            if store.max_entries != requested_max_entries || store.retention_days != retention_days
            {
                return Err(RuntimeError::Storage {
                    key: expanded_store_path.clone(),
                    message: format!(
                        "knowledge store '{}' at '{}' is already open with different limits: \
                         max_entries={} (requested {}), retention_days={:?} (requested {:?})",
                        expanded_store_path,
                        declared_json.display(),
                        store.max_entries,
                        requested_max_entries,
                        store.retention_days,
                        retention_days
                    ),
                });
            }
            drop(store);
            return Ok(existing);
        }

        let store = Self::from_config(
            expanded_store_path,
            project_id,
            max_entries,
            retention_days,
            Some(resolved_json.clone()),
        )?;
        let shared = Arc::new(Mutex::new(store));
        registry.insert(resolved_json, Arc::downgrade(&shared));
        Ok(shared)
    }

    pub fn open_declared(kd: &KnowledgeDecl) -> Result<SharedKnowledgeStore, RuntimeError> {
        let (store_path, project_id) = resolve_store_config(kd);
        let max_entries = kd.max_entries.as_ref().map(|m| m.node as usize);
        Self::open_shared(
            &store_path,
            project_id.as_deref(),
            max_entries,
            retention_days_from_decl(kd),
        )
    }

    /// Whether `kd` resolves to this store's file. Limits and `project_id` are
    /// not part of the comparison, and no directory is created.
    pub fn is_same_store(&self, kd: &KnowledgeDecl) -> bool {
        let (store_path, project_id) = resolve_store_config(kd);
        let declared_json =
            declared_json_path(&expand_store_path(&store_path), project_id.as_deref());
        let self_resolved = match &self.shared_json_path {
            Some(path) => path.clone(),
            None => {
                let self_json = declared_json_path(&self.store_path, self.project_id.as_deref());
                match resolve_shared_json_path(&self_json) {
                    Ok(path) => path,
                    Err(_) => return false,
                }
            }
        };
        match resolve_shared_json_path(&declared_json) {
            Ok(path) => path == self_resolved,
            Err(_) => false,
        }
    }

    fn from_config(
        expanded_path: String,
        project_id: Option<&str>,
        max_entries: Option<usize>,
        retention_days: Option<u64>,
        shared_json_path: Option<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        // If a scoped open finds an unscoped legacy file alongside (i.e. the
        // pre-#359 layout), warn the operator once. We do NOT auto-migrate —
        // the legacy file may contain entries from multiple repos and silent
        // attribution would be lossy. Migration is documented in the commit
        // that introduced this change.
        if let Some(pid) = project_id {
            let legacy_json = Path::new(&expanded_path).join("knowledge.json");
            let scoped_json = Path::new(&expanded_path).join(pid).join("knowledge.json");
            if legacy_json.exists() && !scoped_json.exists() {
                eprintln!(
                    "[forge] knowledge_store: legacy unscoped store detected at {}; \
                     starting fresh for project_id='{}'. To import existing entries, run: \
                     mkdir -p {0}/{1} && mv {0}/knowledge.json {0}/{1}/knowledge.json",
                    expanded_path, pid
                );
            }
        }

        let mut store = KnowledgeStore {
            store_path: expanded_path,
            project_id: project_id.map(|s| s.to_string()),
            entries: Vec::new(),
            max_entries: max_entries.unwrap_or(DEFAULT_MAX_ENTRIES),
            retention_days,
            tf_index: HashMap::new(),
            doc_count: 0,
            save_warning_emitted: false,
            shared_json_path,
        };
        store.load()?;
        store.evict_expired();
        store.rebuild_index();
        Ok(store)
    }

    /// Resolved on-disk JSON path. Scoped stores live at `{root}/{pid}/knowledge.json`;
    /// unscoped stores keep the original `{root}/knowledge.json` layout for backward
    /// compatibility.
    fn resolved_json_path(&self) -> PathBuf {
        self.shared_json_path
            .clone()
            .unwrap_or_else(|| declared_json_path(&self.store_path, self.project_id.as_deref()))
    }

    fn display_json_path(&self) -> PathBuf {
        declared_json_path(&self.store_path, self.project_id.as_deref())
    }

    // ── Learn ──────────────────────────────────────────────

    pub fn learn_direct(
        &mut self,
        content: &str,
        category: Option<&str>,
        confidence: Option<f32>,
    ) -> Result<(), RuntimeError> {
        let entry = KnowledgeEntry {
            id: Uuid::new_v4().to_string(),
            content: content.to_string(),
            source: KnowledgeSource::Direct,
            confidence: normalize_confidence(confidence),
            category: category.map(str::to_string),
            superseded_by: None,
            project_id: None,
            created_at: Utc::now(),
            last_accessed: Utc::now(),
            access_count: 0,
            success_associations: 0,
        };
        self.add_entry(entry)
    }

    pub fn learn_from_interaction(
        &mut self,
        question: &str,
        answer: &str,
        confidence: Option<f32>,
        category: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let confidence = normalize_confidence(confidence);
        let content = format!("Q: {question}\nA: {answer}");
        let entry = KnowledgeEntry {
            id: Uuid::new_v4().to_string(),
            content,
            source: KnowledgeSource::Interaction {
                question: question.to_string(),
                answer: answer.to_string(),
                confidence,
            },
            confidence,
            category: category.map(str::to_string),
            superseded_by: None,
            project_id: None,
            created_at: Utc::now(),
            last_accessed: Utc::now(),
            access_count: 0,
            success_associations: 0,
        };
        self.add_entry(entry)
    }

    pub fn learn_from_document(&mut self, path: &str) -> Result<usize, RuntimeError> {
        self.learn_from_document_at(Path::new(path), path, None)
    }

    pub fn learn_from_document_categorized(
        &mut self,
        path: &str,
        category: &str,
    ) -> Result<usize, RuntimeError> {
        self.learn_from_document_at(Path::new(path), path, Some(category.to_string()))
    }

    /// Learn the content of `file`; entries and errors name it `path`, as the
    /// program wrote it (#902).
    pub(crate) fn learn_from_document_at(
        &mut self,
        file: &Path,
        path: &str,
        category: Option<String>,
    ) -> Result<usize, RuntimeError> {
        let content = fs::read_to_string(file).map_err(|e| {
            RuntimeError::Unsupported(format!("failed to read document '{}': {}", path, e))
        })?;

        let chunks = chunk_text(&content, 500);
        let count = chunks.len();

        for chunk in chunks {
            let entry = KnowledgeEntry {
                id: Uuid::new_v4().to_string(),
                content: chunk,
                source: KnowledgeSource::Document {
                    path: path.to_string(),
                },
                confidence: Some(1.0),
                category: category.clone(),
                superseded_by: None,
                project_id: None,
                created_at: Utc::now(),
                last_accessed: Utc::now(),
                access_count: 0,
                success_associations: 0,
            };
            self.add_entry(entry)?;
        }

        Ok(count)
    }

    fn add_entry(&mut self, mut entry: KnowledgeEntry) -> Result<(), RuntimeError> {
        // Stamp the store's scope onto entries written through the learn API
        // so every persisted entry carries its project provenance (#359).
        // `merge_imported` preserves the original entry's project_id instead.
        entry.project_id = self.project_id.clone();

        // Content deduplication: exact match in this scope. The more certain
        // confidence counts.
        if let Some(idx) = self.entries.iter().position(|e| {
            e.is_current() && e.content == entry.content && e.project_id == entry.project_id
        }) {
            let previous = self.entries[idx].clone();
            if !upgrade_confidence(&mut self.entries[idx], entry.confidence) {
                return Ok(());
            }
            if let Err(err) = self.save() {
                self.entries[idx] = previous;
                return Err(err);
            }
            return Ok(());
        }

        // Evict LRU if at capacity — eviction invalidates postings indices
        let evicted = if self.entries.len() >= self.max_entries {
            self.evict_lru()
        } else {
            None
        };
        self.entries.push(entry);

        if let Err(err) = self.save() {
            // A failed write must not leave the entry in memory: deduplication
            // would otherwise swallow a retry once the store is writable again.
            self.entries.pop();
            if let Some((idx, evicted)) = evicted {
                self.entries.insert(idx, evicted);
            }
            self.rebuild_index();
            return Err(err);
        }

        if evicted.is_some() {
            self.rebuild_index();
        } else {
            let idx = self.entries.len() - 1;
            self.index_entry(idx);
        }
        Ok(())
    }

    // ── Recall (TF-IDF search) ─────────────────────────────

    /// Rank scope-visible entries matching `query`, best score first.
    fn ranked_matching_entries(&self, query: &str) -> (Vec<String>, Vec<(usize, f32)>) {
        let query_terms = tokenize(query);
        let mut scores: Vec<(usize, f32)> = Vec::new();

        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.is_current() {
                continue;
            }
            // Per-project recall scoping (#359): in a scoped store, only entries
            // tagged with the same project_id are visible. Path-isolation already
            // prevents cross-project loads in the normal flow; this filter
            // additionally hardens against contamination via `merge_imported`
            // or a hand-edited JSON file.
            if entry.project_id.as_deref() != self.project_id.as_deref() {
                continue;
            }
            let score = self.tfidf_score(&query_terms, idx);
            if score > 0.0 {
                scores.push((idx, score));
            }
        }

        // Sort by score descending.
        scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        (query_terms, scores)
    }

    /// Confidence for the entry at `first_returned_pos` in `scores`.
    /// Raw TF-IDF scores depend on corpus size and document length, making them
    /// poor direct confidence values. Instead, measure what fraction of query terms
    /// actually appear in the first returned entry — this directly answers "how well does
    /// this entry match what was asked?"
    fn match_confidence(
        &self,
        query_terms: &[String],
        scores: &[(usize, f32)],
        first_returned_pos: usize,
    ) -> f32 {
        if query_terms.is_empty() || first_returned_pos >= scores.len() {
            return 0.0;
        }
        let best_idx = scores[first_returned_pos].0;
        let best_doc_terms: std::collections::HashSet<String> =
            tokenize(&self.entries[best_idx].content)
                .into_iter()
                .collect();
        let query_set: std::collections::HashSet<&String> = query_terms.iter().collect();
        let matched = query_set
            .iter()
            .filter(|t| best_doc_terms.contains(**t))
            .count();
        let coverage = matched as f32 / query_set.len() as f32;

        // Bonus for score separation: if the first returned entry is
        // clearly better than its next competitor in score order — whether
        // that competitor was returned or skipped — the match is more
        // decisive
        let separation_bonus = match scores.get(first_returned_pos + 1) {
            Some((_, next)) if *next > 0.0 => {
                let ratio = scores[first_returned_pos].1 / *next;
                ((ratio - 1.0) * 0.1).clamp(0.0, 0.15)
            }
            None => 0.1, // single match gets a small bonus
            Some(_) => 0.0,
        };

        (coverage + separation_bonus).clamp(0.0, 1.0)
    }

    /// Recall matching entries within `token_budget` estimated tokens
    /// (`ceil(UTF-8 bytes / 4)`). Entries are returned whole or skipped,
    /// never clipped, and the `"\n---\n"` separator joining returned
    /// entries counts toward the budget; if nothing fits, the empty
    /// result (confidence 0.0) is returned.
    pub fn recall(&mut self, query: &str, token_budget: usize) -> ConfidentValue {
        if token_budget == 0 || self.entries.is_empty() {
            return knowledge_recall_value(Value::Text(String::new()), Some(0.0));
        }

        let (query_terms, scores) = self.ranked_matching_entries(query);

        // Collect entries within token budget, skipping (never clipping)
        // any entry that does not fit the remaining budget so later,
        // smaller entries may still be included.
        const SEPARATOR: &str = "\n---\n";
        let separator_tokens = estimate_tokens(SEPARATOR);
        let mut result_parts = Vec::new();
        let mut tokens_used = 0;
        let mut first_returned: Option<usize> = None;
        let mut stored_confidence = Some(1.0);

        for (pos, (idx, _)) in scores.iter().enumerate() {
            let entry = &self.entries[*idx];
            let entry_tokens = estimate_tokens(&entry.content);
            let separator_cost = if result_parts.is_empty() {
                0
            } else {
                separator_tokens
            };

            if tokens_used + separator_cost + entry_tokens > token_budget {
                continue;
            }

            first_returned.get_or_insert(pos);
            stored_confidence =
                combine_confidence(stored_confidence, normalize_confidence(entry.confidence));
            result_parts.push(entry.content.clone());
            tokens_used += separator_cost + entry_tokens;

            // Update access metadata
            self.entries[*idx].last_accessed = Utc::now();
            self.entries[*idx].access_count += 1;
        }

        let Some(p) = first_returned else {
            return knowledge_recall_value(Value::Text(String::new()), Some(0.0));
        };

        // Compute confidence from the first entry actually returned: a
        // better-placed entry skipped as too large must not inflate it.
        let match_confidence = self.match_confidence(&query_terms, &scores, p);
        let confidence = combine_confidence(Some(match_confidence), stored_confidence);
        let text = result_parts.join(SEPARATOR);

        if let Err(err) = self.save() {
            if !self.save_warning_emitted {
                self.save_warning_emitted = true;
                eprintln!("[forge] knowledge_store: warning: {}", err);
            }
        }

        knowledge_recall_value(Value::Text(text), confidence)
    }

    /// List matching references within `limit` entries, best match first.
    /// Each record carries `id`, `source`, `created_at`, `confidence`, and
    /// `tokens`; never the entry text or an interaction's question. Changes
    /// no access metadata and saves nothing.
    pub fn list(&self, query: &str, limit: usize) -> ConfidentValue {
        let empty = || knowledge_recall_value(Value::List(Vec::new()), Some(0.0));
        if limit == 0 || self.entries.is_empty() {
            return empty();
        }

        let (query_terms, scores) = self.ranked_matching_entries(query);
        if scores.is_empty() {
            return empty();
        }
        let match_confidence = self.match_confidence(&query_terms, &scores, 0);
        let mut stored_confidence = Some(1.0);
        for (idx, _) in scores.iter().take(limit) {
            stored_confidence = combine_confidence(
                stored_confidence,
                normalize_confidence(self.entries[*idx].confidence),
            );
        }
        let confidence = combine_confidence(Some(match_confidence), stored_confidence);
        let records = scores
            .iter()
            .take(limit)
            .map(|(idx, _)| {
                let entry = &self.entries[*idx];
                let mut fields = HashMap::new();
                fields.insert(
                    "id".into(),
                    ConfidentValue::deterministic(Value::Text(entry.id.clone())),
                );
                fields.insert(
                    "source".into(),
                    ConfidentValue::deterministic(Value::Text(
                        source_kind(&entry.source).to_string(),
                    )),
                );
                fields.insert(
                    "created_at".into(),
                    ConfidentValue::deterministic(Value::Text(entry.created_at.to_rfc3339())),
                );
                fields.insert(
                    "confidence".into(),
                    match normalize_confidence(entry.confidence) {
                        Some(confidence) => {
                            ConfidentValue::deterministic(Value::Number(confidence as f64))
                        }
                        None => ConfidentValue::unknown(Value::Unit),
                    },
                );
                fields.insert(
                    "tokens".into(),
                    ConfidentValue::deterministic(Value::Number(
                        estimate_tokens(&entry.content) as f64
                    )),
                );
                knowledge_recall_value(Value::Record(fields), confidence)
            })
            .collect();

        knowledge_recall_value(Value::List(records), confidence)
    }

    /// Open one entry in this store's project scope by id. Returns its whole
    /// text with the stored confidence, updating access metadata and saving
    /// like `recall`. Fails if the id is unknown in scope or the whole entry
    /// exceeds `max_tokens` estimated tokens.
    pub fn open(&mut self, id: &str, max_tokens: usize) -> Result<ConfidentValue, RuntimeError> {
        let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.id == id && e.project_id.as_deref() == self.project_id.as_deref())
        else {
            return Err(RuntimeError::FlowError(format!(
                "knowledge.open: unknown id `{id}`"
            )));
        };
        if !self.entries[idx].is_current() {
            let current = self.current_successor_id(&self.entries[idx]);
            return Err(RuntimeError::FlowError(format!(
                "knowledge.open: entry `{id}` is superseded; current id is `{current}`"
            )));
        }
        let entry_tokens = estimate_tokens(&self.entries[idx].content);
        if entry_tokens > max_tokens {
            return Err(RuntimeError::FlowError(format!(
                "knowledge.open: entry `{id}` is {entry_tokens} estimated tokens, over max_tokens {max_tokens}"
            )));
        }
        let text = self.entries[idx].content.clone();
        let confidence = normalize_confidence(self.entries[idx].confidence);

        self.entries[idx].last_accessed = Utc::now();
        self.entries[idx].access_count += 1;
        if let Err(err) = self.save() {
            if !self.save_warning_emitted {
                self.save_warning_emitted = true;
                eprintln!("[forge] knowledge_store: warning: {}", err);
            }
        }

        Ok(knowledge_recall_value(Value::Text(text), confidence))
    }

    /// Follow `superseded_by` links to the last known id in the chain. Stops
    /// after at most as many steps as there are entries so a damaged file with
    /// a cycle cannot hang; a successor that is not stored (or not in scope)
    /// is itself the last known id.
    fn current_successor_id(&self, entry: &KnowledgeEntry) -> String {
        let mut current = entry.id.clone();
        let mut successor = entry.superseded_by.clone();
        for _ in 0..self.entries.len() {
            let Some(next) = successor else {
                break;
            };
            current = next.clone();
            successor = self
                .entries
                .iter()
                .find(|e| e.id == next && e.project_id.as_deref() == self.project_id.as_deref())
                .and_then(|e| e.superseded_by.clone());
        }
        current
    }

    /// Supersede the current entry `id` with `content` at `confidence`, linking
    /// the old entry to its successor in one write and returning the current
    /// id. A current entry in scope with exactly `content` is reused instead
    /// of storing a duplicate; `content` equal to the entry itself changes
    /// nothing.
    pub fn supersede(
        &mut self,
        id: &str,
        content: &str,
        confidence: Option<f32>,
    ) -> Result<String, RuntimeError> {
        let confidence = normalize_confidence(confidence);
        let Some(old_idx) = self
            .entries
            .iter()
            .position(|e| e.id == id && e.project_id.as_deref() == self.project_id.as_deref())
        else {
            return Err(RuntimeError::FlowError(format!(
                "knowledge.supersede: unknown id `{id}`"
            )));
        };
        if !self.entries[old_idx].is_current() {
            let current = self.current_successor_id(&self.entries[old_idx]);
            return Err(RuntimeError::FlowError(format!(
                "knowledge.supersede: entry `{id}` is already superseded; current id is `{current}`"
            )));
        }

        let existing = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| {
                e.is_current()
                    && e.project_id.as_deref() == self.project_id.as_deref()
                    && e.content == content
            })
            .map(|(idx, e)| (idx, e.id.clone()));

        let previous_entries = self.entries.clone();
        let (link_to, new_entry) = match existing {
            Some((existing_idx, existing_id)) => {
                if existing_idx == old_idx {
                    return Ok(id.to_string());
                }
                upgrade_confidence(&mut self.entries[existing_idx], confidence);
                (existing_id, None)
            }
            None => {
                let new_id = Uuid::new_v4().to_string();
                let entry = KnowledgeEntry {
                    id: new_id.clone(),
                    content: content.to_string(),
                    source: KnowledgeSource::Direct,
                    confidence,
                    category: self.entries[old_idx].category.clone(),
                    superseded_by: None,
                    project_id: self.project_id.clone(),
                    created_at: Utc::now(),
                    last_accessed: Utc::now(),
                    access_count: 0,
                    success_associations: 0,
                };
                (new_id, Some(entry))
            }
        };

        // Link before eviction so the old entry counts as superseded and is
        // evicted first; the new entry is pushed after eviction and survives.
        self.entries[old_idx].superseded_by = Some(link_to.clone());
        if let Some(new_entry) = new_entry {
            while self.entries.len() >= self.max_entries && !self.entries.is_empty() {
                let _ = self.evict_lru();
            }
            self.entries.push(new_entry);
        }

        if let Err(err) = self.save() {
            self.entries = previous_entries;
            self.rebuild_index();
            return Err(err);
        }
        self.rebuild_index();
        Ok(link_to)
    }

    fn tfidf_score(&self, query_terms: &[String], doc_idx: usize) -> f32 {
        let mut score = 0.0;

        for term in query_terms {
            if let Some(postings) = self.tf_index.get(term) {
                let df = postings.len() as f32;
                let idf = ((self.doc_count as f32) / df).ln() + 1.0;

                for &(idx, tf) in postings {
                    if idx == doc_idx {
                        score += tf * idf;
                    }
                }
            }
        }

        score
    }

    // ── Persistence ────────────────────────────────────────

    fn storage_error(&self, message: String) -> RuntimeError {
        RuntimeError::Storage {
            key: self.store_path.clone(),
            message,
        }
    }

    fn save(&self) -> Result<(), RuntimeError> {
        let json_path = self.resolved_json_path();
        let display_json = self.display_json_path();
        let json = serde_json::to_string_pretty(&self.entries).map_err(|e| {
            self.storage_error(format!(
                "failed to serialize knowledge store '{}': {}",
                self.store_path, e
            ))
        })?;
        write_file_atomic(&json_path, &display_json, json.as_bytes()).map_err(|e| match e {
            WriteFileError::CreateDirectory { directory, source } => self.storage_error(format!(
                "failed to create knowledge store directory '{}': {}",
                directory.display(),
                source
            )),
            WriteFileError::ResolveSymlink { path, source } => self.storage_error(format!(
                "failed to resolve knowledge store symlink '{}': {}",
                path.display(),
                source
            )),
            WriteFileError::ReadOnly { path } => self.storage_error(format!(
                "failed to write knowledge store '{}' at '{}': permission denied (file is read-only)",
                self.store_path,
                path.display()
            )),
            WriteFileError::Inspect { path, source } => self.storage_error(format!(
                "failed to inspect knowledge store '{}' at '{}': {}",
                self.store_path,
                path.display(),
                source
            )),
            WriteFileError::Write { path, source } => self.storage_error(format!(
                "failed to write knowledge store '{}' at '{}': {}",
                self.store_path,
                path.display(),
                source
            )),
        })
    }

    fn load(&mut self) -> Result<(), RuntimeError> {
        let json_path = self.resolved_json_path();
        let display_json = self.display_json_path();
        let data = match fs::read_to_string(&json_path) {
            Ok(data) => data,
            // A missing file is an empty store, except a dangling symlink:
            // symlink_metadata succeeds on the link itself, so report damage.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&json_path).is_ok() {
                    return Err(self.storage_error(format!(
                        "failed to read knowledge store '{}': dangling symlink",
                        display_json.display()
                    )));
                }
                return Ok(());
            }
            // NotADirectory means an ancestor is not a directory, so the store
            // file cannot exist either; other errors (permission denied,
            // IsADirectory, invalid UTF-8) are damage.
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Ok(()),
            Err(e) => {
                return Err(self.storage_error(format!(
                    "failed to read knowledge store '{}': {}",
                    display_json.display(),
                    e
                )));
            }
        };
        let entries = serde_json::from_str::<Vec<KnowledgeEntry>>(&data).map_err(|e| {
            self.storage_error(format!(
                "failed to parse knowledge store '{}': {}",
                display_json.display(),
                e
            ))
        })?;
        self.entries = entries;
        Ok(())
    }

    // ── Index management ───────────────────────────────────

    fn rebuild_index(&mut self) {
        self.tf_index.clear();
        self.doc_count = 0;

        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.is_current() {
                continue;
            }
            self.doc_count += 1;
            let terms = tokenize(&entry.content);
            let total = terms.len() as f32;
            if total == 0.0 {
                continue;
            }

            let mut term_counts: HashMap<&str, usize> = HashMap::new();
            for term in &terms {
                *term_counts.entry(term.as_str()).or_insert(0) += 1;
            }

            for (term, count) in term_counts {
                let tf = count as f32 / total;
                self.tf_index
                    .entry(term.to_string())
                    .or_default()
                    .push((idx, tf));
            }
        }
    }

    /// Incrementally index a single newly-appended entry.
    /// O(1) per entry vs O(N) for `rebuild_index`.
    fn index_entry(&mut self, idx: usize) {
        self.doc_count = self.entries.iter().filter(|e| e.is_current()).count();
        let entry = &self.entries[idx];
        if !entry.is_current() {
            return;
        }
        let terms = tokenize(&entry.content);
        let total = terms.len() as f32;
        if total == 0.0 {
            return;
        }

        let mut term_counts: HashMap<&str, usize> = HashMap::new();
        for term in &terms {
            *term_counts.entry(term.as_str()).or_insert(0) += 1;
        }

        for (term, count) in term_counts {
            let tf = count as f32 / total;
            self.tf_index
                .entry(term.to_string())
                .or_default()
                .push((idx, tf));
        }
    }

    // ── Eviction ───────────────────────────────────────────

    fn evict_expired(&mut self) {
        if let Some(days) = self.retention_days {
            let cutoff = Utc::now() - chrono::Duration::days(days as i64);
            self.entries.retain(|e| e.created_at > cutoff);
        }
    }

    fn evict_lru(&mut self) -> Option<(usize, KnowledgeEntry)> {
        if self.entries.is_empty() {
            return None;
        }

        // Superseded entries first (false sorts before true), then oldest
        // access among the entries in that group.
        let oldest_idx = self
            .entries
            .iter()
            .enumerate()
            .min_by_key(|(_, e)| (e.is_current(), e.last_accessed))
            .map(|(idx, _)| idx)
            .expect("non-empty entries");

        Some((oldest_idx, self.entries.remove(oldest_idx)))
    }

    pub fn entry_count(&self) -> usize {
        self.entries.iter().filter(|e| e.is_current()).count()
    }

    // ── Portability ───────────────────────────────────────

    pub fn export_entries(&self) -> Vec<KnowledgeEntry> {
        self.entries
            .iter()
            .filter(|e| e.is_current())
            .cloned()
            .collect()
    }

    pub fn export_filtered(
        &self,
        predicate: impl Fn(&KnowledgeEntry) -> bool,
    ) -> Vec<KnowledgeEntry> {
        self.entries
            .iter()
            .filter(|e| e.is_current() && predicate(e))
            .cloned()
            .collect()
    }

    pub fn export_by_category(&self, category: &str) -> Vec<KnowledgeEntry> {
        self.export_filtered(|e| e.category.as_deref() == Some(category))
    }

    pub fn export_above_confidence(&self, min_confidence: f32) -> Vec<KnowledgeEntry> {
        self.export_filtered(|e| {
            normalize_confidence(e.confidence).is_some_and(|c| c >= min_confidence)
        })
    }

    pub fn merge_imported(&mut self, entries: Vec<KnowledgeEntry>) -> Result<usize, RuntimeError> {
        let mut existing: std::collections::HashSet<(String, Option<String>)> = self
            .entries
            .iter()
            .filter(|e| e.is_current())
            .map(|e| (e.content.clone(), e.project_id.clone()))
            .collect();
        let superseded_ids: std::collections::HashSet<String> = self
            .entries
            .iter()
            .filter(|e| !e.is_current())
            .map(|e| e.id.clone())
            .collect();
        let previous_entries = self.entries.clone();

        let mut added = 0;
        let mut changed = false;
        for entry in entries {
            // A transferred entry that this store already replaced is skipped
            // so the replacement stays in force and the id is not stored twice.
            if superseded_ids.contains(&entry.id) {
                continue;
            }
            let key = (entry.content.clone(), entry.project_id.clone());
            if !existing.insert(key) {
                if let Some(stored) = self.entries.iter_mut().find(|e| {
                    e.is_current() && e.content == entry.content && e.project_id == entry.project_id
                }) {
                    changed |= upgrade_confidence(stored, entry.confidence);
                }
                continue;
            }
            // Evict LRU if at capacity
            while self.entries.len() >= self.max_entries {
                let _ = self.evict_lru();
            }
            self.entries.push(entry);
            added += 1;
            changed = true;
        }

        if changed {
            self.rebuild_index();
            if let Err(err) = self.save() {
                self.entries = previous_entries;
                self.rebuild_index();
                return Err(err);
            }
        }

        Ok(added)
    }
}

// ── Utilities ──────────────────────────────────────────────

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() > 1)
        .map(String::from)
        .collect()
}

fn estimate_tokens(text: &str) -> usize {
    // Estimate only — not a model tokenizer: ceil(UTF-8 bytes / 4).
    text.len().div_ceil(4)
}

fn normalize_confidence(confidence: Option<f32>) -> Option<f32> {
    confidence.map(|c| {
        if c.is_finite() {
            c.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

fn upgrade_confidence(entry: &mut KnowledgeEntry, confidence: Option<f32>) -> bool {
    let Some(new) = normalize_confidence(confidence) else {
        return false;
    };
    if normalize_confidence(entry.confidence).is_some_and(|old| old >= new) {
        return false;
    }
    entry.confidence = Some(new);
    if let KnowledgeSource::Interaction { confidence, .. } = &mut entry.source {
        *confidence = Some(new);
    }
    true
}

fn knowledge_recall_value(value: Value, confidence: Option<f32>) -> ConfidentValue {
    match confidence {
        Some(c) => ConfidentValue {
            value,
            confidence: Some(c),
            source: ConfidenceSource::KnowledgeRecall(c),
        },
        None => ConfidentValue::unknown(value),
    }
}

fn source_kind(source: &KnowledgeSource) -> &'static str {
    match source {
        KnowledgeSource::Direct => "direct",
        KnowledgeSource::Interaction { .. } => "interaction",
        KnowledgeSource::Document { .. } => "document",
        KnowledgeSource::AgentTransfer { .. } => "transfer",
    }
}

fn chunk_text(text: &str, max_words: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= max_words {
        return vec![text.to_string()];
    }

    words
        .chunks(max_words)
        .map(|chunk| chunk.join(" "))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn volume_is_case_insensitive(dir: &Path) -> bool {
        let probe = dir.join("a");
        fs::create_dir_all(&probe).unwrap();
        let insensitive = dir.join("A").exists();
        fs::remove_dir_all(&probe).unwrap();
        insensitive
    }

    fn parsed_knowledge_decl(source: &str) -> KnowledgeDecl {
        let program = crate::parser::parse(source).unwrap();
        program
            .items
            .iter()
            .find_map(|item| match &item.node {
                crate::ast::TopLevel::Agent(agent) => agent.knowledge.as_ref().cloned(),
                _ => None,
            })
            .map(|kd| kd.node)
            .expect("knowledge declaration")
    }

    #[test]
    fn test_learn_and_recall() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct("Rust is a systems programming language", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("Python is great for data science", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("FORGE is built with Rust", None, Some(1.0))
            .unwrap();

        let result = store.recall("Rust programming", 1000);
        assert!(matches!(result.confidence, Some(c) if c > 0.0));

        let text = format!("{}", result.value);
        assert!(text.contains("Rust"));
    }

    #[test]
    fn test_learn_from_interaction() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_from_interaction(
                "How do I search GPU offers?",
                "Use vastai search offers",
                Some(0.9),
                None,
            )
            .unwrap();

        let result = store.recall("GPU offers search", 1000);
        assert!(matches!(result.confidence, Some(c) if c > 0.0));
    }

    #[test]
    fn test_persistence() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();

        {
            let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
            store
                .learn_direct("persistent fact", None, Some(1.0))
                .unwrap();
        }

        // Reload
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(store.entry_count(), 1);

        let result = store.recall("persistent", 1000);
        assert!(matches!(result.confidence, Some(c) if c > 0.0));
    }

    #[test]
    fn test_max_entries_eviction() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(3), None).unwrap();

        store.learn_direct("fact one", None, Some(1.0)).unwrap();
        store.learn_direct("fact two", None, Some(1.0)).unwrap();
        store.learn_direct("fact three", None, Some(1.0)).unwrap();
        store.learn_direct("fact four", None, Some(1.0)).unwrap();

        assert_eq!(store.entry_count(), 3);
    }

    #[test]
    fn test_empty_recall() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        let result = store.recall("anything", 1000);
        assert_eq!(result.confidence, Some(0.0));
    }

    #[test]
    fn test_recall_confidence_scales_with_term_coverage() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct(
                "[TASKS] FORGE task declaration pattern needs gives do give",
                None,
                Some(1.0),
            )
            .unwrap();
        store
            .learn_direct("Python is great for data science", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("Unrelated content about cooking recipes", None, Some(1.0))
            .unwrap();

        // High coverage: all query terms match the first entry
        let result = store.recall("FORGE task declaration needs gives", 1000);
        assert!(
            matches!(result.confidence, Some(c) if c >= 0.8),
            "Full term coverage should produce sure confidence, got {:?}",
            result.confidence
        );

        // Partial coverage: only some terms match
        let result = store.recall("FORGE agent lifecycle", 1000);
        assert!(
            matches!(result.confidence, Some(c) if c < 0.8 && c > 0.0),
            "Partial coverage should produce unsure or lower confidence, got {:?}",
            result.confidence
        );

        // No coverage: no terms match
        let result = store.recall("quantum computing blockchain", 1000);
        assert_eq!(
            result.confidence,
            Some(0.0),
            "No matches should produce zero confidence"
        );
    }

    #[test]
    fn test_export_entries() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store.learn_direct("fact alpha", None, Some(1.0)).unwrap();
        store.learn_direct("fact beta", None, Some(1.0)).unwrap();

        let exported = store.export_entries();
        assert_eq!(exported.len(), 2);
        assert!(exported.iter().any(|e| e.content == "fact alpha"));
        assert!(exported.iter().any(|e| e.content == "fact beta"));
    }

    #[test]
    fn test_merge_imported_deduplicates() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct("existing fact", None, Some(1.0))
            .unwrap();

        let imported = vec![
            KnowledgeEntry {
                id: Uuid::new_v4().to_string(),
                content: "existing fact".to_string(),
                source: KnowledgeSource::Direct,
                confidence: Some(1.0),
                category: None,
                superseded_by: None,
                project_id: None,
                created_at: Utc::now(),
                last_accessed: Utc::now(),
                access_count: 0,
                success_associations: 0,
            },
            KnowledgeEntry {
                id: Uuid::new_v4().to_string(),
                content: "new imported fact".to_string(),
                source: KnowledgeSource::Direct,
                confidence: Some(1.0),
                category: None,
                superseded_by: None,
                project_id: None,
                created_at: Utc::now(),
                last_accessed: Utc::now(),
                access_count: 0,
                success_associations: 0,
            },
        ];

        let added = store.merge_imported(imported).unwrap();
        assert_eq!(added, 1);
        assert_eq!(store.entry_count(), 2);
    }

    #[test]
    fn test_tokenize() {
        let tokens = tokenize("Hello, World! How are you?");
        assert!(tokens.contains(&"hello".to_string()));
        assert!(tokens.contains(&"world".to_string()));
        assert!(tokens.contains(&"how".to_string()));
    }

    #[test]
    fn test_dedup_on_learn() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct("FORGE is a language", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("FORGE is a language", None, Some(1.0))
            .unwrap(); // duplicate
        store
            .learn_direct("FORGE is a language", None, Some(1.0))
            .unwrap(); // duplicate

        assert_eq!(store.entry_count(), 1);

        // But different content is accepted
        store
            .learn_direct("Rust is a language", None, Some(1.0))
            .unwrap();
        assert_eq!(store.entry_count(), 2);
    }

    #[test]
    fn test_incremental_index_matches_full_rebuild() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct("Rust is a systems programming language", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("Python is great for data science", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("FORGE is built with Rust", None, Some(1.0))
            .unwrap();

        // Recall should work correctly with incrementally-built index
        let result = store.recall("Rust programming", 1000);
        assert!(matches!(result.confidence, Some(c) if c > 0.0));
        let text = format!("{}", result.value);
        assert!(text.contains("Rust"));
    }

    #[test]
    fn test_oversized_first_hit_alone_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        // 9,014 bytes: 2,254 estimated tokens, over a 2,000 budget.
        let oversized = format!("sample {}ENDMARK", "abcdefgh ".repeat(1000));
        assert_eq!(estimate_tokens(&oversized), 2254);
        store.learn_direct(&oversized, None, Some(1.0)).unwrap();

        let result = store.recall("sample", 2000);
        assert_eq!(result.confidence, Some(0.0));
        assert_eq!(format!("{}", result.value), "");
        assert_eq!(store.export_entries()[0].access_count, 0);
    }

    #[test]
    fn test_zero_budget_returns_empty_with_zero_confidence() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha beta", None, Some(1.0)).unwrap();

        let result = store.recall("alpha", 0);
        assert_eq!(format!("{}", result.value), "");
        assert_eq!(result.confidence, Some(0.0));
        assert_eq!(store.export_entries()[0].access_count, 0);
    }

    #[test]
    fn test_oversized_best_hit_skipped_for_smaller_hit() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        // Repeated terms give this oversized entry the best score, and it
        // covers both query terms — the small entry only covers "sample".
        store
            .learn_direct(&"sample zebra ".repeat(1500), None, Some(1.0))
            .unwrap();
        store.learn_direct("sample tiny", None, Some(1.0)).unwrap();

        let result = store.recall("sample zebra", 2000);
        assert_eq!(format!("{}", result.value), "sample tiny");
        // Confidence must describe the returned entry only: it must equal
        // what the small entry alone gives in a store holding only it.
        let solo_path = tmp
            .path()
            .join("solo_knowledge")
            .to_string_lossy()
            .to_string();
        let mut solo = KnowledgeStore::new(&solo_path, Some(100), None).unwrap();
        solo.learn_direct("sample tiny", None, Some(1.0)).unwrap();
        let solo_result = solo.recall("sample zebra", 2000);
        assert_eq!(format!("{}", solo_result.value), "sample tiny");
        assert_eq!(result.confidence, solo_result.confidence);
        let exported = store.export_entries();
        assert_eq!(exported[0].access_count, 0);
        assert_eq!(exported[1].access_count, 1);
    }

    #[test]
    fn test_skipped_tie_is_not_counted_as_separation() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        // The oversized entry ties the small hit on score but is skipped as too
        // large. The tie must not read as separation, and confidence must
        // describe the first entry actually returned.
        store.learn_direct("alpha beta", None, Some(1.0)).unwrap();
        store
            .learn_direct(&"alpha beta ".repeat(1000), None, Some(1.0))
            .unwrap();
        store.learn_direct("alpha gamma", None, Some(1.0)).unwrap();

        let result = store.recall("alpha beta delta", 2000);
        assert_eq!(format!("{}", result.value), "alpha beta\n---\nalpha gamma");
        assert!(
            result
                .confidence
                .map(|c| (c - 2.0 / 3.0).abs() < 1e-6)
                .unwrap_or(false),
            "expected 2/3 coverage with no separation bonus, got {:?}",
            result.confidence
        );
    }

    #[test]
    fn test_two_entries_fit_together_within_budget() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp
            .path()
            .join("test_knowledge")
            .to_string_lossy()
            .to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store
            .learn_direct("alpha beta gamma", None, Some(1.0))
            .unwrap();
        store.learn_direct("alpha delta", None, Some(1.0)).unwrap();

        // 4 + 3 entry tokens + 2 for the "\n---\n" separator = 9.
        let result = store.recall("alpha", 9);
        let text = format!("{}", result.value);
        assert!(text.contains("alpha beta gamma"), "got: {text}");
        assert!(text.contains("alpha delta"), "got: {text}");
        assert!(estimate_tokens(&text) <= 9, "got: {text}");

        // One token less and the separator pushes the second entry over.
        let result = store.recall("alpha", 8);
        assert_eq!(format!("{}", result.value), "alpha delta");
    }

    fn listed_records(result: &ConfidentValue) -> Vec<&ConfidentValue> {
        match &result.value {
            Value::List(items) => items.iter().collect(),
            other => panic!("expected a list, got {other:?}"),
        }
    }

    fn record_text<'a>(record: &'a ConfidentValue, field: &str) -> &'a str {
        let Value::Record(fields) = &record.value else {
            panic!("expected a record, got {:?}", record.value);
        };
        match &fields
            .get(field)
            .unwrap_or_else(|| panic!("missing field `{field}`"))
            .value
        {
            Value::Text(text) => text,
            other => panic!("field `{field}` is not Text: {other:?}"),
        }
    }

    fn record_number(record: &ConfidentValue, field: &str) -> f64 {
        let Value::Record(fields) = &record.value else {
            panic!("expected a record, got {:?}", record.value);
        };
        match &fields
            .get(field)
            .unwrap_or_else(|| panic!("missing field `{field}`"))
            .value
        {
            Value::Number(number) => *number,
            other => panic!("field `{field}` is not Number: {other:?}"),
        }
    }

    #[test]
    fn knowledge_list_orders_matches_and_honors_limit() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        store.learn_direct("alpha beta", None, Some(1.0)).unwrap();
        store
            .learn_direct("alpha alpha beta", None, Some(1.0))
            .unwrap();
        store
            .learn_direct("alpha gamma delta", None, Some(1.0))
            .unwrap();
        let ids: Vec<String> = store.export_entries().into_iter().map(|e| e.id).collect();

        let query = store.recall("alpha", 1000);
        let listed = store.list("alpha", 2);
        assert_eq!(listed.confidence, query.confidence);
        assert!(
            matches!(listed.source, ConfidenceSource::KnowledgeRecall(c) if Some(c) == listed.confidence)
        );

        let records = listed_records(&listed);
        assert_eq!(records.len(), 2);
        assert_eq!(record_text(records[0], "id"), ids[1]);
        assert_eq!(record_text(records[1], "id"), ids[0]);
        assert_eq!(record_text(records[0], "source"), "direct");
        assert_eq!(record_number(records[0], "confidence"), 1.0);
        assert_eq!(
            record_number(records[0], "tokens"),
            estimate_tokens("alpha alpha beta") as f64
        );
        assert!(!record_text(records[0], "created_at").is_empty());

        // A limit larger than the matches returns every match in score order.
        let all = store.list("alpha", 10);
        let all_ids: Vec<&str> = listed_records(&all)
            .iter()
            .map(|record| record_text(record, "id"))
            .collect();
        assert_eq!(
            all_ids,
            vec![ids[1].as_str(), ids[0].as_str(), ids[2].as_str()]
        );

        // limit 0 and no match both give an empty list with confidence 0.
        let zero = store.list("alpha", 0);
        assert!(listed_records(&zero).is_empty());
        assert_eq!(zero.confidence, Some(0.0));
        assert!(matches!(
            zero.source,
            ConfidenceSource::KnowledgeRecall(c) if c == 0.0
        ));
        let none = store.list("omega", 10);
        assert!(listed_records(&none).is_empty());
        assert_eq!(none.confidence, Some(0.0));
    }

    #[test]
    fn knowledge_list_records_carry_match_confidence() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha beta", None, Some(1.0)).unwrap();
        store.learn_direct("alpha gamma", None, Some(1.0)).unwrap();

        let listed = store.list("alpha zebra", 5);
        assert!(
            matches!(listed.confidence, Some(c) if c < 0.8),
            "expected match confidence below sure, got {:?}",
            listed.confidence
        );
        let records = listed_records(&listed);
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record.confidence, listed.confidence);
            assert!(
                matches!(record.source, ConfidenceSource::KnowledgeRecall(c) if Some(c) == listed.confidence)
            );
            assert_eq!(record_number(record, "confidence"), 1.0);
            let Value::Record(fields) = &record.value else {
                panic!("expected a record, got {:?}", record.value);
            };
            for field in fields.values() {
                assert_eq!(field.confidence, Some(1.0));
                assert!(matches!(field.source, ConfidenceSource::Deterministic));
            }
        }
    }

    #[test]
    fn knowledge_learn_from_interaction_normalizes_confidence_and_reloads() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_from_interaction("high question", "answer", Some(5.0), None)
            .unwrap();
        store
            .learn_from_interaction("low question", "answer", Some(-3.0), None)
            .unwrap();
        store
            .learn_from_interaction("nan question", "answer", Some(f32::NAN), None)
            .unwrap();

        let assert_learned = |entries: &[KnowledgeEntry]| {
            let expected = [
                (Some(1.0), Some(1.0)),
                (Some(0.0), Some(0.0)),
                (Some(0.0), Some(0.0)),
            ];
            assert_eq!(entries.len(), expected.len());
            for (entry, (confidence, source_confidence)) in entries.iter().zip(expected) {
                assert_eq!(entry.confidence, confidence);
                match &entry.source {
                    KnowledgeSource::Interaction { confidence, .. } => {
                        assert_eq!(*confidence, source_confidence)
                    }
                    other => panic!("expected interaction source, got {other:?}"),
                }
            }
        };
        let ids: Vec<String> = store.export_entries().into_iter().map(|e| e.id).collect();
        assert_learned(&store.export_entries());

        let mut reloaded = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_learned(&reloaded.export_entries());

        let listed = reloaded.list("question", 10);
        let listed_confidence: HashMap<&str, f64> = listed_records(&listed)
            .iter()
            .map(|record| {
                (
                    record_text(record, "id"),
                    record_number(record, "confidence"),
                )
            })
            .collect();
        assert_eq!(listed_confidence[ids[0].as_str()], 1.0);
        assert_eq!(listed_confidence[ids[1].as_str()], 0.0);
        assert_eq!(listed_confidence[ids[2].as_str()], 0.0);

        for (id, expected) in [(&ids[0], 1.0), (&ids[1], 0.0), (&ids[2], 0.0)] {
            let opened = reloaded.open(id, 100).unwrap();
            assert_eq!(opened.confidence, Some(expected));
            assert!(matches!(opened.source, ConfidenceSource::KnowledgeRecall(c) if c == expected));
        }
    }

    #[test]
    fn knowledge_list_and_open_normalize_legacy_stored_confidence() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        let mut entries = Vec::new();
        for (marker, confidence) in [("high", 5.0), ("low", -3.0), ("nan", f32::NAN)] {
            let mut legacy = entry(&format!("legacy {marker} fact"));
            legacy.confidence = Some(confidence);
            legacy.source = KnowledgeSource::Interaction {
                question: format!("legacy {marker} question"),
                answer: "answer".to_string(),
                confidence: Some(confidence),
            };
            entries.push(legacy);
        }
        let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        store.entries = entries;
        store.rebuild_index();

        let listed = store.list("legacy", 10);
        let listed_confidence: HashMap<&str, f64> = listed_records(&listed)
            .iter()
            .map(|record| {
                (
                    record_text(record, "id"),
                    record_number(record, "confidence"),
                )
            })
            .collect();
        assert_eq!(listed_confidence[ids[0].as_str()], 1.0);
        assert_eq!(listed_confidence[ids[1].as_str()], 0.0);
        assert_eq!(listed_confidence[ids[2].as_str()], 0.0);

        for (idx, expected) in [(0, 1.0), (1, 0.0), (2, 0.0)] {
            let opened = store.open(&ids[idx], 100).unwrap();
            assert_eq!(opened.confidence, Some(expected));
            assert!(matches!(opened.source, ConfidenceSource::KnowledgeRecall(c) if c == expected));
        }
    }

    #[test]
    fn knowledge_list_does_not_save_or_change_access_metadata() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha beta", None, Some(1.0)).unwrap();
        store
            .learn_from_interaction("marker question", "marker answer", Some(0.9), None)
            .unwrap();

        let json_path = store_dir.join("knowledge.json");
        let before_json = fs::read(&json_path).unwrap();
        let before_entries = store.export_entries();

        let listed = store.list("marker", 10);
        assert_eq!(listed_records(&listed).len(), 1);

        assert_eq!(fs::read(&json_path).unwrap(), before_json);
        let after_entries = store.export_entries();
        assert_eq!(before_entries.len(), after_entries.len());
        for (before, after) in before_entries.iter().zip(&after_entries) {
            assert_eq!(before.id, after.id);
            assert_eq!(before.access_count, after.access_count);
            assert_eq!(before.last_accessed, after.last_accessed);
        }
    }

    #[test]
    fn knowledge_list_omits_entry_text_and_interaction_question() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_from_interaction(
                "SECRET-QUESTION-MARKER",
                "public answer body",
                Some(0.9),
                None,
            )
            .unwrap();
        store
            .learn_direct("DIRECT-BODY-MARKER", None, Some(1.0))
            .unwrap();

        let listed = store.list("marker", 10);
        let records = listed_records(&listed);
        assert_eq!(records.len(), 2);
        let mut sources: Vec<String> = Vec::new();
        for record in records {
            let Value::Record(fields) = &record.value else {
                panic!("expected a record, got {:?}", record.value);
            };
            let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                vec!["confidence", "created_at", "id", "source", "tokens"]
            );
            let rendered = format!("{}", record.value);
            assert!(!rendered.contains("SECRET-QUESTION-MARKER"), "{rendered}");
            assert!(!rendered.contains("public answer body"), "{rendered}");
            assert!(!rendered.contains("DIRECT-BODY-MARKER"), "{rendered}");
            sources.push(record_text(record, "source").to_string());
        }
        sources.sort();
        assert_eq!(sources, vec!["direct", "interaction"]);
    }

    #[test]
    fn knowledge_list_source_labels_cover_document_and_transfer() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        let doc_path = tmp.path().join("doc.md");
        fs::write(&doc_path, "marker document body").unwrap();
        store
            .learn_from_document(doc_path.to_str().unwrap())
            .unwrap();
        let mut transferred = entry("marker transfer body");
        transferred.source = KnowledgeSource::AgentTransfer {
            source_agent: "parent".to_string(),
        };
        store.merge_imported(vec![transferred]).unwrap();

        let listed = store.list("marker", 10);
        let mut sources: Vec<String> = listed_records(&listed)
            .iter()
            .map(|record| record_text(record, "source").to_string())
            .collect();
        sources.sort();
        assert_eq!(sources, vec!["document", "transfer"]);
    }

    #[test]
    fn knowledge_list_and_open_filter_by_scope() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store_a =
            KnowledgeStore::new_scoped(&root, Some("pkg-a"), Some(100), None).unwrap();
        store_a
            .learn_direct("scope marker a", None, Some(1.0))
            .unwrap();
        let id_a = store_a.export_entries()[0].id.clone();

        let mut store_b =
            KnowledgeStore::new_scoped(&root, Some("pkg-b"), Some(100), None).unwrap();
        store_b
            .learn_direct("scope marker b", None, Some(1.0))
            .unwrap();
        let id_b = store_b.export_entries()[0].id.clone();

        let list_a = store_a.list("marker", 10);
        let ids_a: Vec<&str> = listed_records(&list_a)
            .iter()
            .map(|record| record_text(record, "id"))
            .collect();
        assert_eq!(ids_a, vec![id_a.as_str()]);

        let list_b = store_b.list("marker", 10);
        let ids_b: Vec<&str> = listed_records(&list_b)
            .iter()
            .map(|record| record_text(record, "id"))
            .collect();
        assert_eq!(ids_b, vec![id_b.as_str()]);
        assert!(!ids_b.contains(&id_a.as_str()));

        let opened_a = store_a.open(&id_a, 100).unwrap();
        assert_eq!(format!("{}", opened_a.value), "scope marker a");
        let err = store_b
            .open(&id_a, 100)
            .expect_err("another scope's id must be unknown");
        match err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("unknown"), "{message}");
                assert!(message.contains(&id_a), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
    }

    #[test]
    fn knowledge_open_returns_text_with_stored_confidence_and_updates_access() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_from_interaction("question", "answer body", Some(0.9), None)
            .unwrap();
        let id = store.export_entries()[0].id.clone();
        let before_last = store.export_entries()[0].last_accessed;

        let opened = store.open(&id, 100).unwrap();
        assert_eq!(format!("{}", opened.value), "Q: question\nA: answer body");
        assert!(opened
            .confidence
            .map(|c| (c - 0.9).abs() < 1e-6)
            .unwrap_or(false));
        assert!(matches!(
            opened.source,
            ConfidenceSource::KnowledgeRecall(c) if (c - 0.9).abs() < 1e-6
        ));

        let after = store.export_entries();
        assert_eq!(after[0].access_count, 1);
        assert!(after[0].last_accessed >= before_last);

        let reloaded = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(reloaded.export_entries()[0].access_count, 1);
    }

    #[test]
    fn knowledge_open_rejects_entries_over_max_tokens_naming_both_sizes() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        let content = "abcdefgh ".repeat(10);
        let tokens = estimate_tokens(&content);
        store.learn_direct(&content, None, Some(1.0)).unwrap();
        let id = store.export_entries()[0].id.clone();

        let exact = store.open(&id, tokens).unwrap();
        assert_eq!(format!("{}", exact.value), content);

        let err = store
            .open(&id, tokens - 1)
            .expect_err("entry over max_tokens must fail");
        match err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains(&tokens.to_string()), "{message}");
                assert!(message.contains(&(tokens - 1).to_string()), "{message}");
                assert!(message.contains("max_tokens"), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
        assert!(
            store.open(&id, 0).is_err(),
            "non-empty entry must not fit max_tokens 0"
        );
    }

    #[test]
    fn knowledge_open_unknown_id_errors() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        let err = store
            .open("missing-id", 100)
            .expect_err("unknown id must fail");
        match err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("unknown"), "{message}");
                assert!(message.contains("missing-id"), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
    }

    #[test]
    fn knowledge_second_store_object_same_file_sees_same_ids() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut first = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        first
            .learn_direct("shared marker fact", None, Some(1.0))
            .unwrap();
        let id = first.export_entries()[0].id.clone();

        let mut second = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        let listed = second.list("marker", 10);
        let ids: Vec<&str> = listed_records(&listed)
            .iter()
            .map(|record| record_text(record, "id"))
            .collect();
        assert_eq!(ids, vec![id.as_str()]);
        let opened = second.open(&id, 100).unwrap();
        assert_eq!(format!("{}", opened.value), "shared marker fact");
    }

    fn entry(content: &str) -> KnowledgeEntry {
        KnowledgeEntry {
            id: Uuid::new_v4().to_string(),
            content: content.to_string(),
            source: KnowledgeSource::Direct,
            confidence: Some(1.0),
            category: None,
            superseded_by: None,
            project_id: None,
            created_at: Utc::now(),
            last_accessed: Utc::now(),
            access_count: 0,
            success_associations: 0,
        }
    }

    fn dir_entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn knowledge_learn_into_unwritable_path_returns_error_naming_path() {
        let tmp = TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let store_path = blocker.join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        let err = store
            .learn_direct("lesson", None, Some(1.0))
            .expect_err("learn into an unwritable path must fail");

        match &err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, &store_path, "Storage key must be the store path");
                assert!(
                    message.contains(&store_path),
                    "message must name the store path '{}', got: {message}",
                    store_path
                );
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(
            store.entry_count(),
            0,
            "a failed write must not leave the entry in memory"
        );
    }

    #[test]
    fn knowledge_failed_learn_retry_persists_once_writable() {
        let tmp = TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let store_path = blocker.join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        assert!(store.learn_direct("retry lesson", None, Some(1.0)).is_err());
        assert_eq!(store.entry_count(), 0);

        fs::remove_file(&blocker).unwrap();
        store
            .learn_direct("retry lesson", None, Some(1.0))
            .expect("retry should persist once the path is writable");
        assert_eq!(store.entry_count(), 1);

        let mut reloaded = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(reloaded.entry_count(), 1);
        assert!(format!("{}", reloaded.recall("retry lesson", 1000).value).contains("retry lesson"));
    }

    #[test]
    fn knowledge_recall_survives_unwritable_store_path() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("recall fact", None, Some(1.0)).unwrap();

        // Make the store path unwritable after the entries were loaded.
        fs::remove_dir_all(&store_path).unwrap();
        fs::write(&store_path, "not a directory").unwrap();

        let first = store.recall("recall fact", 1000);
        assert!(format!("{}", first.value).contains("recall fact"));
        assert!(store.save_warning_emitted);

        // A second failed save must not print a second warning.
        let second = store.recall("recall fact", 1000);
        assert!(format!("{}", second.value).contains("recall fact"));
    }

    #[test]
    fn knowledge_merge_into_unwritable_path_errors() {
        let tmp = TempDir::new().unwrap();
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let store_path = blocker.join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        let err = store
            .merge_imported(vec![entry("imported lesson")])
            .expect_err("merge into an unwritable path must fail");

        match &err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, &store_path);
                assert!(message.contains(&store_path), "got: {message}");
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(store.entry_count(), 0);
    }

    #[test]
    fn knowledge_readonly_target_keeps_file_intact_and_removes_temp() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("earlier fact", None, Some(1.0)).unwrap();

        let json_path = store_dir.join("knowledge.json");
        let before = fs::read(&json_path).unwrap();
        let original_permissions = fs::metadata(&json_path).unwrap().permissions();
        let mut readonly_permissions = fs::metadata(&json_path).unwrap().permissions();
        readonly_permissions.set_readonly(true);
        fs::set_permissions(&json_path, readonly_permissions).unwrap();

        let err = store
            .learn_direct("new fact", None, Some(1.0))
            .expect_err("a read-only target must reject the write");
        let after = fs::read(&json_path).unwrap();
        let names = dir_entries(&store_dir);

        fs::set_permissions(&json_path, original_permissions).unwrap();

        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == &store_path),
            "expected Storage error for the store path, got: {err:?}"
        );
        assert_eq!(
            after, before,
            "a failed write must leave the existing file byte-for-byte intact"
        );
        assert_eq!(
            names,
            vec!["knowledge.json"],
            "temporary file must be removed after failure"
        );
        assert_eq!(store.entry_count(), 1);
        assert_eq!(store.export_entries()[0].content, "earlier fact");
    }

    #[test]
    fn knowledge_rename_failure_errors_and_removes_temp() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        fs::create_dir_all(store_dir.join("knowledge.json")).unwrap();

        let err = store
            .learn_direct("lesson", None, Some(1.0))
            .expect_err("rename over a directory must fail");

        assert!(
            matches!(
                &err,
                RuntimeError::Storage { key, message }
                    if key == &store_path && message.contains("knowledge.json")
            ),
            "expected Storage error naming the target, got: {err:?}"
        );
        assert_eq!(
            dir_entries(&store_dir),
            vec!["knowledge.json"],
            "temporary file must be removed after rename failure"
        );
        assert_eq!(store.entry_count(), 0);
    }

    #[test]
    fn knowledge_failed_save_at_capacity_preserves_entries_order_and_recall() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(2), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        store.learn_direct("beta fact", None, Some(1.0)).unwrap();

        let before_entries: Vec<String> = store
            .export_entries()
            .into_iter()
            .map(|e| e.content)
            .collect();
        let before_recall = format!("{}", store.recall("fact", 1000).value);

        let json_path = store_dir.join("knowledge.json");
        let original_permissions = fs::metadata(&json_path).unwrap().permissions();
        let mut readonly_permissions = fs::metadata(&json_path).unwrap().permissions();
        readonly_permissions.set_readonly(true);
        fs::set_permissions(&json_path, readonly_permissions).unwrap();

        let err = store
            .learn_direct("gamma fact", None, Some(1.0))
            .expect_err("write at capacity must fail when the target is read-only");
        assert!(
            matches!(&err, RuntimeError::Storage { .. }),
            "expected Storage error, got: {err:?}"
        );

        let after_entries: Vec<String> = store
            .export_entries()
            .into_iter()
            .map(|e| e.content)
            .collect();
        assert_eq!(after_entries, before_entries);
        assert_eq!(store.entry_count(), 2);
        let after_recall = format!("{}", store.recall("fact", 1000).value);

        fs::set_permissions(&json_path, original_permissions).unwrap();

        assert_eq!(after_recall, before_recall);
        store
            .learn_direct("gamma fact", None, Some(1.0))
            .expect("retry at capacity should succeed once writable");
        assert_eq!(store.entry_count(), 2);
        assert!(store
            .export_entries()
            .iter()
            .any(|e| e.content == "gamma fact"));
        let reloaded = KnowledgeStore::new(&store_path, Some(2), None).unwrap();
        assert!(reloaded
            .export_entries()
            .iter()
            .any(|e| e.content == "gamma fact"));
    }

    #[test]
    fn learning_a_text_of_another_project_stores_an_own_entry() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new_scoped(&root, Some("repo-a"), Some(100), None).unwrap();
        let mut foreign = entry("shared marker fact");
        foreign.project_id = Some("repo-b".to_string());
        foreign.confidence = Some(0.4);
        store.merge_imported(vec![foreign]).unwrap();

        store
            .learn_direct("shared marker fact", None, Some(0.9))
            .unwrap();

        let stored: Vec<_> = store
            .export_entries()
            .into_iter()
            .map(|e| (e.project_id.unwrap(), e.confidence))
            .collect();
        assert_eq!(
            stored,
            [
                ("repo-b".to_string(), Some(0.4)),
                ("repo-a".to_string(), Some(0.9))
            ]
        );
    }

    #[test]
    fn failed_confidence_upgrade_restores_stored_confidence() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("fact", None, Some(0.3)).unwrap();

        let json_path = store_dir.join("knowledge.json");
        let original_permissions = fs::metadata(&json_path).unwrap().permissions();
        let mut readonly_permissions = fs::metadata(&json_path).unwrap().permissions();
        readonly_permissions.set_readonly(true);
        fs::set_permissions(&json_path, readonly_permissions).unwrap();

        assert!(store.learn_direct("fact", None, Some(1.0)).is_err());
        assert_eq!(store.export_entries()[0].confidence, Some(0.3));
        assert!(store.merge_imported(vec![entry("fact")]).is_err());
        assert_eq!(store.export_entries()[0].confidence, Some(0.3));

        fs::set_permissions(&json_path, original_permissions).unwrap();
        store.learn_direct("fact", None, Some(1.0)).unwrap();
        assert_eq!(store.export_entries()[0].confidence, Some(1.0));
    }

    #[cfg(unix)]
    #[test]
    fn knowledge_symlinked_file_stays_symlink_and_updates_target() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let real_path = tmp.path().join("real.json");
        let link_path = store_dir.join("knowledge.json");
        fs::write(&real_path, "[]").unwrap();
        symlink(&real_path, &link_path).unwrap();

        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, None, None).unwrap();
        store
            .learn_direct("symlink lesson", None, Some(1.0))
            .unwrap();

        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link_path).unwrap(), real_path);
        let reloaded = KnowledgeStore::new(&store_path, None, None).unwrap();
        assert_eq!(reloaded.entry_count(), 1);
        assert_eq!(reloaded.export_entries()[0].content, "symlink lesson");
        assert_eq!(
            dir_entries(tmp.path()),
            vec!["ks".to_string(), "real.json".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn knowledge_existing_file_permissions_are_preserved() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("first fact", None, Some(1.0)).unwrap();

        let json_path = store_dir.join("knowledge.json");
        fs::set_permissions(&json_path, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::metadata(&json_path).unwrap().permissions().mode() & 0o777;

        store.learn_direct("second fact", None, Some(1.0)).unwrap();

        let after = fs::metadata(&json_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            after, before,
            "existing target permissions must be preserved"
        );
        assert_eq!(
            KnowledgeStore::new(&store_path, None, None)
                .unwrap()
                .entry_count(),
            2
        );
    }

    fn assert_storage_error_naming_path(err: RuntimeError, store_path: &str, json_path: &Path) {
        match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, store_path, "Storage key must be the store path");
                let json_path = json_path.to_string_lossy();
                assert!(
                    message.contains(&*json_path),
                    "message must name the file path '{}', got: {message}",
                    json_path
                );
                assert!(
                    message.contains("failed to read") || message.contains("failed to parse"),
                    "message must name the cause, got: {message}"
                );
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
    }

    #[test]
    fn knowledge_truncated_file_errors_and_is_left_untouched() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let json_path = store_dir.join("knowledge.json");
        let damaged = b"[{\"id\":\"partial\"";
        fs::write(&json_path, damaged).unwrap();
        let store_path = store_dir.to_string_lossy().to_string();

        let err = KnowledgeStore::new(&store_path, Some(100), None)
            .expect_err("truncated JSON must not load as an empty store");

        assert_storage_error_naming_path(err, &store_path, &json_path);
        assert_eq!(fs::read(&json_path).unwrap(), damaged);
        assert_eq!(dir_entries(&store_dir), vec!["knowledge.json"]);
    }

    #[test]
    fn knowledge_zero_byte_file_errors_and_is_left_untouched() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let json_path = store_dir.join("knowledge.json");
        fs::write(&json_path, b"").unwrap();
        let store_path = store_dir.to_string_lossy().to_string();

        let err = KnowledgeStore::new(&store_path, Some(100), None)
            .expect_err("a zero-byte file is damaged, not an empty store");

        assert_storage_error_naming_path(err, &store_path, &json_path);
        assert_eq!(fs::read(&json_path).unwrap(), b"");
        assert_eq!(dir_entries(&store_dir), vec!["knowledge.json"]);
    }

    #[test]
    fn knowledge_directory_at_file_path_errors_and_is_left_untouched() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let json_path = store_dir.join("knowledge.json");
        fs::create_dir_all(&json_path).unwrap();
        let store_path = store_dir.to_string_lossy().to_string();

        let err = KnowledgeStore::new(&store_path, Some(100), None)
            .expect_err("a directory in place of the store file must fail");

        assert_storage_error_naming_path(err, &store_path, &json_path);
        assert!(json_path.is_dir(), "the damaged path must be left in place");
        assert_eq!(dir_entries(&store_dir), vec!["knowledge.json"]);
    }

    #[test]
    fn knowledge_missing_file_is_still_an_empty_store() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("missing").to_string_lossy().to_string();

        let store = KnowledgeStore::new(&store_path, Some(100), None)
            .expect("a missing file is an empty store");

        assert_eq!(store.entry_count(), 0);
        assert!(!tmp.path().join("missing").join("knowledge.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn knowledge_dangling_symlink_errors_and_is_left_untouched() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let json_path = store_dir.join("knowledge.json");
        let missing_target = tmp.path().join("missing-target.json");
        symlink(&missing_target, &json_path).unwrap();
        let store_path = store_dir.to_string_lossy().to_string();

        let err = KnowledgeStore::new(&store_path, Some(100), None)
            .expect_err("a dangling symlink must not load as an empty store");

        assert_storage_error_naming_path(err, &store_path, &json_path);
        assert!(fs::symlink_metadata(&json_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&json_path).unwrap(), missing_target);
        assert!(!missing_target.exists());
    }

    #[test]
    fn shared_open_concurrent_threads_share_one_instance_and_persist_all_entries() {
        use std::sync::Barrier;
        use std::thread;

        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        const THREADS: usize = 16;
        let barrier = Arc::new(Barrier::new(THREADS));
        let mut handles = Vec::new();
        for i in 0..THREADS {
            let barrier = barrier.clone();
            let store_path = store_path.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                let shared = KnowledgeStore::open_shared(&store_path, None, None, None).unwrap();
                shared
                    .lock()
                    .unwrap()
                    .learn_direct(&format!("concurrent fact {i}"), None, Some(1.0))
                    .unwrap();
                shared
            }));
        }

        let stores: Vec<SharedKnowledgeStore> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        for store in &stores[1..] {
            assert!(
                Arc::ptr_eq(&stores[0], store),
                "every concurrent open must return the same instance"
            );
        }
        drop(stores);

        let reloaded = KnowledgeStore::new(&store_path, None, None).unwrap();
        for i in 0..THREADS {
            let expected = format!("concurrent fact {i}");
            assert!(
                reloaded
                    .export_entries()
                    .iter()
                    .any(|entry| entry.content == expected),
                "missing persisted entry '{expected}'"
            );
        }
        assert_eq!(reloaded.entry_count(), THREADS);
    }

    #[test]
    fn shared_open_path_spellings_share_one_instance() {
        let cwd = std::env::current_dir().unwrap();
        let tmp = TempDir::new_in(&cwd).unwrap();
        let base = tmp.path().strip_prefix(&cwd).unwrap();
        fs::create_dir_all(tmp.path().join("a")).unwrap();

        let relative_ks = base.join("ks").to_string_lossy().to_string();
        let spellings = [
            relative_ks.clone(),
            format!("./{relative_ks}/"),
            base.join("a/../ks").to_string_lossy().to_string(),
            tmp.path().join("ks").to_string_lossy().to_string(),
        ];
        let first = KnowledgeStore::open_shared(&spellings[0], None, None, None).unwrap();
        first
            .lock()
            .unwrap()
            .learn_direct("spelled fact", None, Some(1.0))
            .unwrap();
        for spelling in &spellings[1..] {
            let other = KnowledgeStore::open_shared(spelling, None, None, None).unwrap();
            assert!(
                Arc::ptr_eq(&first, &other),
                "path spelling '{spelling}' must resolve to the same instance"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_symlinked_parent_shares_real_store_instance() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();

        let real_store = real.join("ks");
        let link_store = link.join("ks");
        let first =
            KnowledgeStore::open_shared(real_store.to_str().unwrap(), None, None, None).unwrap();
        let second =
            KnowledgeStore::open_shared(link_store.to_str().unwrap(), None, None, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        first
            .lock()
            .unwrap()
            .learn_direct("via symlinked parent", None, Some(1.0))
            .unwrap();
        assert!(fs::read_to_string(real_store.join("knowledge.json"))
            .unwrap()
            .contains("via symlinked parent"));
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_symlinked_knowledge_json_shares_target_and_preserves_link() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("target");
        let link_dir = tmp.path().join("ks");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();
        let target_json = target_dir.join("knowledge.json");
        fs::write(&target_json, "[]").unwrap();
        let link_json = link_dir.join("knowledge.json");
        symlink(&target_json, &link_json).unwrap();

        let via_link =
            KnowledgeStore::open_shared(link_dir.to_str().unwrap(), None, None, None).unwrap();
        let via_target =
            KnowledgeStore::open_shared(target_dir.to_str().unwrap(), None, None, None).unwrap();
        assert!(Arc::ptr_eq(&via_link, &via_target));

        via_link
            .lock()
            .unwrap()
            .learn_direct("updated through symlink", None, Some(1.0))
            .unwrap();
        assert!(fs::symlink_metadata(&link_json)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link_json).unwrap(), target_json);
        assert!(fs::read_to_string(&target_json)
            .unwrap()
            .contains("updated through symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_link_before_dotdot_follows_link_like_os() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("real/sub")).unwrap();
        let link = tmp.path().join("link");
        symlink(tmp.path().join("real/sub"), &link).unwrap();

        let lexical_path = tmp.path().join("ks");
        let linked_path = tmp.path().join("real/ks");
        let lexical =
            KnowledgeStore::open_shared(lexical_path.to_str().unwrap(), None, None, None).unwrap();
        lexical
            .lock()
            .unwrap()
            .learn_direct("lexical store", None, Some(1.0))
            .unwrap();
        let linked =
            KnowledgeStore::open_shared(linked_path.to_str().unwrap(), None, None, None).unwrap();
        linked
            .lock()
            .unwrap()
            .learn_direct("linked store", None, Some(1.0))
            .unwrap();

        let through_link = KnowledgeStore::open_shared(
            tmp.path().join("link/../ks").to_str().unwrap(),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(
            Arc::ptr_eq(&linked, &through_link),
            "link/../ks must follow the symlink before applying .."
        );
        let entries = through_link.lock().unwrap().export_entries();
        assert!(entries.iter().any(|entry| entry.content == "linked store"));
        assert!(!entries.iter().any(|entry| entry.content == "lexical store"));
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_missing_before_link_or_dangling_component() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let target = tmp.path().join("target");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&target).unwrap();
        symlink(&target, root.join("link")).unwrap();
        symlink(tmp.path().join("missing-target"), root.join("dangling")).unwrap();

        let alias_path = root.join("missing/../link/../ks");
        let real_path = tmp.path().join("ks");
        let alias_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            alias_path.to_string_lossy().replace('\\', "/")
        ));

        let via_alias =
            KnowledgeStore::open_shared(alias_path.to_str().unwrap(), None, None, None).unwrap();
        let direct =
            KnowledgeStore::open_shared(real_path.to_str().unwrap(), None, None, None).unwrap();
        assert!(Arc::ptr_eq(&via_alias, &direct));
        assert!(via_alias.lock().unwrap().is_same_store(&alias_decl));

        let dangling_path = root.join("missing/../dangling");
        let err = KnowledgeStore::open_shared(dangling_path.to_str().unwrap(), None, None, None)
            .expect_err("a dangling directory link after missing/.. must error");
        assert!(
            matches!(&err, RuntimeError::Storage { message, .. }
                if message.contains("dangling directory symlink")),
            "expected dangling directory symlink Storage error, got: {err:?}"
        );
        assert!(!root.join("missing").exists());
    }

    #[test]
    fn shared_open_missing_parent_before_dotdot_reads_existing_store() {
        let tmp = TempDir::new().unwrap();
        let ks = tmp.path().join("ks");
        {
            let mut store = KnowledgeStore::new(ks.to_str().unwrap(), Some(100), None).unwrap();
            store
                .learn_direct("existing fact", None, Some(1.0))
                .unwrap();
        }
        let json = ks.join("knowledge.json");
        let before = fs::read(&json).unwrap();

        let missing_parent = tmp.path().join("missing/../ks");
        let shared =
            KnowledgeStore::open_shared(missing_parent.to_str().unwrap(), None, Some(100), None)
                .unwrap();
        assert_eq!(
            fs::read(&json).unwrap(),
            before,
            "opening must not rewrite the existing file"
        );
        assert_eq!(shared.lock().unwrap().entry_count(), 1);
        assert!(!tmp.path().join("missing").exists());

        shared
            .lock()
            .unwrap()
            .learn_direct("new fact", None, Some(1.0))
            .unwrap();
        assert!(!tmp.path().join("missing").exists());
        drop(shared);

        let reloaded = KnowledgeStore::new(ks.to_str().unwrap(), None, None).unwrap();
        assert_eq!(reloaded.entry_count(), 2);
        assert!(reloaded
            .export_entries()
            .iter()
            .any(|entry| entry.content == "existing fact"));
    }

    #[test]
    fn shared_open_new_path_keeps_key_after_first_save() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("not-yet/ks");
        let path = store_path.to_str().unwrap();
        let first = KnowledgeStore::open_shared(path, None, None, None).unwrap();
        assert!(
            store_path.is_dir(),
            "open_shared creates the parent directory"
        );
        assert!(!store_path.join("knowledge.json").exists());
        first
            .lock()
            .unwrap()
            .learn_direct("first fact", None, Some(1.0))
            .unwrap();
        assert!(store_path.join("knowledge.json").exists());

        let second = KnowledgeStore::open_shared(path, None, None, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.lock().unwrap().entry_count(), 1);
        drop(first);
        drop(second);

        let third = KnowledgeStore::open_shared(path, None, None, None).unwrap();
        assert_eq!(third.lock().unwrap().entry_count(), 1);
    }

    #[test]
    fn shared_open_different_paths_and_project_ids_are_different_instances() {
        let tmp = TempDir::new().unwrap();
        let path_a = tmp.path().join("a");
        let path_b = tmp.path().join("b");
        let first =
            KnowledgeStore::open_shared(path_a.to_str().unwrap(), None, None, None).unwrap();
        let second =
            KnowledgeStore::open_shared(path_b.to_str().unwrap(), None, None, None).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));

        let root = tmp.path().join("root");
        let scoped_a =
            KnowledgeStore::open_shared(root.to_str().unwrap(), Some("repo-a"), None, None)
                .unwrap();
        let scoped_b =
            KnowledgeStore::open_shared(root.to_str().unwrap(), Some("repo-b"), None, None)
                .unwrap();
        assert!(!Arc::ptr_eq(&scoped_a, &scoped_b));
        assert_eq!(
            scoped_a.lock().unwrap().project_id.as_deref(),
            Some("repo-a")
        );
        assert_eq!(
            scoped_b.lock().unwrap().project_id.as_deref(),
            Some("repo-b")
        );
    }

    #[test]
    fn shared_open_project_id_alias_conflicts_in_both_orders() {
        let tmp = TempDir::new().unwrap();

        let first_root = tmp.path().join("first");
        let unscoped_path = first_root.join("proj");
        let unscoped =
            KnowledgeStore::open_shared(unscoped_path.to_str().unwrap(), None, None, None).unwrap();
        let err =
            KnowledgeStore::open_shared(first_root.to_str().unwrap(), Some("proj"), None, None)
                .unwrap_err();
        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == first_root.to_str().unwrap()),
            "expected Storage error for declared root, got: {err:?}"
        );
        unscoped
            .lock()
            .unwrap()
            .learn_direct("unscoped", None, Some(1.0))
            .unwrap();
        assert!(first_root.join("proj/knowledge.json").exists());

        let second_root = tmp.path().join("second");
        let scoped =
            KnowledgeStore::open_shared(second_root.to_str().unwrap(), Some("proj"), None, None)
                .unwrap();
        let aliased_path = second_root.join("proj");
        let err = KnowledgeStore::open_shared(aliased_path.to_str().unwrap(), None, None, None)
            .unwrap_err();
        assert!(
            matches!(&err, RuntimeError::Storage { key, .. } if key == aliased_path.to_str().unwrap()),
            "expected Storage error for declared alias, got: {err:?}"
        );
        scoped
            .lock()
            .unwrap()
            .learn_direct("scoped", None, Some(1.0))
            .unwrap();
        assert!(second_root.join("proj/knowledge.json").exists());
    }

    #[test]
    fn shared_open_limits_omitted_and_explicit_defaults_are_equal() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("ks");
        let first = KnowledgeStore::open_shared(path.to_str().unwrap(), None, None, None).unwrap();
        let second = KnowledgeStore::open_shared(
            path.to_str().unwrap(),
            None,
            Some(DEFAULT_MAX_ENTRIES),
            None,
        )
        .unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        let other = tmp.path().join("other");
        let third =
            KnowledgeStore::open_shared(other.to_str().unwrap(), None, Some(5), Some(7)).unwrap();
        let fourth =
            KnowledgeStore::open_shared(other.to_str().unwrap(), None, Some(5), Some(7)).unwrap();
        assert!(Arc::ptr_eq(&third, &fourth));
    }

    #[test]
    fn shared_open_limit_mismatch_errors_both_orders_names_values_and_evicts_nothing() {
        let tmp = TempDir::new().unwrap();

        let max_first = tmp.path().join("max-first");
        let generous =
            KnowledgeStore::open_shared(max_first.to_str().unwrap(), None, Some(10), None).unwrap();
        for i in 0..3 {
            generous
                .lock()
                .unwrap()
                .learn_direct(&format!("fact {i}"), None, Some(1.0))
                .unwrap();
        }
        let err = KnowledgeStore::open_shared(max_first.to_str().unwrap(), None, Some(2), None)
            .unwrap_err();
        let message = match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, max_first.to_string_lossy());
                message
            }
            other => panic!("expected Storage error, got: {other:?}"),
        };
        assert!(message.contains("max_entries=10"), "got: {message}");
        assert!(message.contains("(requested 2)"), "got: {message}");
        assert_eq!(generous.lock().unwrap().entry_count(), 3);
        let same_limits =
            KnowledgeStore::open_shared(max_first.to_str().unwrap(), None, Some(10), None).unwrap();
        assert!(Arc::ptr_eq(&generous, &same_limits));

        let max_second = tmp.path().join("max-second");
        let tight =
            KnowledgeStore::open_shared(max_second.to_str().unwrap(), None, Some(2), None).unwrap();
        tight
            .lock()
            .unwrap()
            .learn_direct("only fact", None, Some(1.0))
            .unwrap();
        let err = KnowledgeStore::open_shared(max_second.to_str().unwrap(), None, Some(10), None)
            .unwrap_err();
        let message = match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, max_second.to_string_lossy());
                message
            }
            other => panic!("expected Storage error, got: {other:?}"),
        };
        assert!(message.contains("max_entries=2"), "got: {message}");
        assert!(message.contains("(requested 10)"), "got: {message}");
        assert_eq!(tight.lock().unwrap().entry_count(), 1);

        let mut old_entry = entry("old fact");
        old_entry.created_at = Utc::now() - chrono::Duration::days(10);
        old_entry.last_accessed = old_entry.created_at;

        let retention_first = tmp.path().join("retention-first");
        let no_expiry =
            KnowledgeStore::open_shared(retention_first.to_str().unwrap(), None, None, None)
                .unwrap();
        no_expiry
            .lock()
            .unwrap()
            .merge_imported(vec![old_entry.clone()])
            .unwrap();
        let err =
            KnowledgeStore::open_shared(retention_first.to_str().unwrap(), None, None, Some(1))
                .unwrap_err();
        let message = match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, retention_first.to_string_lossy());
                message
            }
            other => panic!("expected Storage error, got: {other:?}"),
        };
        assert!(message.contains("retention_days=None"), "got: {message}");
        assert!(message.contains("(requested Some(1))"), "got: {message}");
        assert_eq!(no_expiry.lock().unwrap().entry_count(), 1);

        let retention_second = tmp.path().join("retention-second");
        let expiring =
            KnowledgeStore::open_shared(retention_second.to_str().unwrap(), None, None, Some(1))
                .unwrap();
        expiring
            .lock()
            .unwrap()
            .merge_imported(vec![old_entry])
            .unwrap();
        let err = KnowledgeStore::open_shared(retention_second.to_str().unwrap(), None, None, None)
            .unwrap_err();
        let message = match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, retention_second.to_string_lossy());
                message
            }
            other => panic!("expected Storage error, got: {other:?}"),
        };
        assert!(message.contains("retention_days=Some(1)"), "got: {message}");
        assert!(message.contains("(requested None)"), "got: {message}");
        assert_eq!(expiring.lock().unwrap().entry_count(), 1);
    }

    #[test]
    fn shared_open_damaged_file_errors_until_repaired_then_reloads_after_drop() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let json_path = store_dir.join("knowledge.json");
        let damaged = b"[{\"id\":\"partial\"";
        fs::write(&json_path, damaged).unwrap();
        let store_path = store_dir.to_str().unwrap();

        for _ in 0..2 {
            let err = KnowledgeStore::open_shared(store_path, None, None, None).unwrap_err();
            match err {
                RuntimeError::Storage { key, message } => {
                    assert_eq!(key, store_path);
                    assert!(message.contains(store_path), "got: {message}");
                    assert!(message.contains("knowledge.json"), "got: {message}");
                }
                other => panic!("expected Storage error, got: {other:?}"),
            }
        }
        assert_eq!(fs::read(&json_path).unwrap(), damaged);

        fs::write(&json_path, b"[]").unwrap();
        let first = KnowledgeStore::open_shared(store_path, None, None, None).unwrap();
        assert_eq!(first.lock().unwrap().entry_count(), 0);
        first
            .lock()
            .unwrap()
            .learn_direct("first fact", None, Some(1.0))
            .unwrap();
        drop(first);

        fs::write(&json_path, b"[]").unwrap();
        let second = KnowledgeStore::open_shared(store_path, None, None, None).unwrap();
        assert_eq!(
            second.lock().unwrap().entry_count(),
            0,
            "after the last holder drops, open must read the file again"
        );
    }

    #[test]
    fn shared_open_declared_and_is_same_store() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().replace('\\', "/");
        let base_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
  on ping
    say "ok"
"#
        ));
        let explicit_defaults = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
    max_entries: {DEFAULT_MAX_ENTRIES}
  on ping
    say "ok"
"#
        ));
        let hours_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
    retention: 48h
  on ping
    say "ok"
"#
        ));
        let days_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
    retention: 2d
  on ping
    say "ok"
"#
        ));
        let different_limit = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
    max_entries: 5
  on ping
    say "ok"
"#
        ));
        let different_project = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{store_path}"
    project_id: "repo-a"
  on ping
    say "ok"
"#
        ));
        let other_path = tmp
            .path()
            .join("other")
            .to_string_lossy()
            .replace('\\', "/");
        let other_file = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{other_path}"
  on ping
    say "ok"
"#
        ));

        let shared = KnowledgeStore::open_declared(&base_decl).unwrap();
        {
            let store = shared.lock().unwrap();
            assert!(store.is_same_store(&base_decl));
            assert!(store.is_same_store(&explicit_defaults));
            assert!(store.is_same_store(&hours_decl));
            assert!(store.is_same_store(&different_limit));
            assert!(!store.is_same_store(&different_project));
            assert!(!store.is_same_store(&other_file));
        }
        let same_defaults = KnowledgeStore::open_declared(&explicit_defaults).unwrap();
        assert!(Arc::ptr_eq(&shared, &same_defaults));
        drop(shared);
        drop(same_defaults);

        let hourly = KnowledgeStore::open_declared(&hours_decl).unwrap();
        let daily = KnowledgeStore::open_declared(&days_decl).unwrap();
        assert!(
            Arc::ptr_eq(&hourly, &daily),
            "48h retention must equal 2d after conversion to days"
        );
    }

    #[test]
    fn shared_is_same_store_compares_only_the_resolved_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let unscoped_path = root.join("proj");
        let unscoped_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            unscoped_path.to_string_lossy().replace('\\', "/")
        ));
        let scoped_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
    project_id: "proj"
  on ping
    say "ok"
"#,
            root.to_string_lossy().replace('\\', "/")
        ));
        let other_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            tmp.path()
                .join("other")
                .to_string_lossy()
                .replace('\\', "/")
        ));
        let missing_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            tmp.path()
                .join("missing/nested/ks")
                .to_string_lossy()
                .replace('\\', "/")
        ));

        let unscoped =
            KnowledgeStore::open_shared(unscoped_path.to_str().unwrap(), None, None, None).unwrap();
        {
            let store = unscoped.lock().unwrap();
            assert!(store.is_same_store(&unscoped_decl));
            assert!(store.is_same_store(&scoped_decl));
            assert!(!store.is_same_store(&other_decl));
            assert!(!store.is_same_store(&missing_decl));
        }
        assert!(
            !tmp.path().join("missing").exists(),
            "is_same_store must not create directories"
        );
        drop(unscoped);

        let scoped =
            KnowledgeStore::open_shared(root.to_str().unwrap(), Some("proj"), None, None).unwrap();
        {
            let store = scoped.lock().unwrap();
            assert!(store.is_same_store(&unscoped_decl));
            assert!(store.is_same_store(&scoped_decl));
            assert!(!store.is_same_store(&other_decl));
            assert!(!store.is_same_store(&missing_decl));
        }
        assert!(!tmp.path().join("missing").exists());
    }

    #[test]
    fn shared_open_case_only_store_spellings() {
        let tmp = TempDir::new().unwrap();
        let case_insensitive = volume_is_case_insensitive(tmp.path());
        let lower = tmp.path().join("knowledge");
        let upper = tmp.path().join("Knowledge");
        let lower_str = lower.to_string_lossy().to_string();
        let upper_str = upper.to_string_lossy().to_string();

        let first = KnowledgeStore::open_shared(&lower_str, None, None, None).unwrap();
        let second = KnowledgeStore::open_shared(&upper_str, None, None, None).unwrap();
        if case_insensitive {
            assert!(
                Arc::ptr_eq(&first, &second),
                "case-only store spellings must share one instance"
            );
            first
                .lock()
                .unwrap()
                .learn_direct("from lower", None, Some(1.0))
                .unwrap();
            second
                .lock()
                .unwrap()
                .learn_direct("from upper", None, Some(1.0))
                .unwrap();
            let reloaded = KnowledgeStore::new(&lower_str, None, None).unwrap();
            assert_eq!(reloaded.entry_count(), 2);
            assert!(reloaded
                .export_entries()
                .iter()
                .any(|entry| entry.content == "from lower"));
            assert!(reloaded
                .export_entries()
                .iter()
                .any(|entry| entry.content == "from upper"));
        } else {
            assert!(
                !Arc::ptr_eq(&first, &second),
                "case-sensitive volumes keep distinct stores"
            );
            first
                .lock()
                .unwrap()
                .learn_direct("from lower", None, Some(1.0))
                .unwrap();
            second
                .lock()
                .unwrap()
                .learn_direct("from upper", None, Some(1.0))
                .unwrap();
            let lower_store = KnowledgeStore::new(&lower_str, None, None).unwrap();
            let upper_store = KnowledgeStore::new(&upper_str, None, None).unwrap();
            assert_eq!(lower_store.entry_count(), 1);
            assert_eq!(lower_store.export_entries()[0].content, "from lower");
            assert_eq!(upper_store.entry_count(), 1);
            assert_eq!(upper_store.export_entries()[0].content, "from upper");
        }
    }

    #[test]
    fn shared_open_project_id_case_is_error_or_two_stores() {
        let tmp = TempDir::new().unwrap();
        let case_insensitive = volume_is_case_insensitive(tmp.path());
        let root = tmp.path().join("root");
        let root_str = root.to_string_lossy().to_string();

        let first = KnowledgeStore::open_shared(&root_str, Some("Proj"), None, None).unwrap();
        first
            .lock()
            .unwrap()
            .learn_direct("first entry", None, Some(1.0))
            .unwrap();
        let second = KnowledgeStore::open_shared(&root_str, Some("proj"), None, None);
        if case_insensitive {
            let err = second.expect_err(
                "case-insensitive volume must reject project_id case mismatch on one file",
            );
            assert!(
                matches!(&err, RuntimeError::Storage { key, message }
                    if key == &root_str && message.contains("project_id")),
                "expected project_id Storage error, got: {err:?}"
            );
            assert_eq!(first.lock().unwrap().entry_count(), 1);
        } else {
            let second = second.unwrap();
            assert!(!Arc::ptr_eq(&first, &second));
            second
                .lock()
                .unwrap()
                .learn_direct("second entry", None, Some(1.0))
                .unwrap();
            assert_eq!(first.lock().unwrap().entry_count(), 1);
            assert_eq!(second.lock().unwrap().entry_count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_dangling_directory_link_is_error_or_one_instance_after_target_appears() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let target_root = tmp.path().join("target");
        let link = tmp.path().join("link");
        symlink(&target_root, &link).unwrap();
        let via_link = link.join("ks");
        let first = KnowledgeStore::open_shared(via_link.to_str().unwrap(), None, None, None);

        fs::create_dir_all(target_root.join("ks")).unwrap();
        let via_target = target_root.join("ks");
        let second =
            KnowledgeStore::open_shared(via_target.to_str().unwrap(), None, None, None).unwrap();
        let via_link_after =
            KnowledgeStore::open_shared(via_link.to_str().unwrap(), None, None, None).unwrap();
        assert!(Arc::ptr_eq(&second, &via_link_after));

        match first {
            Ok(first) => {
                assert!(
                    Arc::ptr_eq(&first, &second),
                    "an opened dangling-link store must share the target instance"
                );
                first
                    .lock()
                    .unwrap()
                    .learn_direct("linked entry", None, Some(1.0))
                    .unwrap();
                assert!(second
                    .lock()
                    .unwrap()
                    .export_entries()
                    .iter()
                    .any(|entry| entry.content == "linked entry"));
            }
            Err(err) => {
                assert!(
                    matches!(&err, RuntimeError::Storage { .. }),
                    "expected Storage error, got: {err:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_in_unwritable_parent_is_empty_and_learn_errors() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let readonly = tmp.path().join("readonly");
        fs::create_dir_all(&readonly).unwrap();
        let original_permissions = fs::metadata(&readonly).unwrap().permissions();
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();

        let store_path = readonly.join("ks");
        let store_path_str = store_path.to_string_lossy().to_string();
        let shared = match KnowledgeStore::open_shared(&store_path_str, None, None, None) {
            Ok(store) => store,
            Err(err) => {
                fs::set_permissions(&readonly, original_permissions).unwrap();
                panic!("open in an unwritable parent must open empty, got: {err:?}");
            }
        };
        assert_eq!(shared.lock().unwrap().entry_count(), 0);

        let err = shared
            .lock()
            .unwrap()
            .learn_direct("blocked fact", None, Some(1.0))
            .expect_err("learn must report the write error");
        match &err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, &store_path_str);
                assert!(message.contains(&store_path_str), "got: {message}");
                assert!(
                    message.contains("failed to create knowledge store directory"),
                    "got: {message}"
                );
                assert!(
                    !message.contains("knowledge.json"),
                    "directory error must not name the file: {message}"
                );
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(shared.lock().unwrap().entry_count(), 0);
        drop(shared);
        fs::set_permissions(&readonly, original_permissions).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_symlinked_differently_named_file_keeps_target_name_and_link() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&store_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        let target = data_dir.join("store.json");
        let existing = vec![entry("existing fact")];
        fs::write(&target, serde_json::to_string_pretty(&existing).unwrap()).unwrap();
        let link = store_dir.join("knowledge.json");
        symlink(&target, &link).unwrap();

        let store_path = store_dir.to_str().unwrap();
        let first = KnowledgeStore::open_shared(store_path, None, None, None).unwrap();
        {
            let store = first.lock().unwrap();
            assert_eq!(store.entry_count(), 1);
            assert_eq!(store.export_entries()[0].content, "existing fact");
        }
        let second = KnowledgeStore::open_shared(store_path, None, None, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        second
            .lock()
            .unwrap()
            .learn_direct("learned fact", None, Some(1.0))
            .unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert!(!data_dir.join("knowledge.json").exists());
        let contents = fs::read_to_string(&target).unwrap();
        assert!(contents.contains("existing fact"));
        assert!(contents.contains("learned fact"));
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_damaged_symlink_target_errors_and_is_untouched() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&store_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        let target = data_dir.join("store.json");
        let damaged = b"[{\"id\":\"partial\"";
        fs::write(&target, damaged).unwrap();
        let link = store_dir.join("knowledge.json");
        symlink(&target, &link).unwrap();

        let store_path = store_dir.to_str().unwrap();
        let err = KnowledgeStore::open_shared(store_path, None, None, None)
            .expect_err("a damaged symlink target must not load");
        match err {
            RuntimeError::Storage { key, message } => {
                assert_eq!(key, store_path);
                assert!(message.contains(store_path), "got: {message}");
                assert!(message.contains("knowledge.json"), "got: {message}");
            }
            other => panic!("expected Storage error, got: {other:?}"),
        }
        assert_eq!(fs::read(&target).unwrap(), damaged);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!data_dir.join("knowledge.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn shared_is_same_store_resolves_dotdot_before_existing_link() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let target = tmp.path().join("target");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&target).unwrap();
        let link = root.join("link");
        symlink(&target, &link).unwrap();
        let alias_path = root.join("missing/../link");
        let alias_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            alias_path.to_string_lossy().replace('\\', "/")
        ));

        let via_alias =
            KnowledgeStore::open_shared(alias_path.to_str().unwrap(), None, None, None).unwrap();
        assert!(via_alias.lock().unwrap().is_same_store(&alias_decl));
        let direct = KnowledgeStore::open_shared(link.to_str().unwrap(), None, None, None).unwrap();
        assert!(Arc::ptr_eq(&via_alias, &direct));
        assert!(!root.join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn shared_open_dangling_link_before_dotdot_errors_and_is_not_same_store() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let ks = root.join("ks");
        let direct = KnowledgeStore::open_shared(ks.to_str().unwrap(), None, None, None).unwrap();
        let link = root.join("link");
        symlink(tmp.path().join("missing-target"), &link).unwrap();
        let alias_path = root.join("link/../ks");
        let alias_decl = parsed_knowledge_decl(&format!(
            r#"
agent keeper
  knowledge store: "{}"
  on ping
    say "ok"
"#,
            alias_path.to_string_lossy().replace('\\', "/")
        ));

        assert!(!direct.lock().unwrap().is_same_store(&alias_decl));
        let err = KnowledgeStore::open_shared(alias_path.to_str().unwrap(), None, None, None)
            .expect_err("a dangling directory link before .. must not resolve to root/ks");
        assert!(
            matches!(&err, RuntimeError::Storage { .. }),
            "expected Storage error, got: {err:?}"
        );
    }

    // ── supersede (#604) ───────────────────────────────────

    #[test]
    fn knowledge_supersede_replaces_text_and_ranks_like_a_fresh_store() {
        let tmp = TempDir::new().unwrap();
        let path_a = tmp.path().join("a").to_string_lossy().to_string();
        let path_b = tmp.path().join("b").to_string_lossy().to_string();
        let mut a = KnowledgeStore::new(&path_a, Some(100), None).unwrap();
        let mut b = KnowledgeStore::new(&path_b, Some(100), None).unwrap();

        a.learn_direct("OLDONLY alpha beta", None, Some(1.0))
            .unwrap();
        for content in ["alpha gamma", "alpha delta"] {
            a.learn_direct(content, None, Some(1.0)).unwrap();
            b.learn_direct(content, None, Some(1.0)).unwrap();
        }
        let old_id = a
            .export_entries()
            .into_iter()
            .find(|e| e.content.contains("OLDONLY"))
            .unwrap()
            .id;
        let replacement = "alpha beta NEWONLY";
        let new_id = a.supersede(&old_id, replacement, Some(1.0)).unwrap();
        b.learn_direct(replacement, None, Some(1.0)).unwrap();

        assert_eq!(a.entry_count(), 3);
        assert_eq!(a.entry_count(), b.entry_count());

        let recall_a = a.recall("alpha", 1000);
        let recall_b = b.recall("alpha", 1000);
        assert_eq!(format!("{}", recall_a.value), format!("{}", recall_b.value));
        assert_eq!(recall_a.confidence, recall_b.confidence);
        assert_eq!(a.recall("OLDONLY", 1000).confidence, Some(0.0));
        assert!(
            matches!(a.recall("NEWONLY", 1000).confidence, Some(c) if c > 0.0),
            "new text must be recallable"
        );

        let list_a = a.list("alpha", 10);
        let list_b = b.list("alpha", 10);
        assert_eq!(list_a.confidence, list_b.confidence);
        let content_of = |store: &KnowledgeStore| -> HashMap<String, String> {
            store
                .export_entries()
                .into_iter()
                .map(|e| (e.id, e.content))
                .collect()
        };
        let contents_a = content_of(&a);
        let contents_b = content_of(&b);
        let ordered_a: Vec<&str> = listed_records(&list_a)
            .iter()
            .map(|r| contents_a.get(record_text(r, "id")).unwrap().as_str())
            .collect();
        let ordered_b: Vec<&str> = listed_records(&list_b)
            .iter()
            .map(|r| contents_b.get(record_text(r, "id")).unwrap().as_str())
            .collect();
        assert_eq!(ordered_a, ordered_b);
        assert!(listed_records(&a.list("OLDONLY", 5)).is_empty());
        let listed_new = a.list("NEWONLY", 5);
        let records = listed_records(&listed_new);
        assert_eq!(records.len(), 1);
        assert_eq!(record_text(records[0], "id"), new_id);
    }

    #[test]
    fn knowledge_supersede_inherits_category_and_scope_as_direct_entry() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new_scoped(&root, Some("pkg-a"), Some(100), None).unwrap();
        store
            .learn_direct("old scope fact", Some("FACTS"), Some(1.0))
            .unwrap();
        let old_id = store.export_entries()[0].id.clone();

        let new_id = store
            .supersede(&old_id, "new scope fact", Some(1.0))
            .unwrap();
        assert_ne!(new_id, old_id);

        let exported = store.export_entries();
        assert_eq!(exported.len(), 1);
        let new = &exported[0];
        assert_eq!(new.id, new_id);
        assert_eq!(new.content, "new scope fact");
        assert!(matches!(new.source, KnowledgeSource::Direct));
        assert_eq!(new.confidence, Some(1.0));
        assert_eq!(new.category.as_deref(), Some("FACTS"));
        assert_eq!(new.project_id.as_deref(), Some("pkg-a"));
        assert!(new.superseded_by.is_none());

        let old = store.entries.iter().find(|e| e.id == old_id).unwrap();
        assert_eq!(old.superseded_by.as_deref(), Some(new_id.as_str()));
        assert_eq!(
            format!("{}", store.open(&new_id, 100).unwrap().value),
            "new scope fact"
        );
    }

    #[test]
    fn knowledge_open_of_superseded_entry_errors_with_current_id() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_direct("first revision", None, Some(1.0))
            .unwrap();
        let old_id = store.export_entries()[0].id.clone();
        let new_id = store
            .supersede(&old_id, "second revision", Some(1.0))
            .unwrap();

        let err = store
            .open(&old_id, 100)
            .expect_err("opening a superseded entry must fail");
        match err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("superseded"), "{message}");
                assert!(message.contains(&new_id), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
    }

    #[test]
    fn knowledge_supersede_chain_of_three_and_twice_name_current_id() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("rev one", None, Some(1.0)).unwrap();
        let id_a = store.export_entries()[0].id.clone();
        let id_b = store.supersede(&id_a, "rev two", Some(1.0)).unwrap();
        let id_c = store.supersede(&id_b, "rev three", Some(1.0)).unwrap();

        for old in [&id_a, &id_b] {
            let open_err = store
                .open(old, 100)
                .expect_err("all chain predecessors are superseded");
            assert!(
                matches!(&open_err, RuntimeError::FlowError(m) if m.contains(&id_c)),
                "open must name the current id {id_c}: {open_err:?}"
            );
            let supersede_err = store
                .supersede(old, "rev four", Some(1.0))
                .expect_err("superseding a superseded entry must fail");
            match supersede_err {
                RuntimeError::FlowError(message) => {
                    assert!(message.contains("superseded"), "{message}");
                    assert!(message.contains(&id_c), "{message}");
                }
                other => panic!("expected FlowError, got: {other:?}"),
            }
        }

        let id_d = store.supersede(&id_c, "rev four", Some(1.0)).unwrap();
        assert_eq!(store.entry_count(), 1);
        assert_eq!(
            format!("{}", store.open(&id_d, 100).unwrap().value),
            "rev four"
        );
    }

    #[test]
    fn knowledge_supersede_unknown_id_and_other_scope_are_errors() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store_a =
            KnowledgeStore::new_scoped(&root, Some("pkg-a"), Some(100), None).unwrap();
        store_a
            .learn_direct("scope a fact", None, Some(1.0))
            .unwrap();
        let id_a = store_a.export_entries()[0].id.clone();
        let mut store_b =
            KnowledgeStore::new_scoped(&root, Some("pkg-b"), Some(100), None).unwrap();
        store_b
            .learn_direct("scope b fact", None, Some(1.0))
            .unwrap();

        for (store, id, expected) in [
            (&mut store_a, "missing-id", "missing-id"),
            (&mut store_b, id_a.as_str(), id_a.as_str()),
        ] {
            let err = store
                .supersede(id, "replacement", Some(1.0))
                .expect_err("unknown or out-of-scope id must fail");
            match err {
                RuntimeError::FlowError(message) => {
                    assert!(message.contains("unknown"), "{message}");
                    assert!(message.contains(expected), "{message}");
                }
                other => panic!("expected FlowError, got: {other:?}"),
            }
        }
        assert_eq!(
            format!("{}", store_a.open(&id_a, 100).unwrap().value),
            "scope a fact"
        );
    }

    #[test]
    fn knowledge_supersede_same_text_as_itself_changes_nothing() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("same text", None, Some(1.0)).unwrap();
        let id = store.export_entries()[0].id.clone();
        let before = fs::read(store_dir.join("knowledge.json")).unwrap();

        assert_eq!(store.supersede(&id, "same text", Some(1.0)).unwrap(), id);

        assert_eq!(fs::read(store_dir.join("knowledge.json")).unwrap(), before);
        assert_eq!(store.entry_count(), 1);
        assert_eq!(store.entries.len(), 1);
        assert!(store.entries[0].is_current());
        assert_eq!(store.export_entries()[0].id, id);
    }

    #[test]
    fn knowledge_supersede_same_text_as_another_current_entry_links_to_it() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        store.learn_direct("beta fact", None, Some(1.0)).unwrap();
        let id_alpha = store.export_entries()[0].id.clone();
        let id_beta = store.export_entries()[1].id.clone();

        assert_eq!(
            store.supersede(&id_alpha, "beta fact", Some(1.0)).unwrap(),
            id_beta
        );

        assert_eq!(store.entries.len(), 2, "no third entry is stored");
        assert_eq!(store.entry_count(), 1);
        let exported = store.export_entries();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].id, id_beta);
        assert_eq!(
            store
                .entries
                .iter()
                .find(|e| e.id == id_alpha)
                .unwrap()
                .superseded_by
                .as_deref(),
            Some(id_beta.as_str())
        );
        assert_eq!(store.recall("alpha", 1000).confidence, Some(0.0));
        assert!(listed_records(&store.list("alpha", 5)).is_empty());
        assert!(format!("{}", store.open(&id_beta, 100).unwrap().value).contains("beta fact"));
        assert!(matches!(
            store.open(&id_alpha, 100),
            Err(RuntimeError::FlowError(m)) if m.contains(&id_beta)
        ));
    }

    #[test]
    fn knowledge_supersede_same_text_as_superseded_entry_stores_it_anew() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        store.learn_direct("beta fact", None, Some(1.0)).unwrap();
        let id_alpha = store.export_entries()[0].id.clone();
        let id_beta = store.export_entries()[1].id.clone();
        assert_eq!(
            store.supersede(&id_alpha, "beta fact", Some(1.0)).unwrap(),
            id_beta
        );
        store.learn_direct("gamma fact", None, Some(1.0)).unwrap();
        let id_gamma = store
            .export_entries()
            .into_iter()
            .find(|e| e.content == "gamma fact")
            .unwrap()
            .id;

        let new_id = store.supersede(&id_gamma, "alpha fact", Some(1.0)).unwrap();
        assert_ne!(new_id, id_alpha);
        let exported = store.export_entries();
        let alpha = exported
            .iter()
            .find(|e| e.content == "alpha fact")
            .expect("new alpha entry must be current");
        assert_eq!(alpha.id, new_id);
        assert_ne!(alpha.id, id_alpha);
        let gamma = store.entries.iter().find(|e| e.id == id_gamma).unwrap();
        assert_eq!(gamma.superseded_by.as_deref(), Some(new_id.as_str()));
        assert!(format!("{}", store.recall("alpha", 1000).value).contains("alpha fact"));
    }

    #[test]
    fn knowledge_learn_of_superseded_text_stores_it_anew() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("old fact", None, Some(1.0)).unwrap();
        let old_id = store.export_entries()[0].id.clone();
        store.supersede(&old_id, "new fact", Some(1.0)).unwrap();
        assert_eq!(store.entry_count(), 1);

        store.learn_direct("old fact", None, Some(1.0)).unwrap();
        assert_eq!(store.entry_count(), 2);
        let exported = store.export_entries();
        assert!(exported.iter().any(|e| e.content == "new fact"));
        assert!(exported.iter().any(|e| e.content == "old fact"));
        assert!(format!("{}", store.recall("old", 1000).value).contains("old fact"));
    }

    #[test]
    fn knowledge_supersede_at_capacity_evicts_old_and_keeps_new_entry() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(2), None).unwrap();
        store.learn_direct("first fact", None, Some(1.0)).unwrap();
        store.learn_direct("second fact", None, Some(1.0)).unwrap();
        let old_id = store.export_entries()[0].id.clone();

        let new_id = store
            .supersede(&old_id, "replacement fact", Some(1.0))
            .unwrap();

        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entry_count(), 2);
        let exported = store.export_entries();
        assert!(!exported.iter().any(|e| e.id == old_id));
        assert!(exported.iter().any(|e| e.id == new_id));
        assert!(exported.iter().any(|e| e.content == "second fact"));
        assert!(store.open(&old_id, 100).is_err());
        assert!(format!("{}", store.recall("replacement", 1000).value).contains("replacement"));
    }

    #[test]
    fn evict_lru_prefers_superseded_entries_oldest_access_first() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(10), None).unwrap();
        let now = Utc::now();
        let mut superseded_newer = entry("superseded newer");
        superseded_newer.last_accessed = now;
        superseded_newer.superseded_by = Some("next-1".to_string());
        let mut superseded_oldest = entry("superseded oldest");
        superseded_oldest.last_accessed = now - chrono::Duration::seconds(10);
        superseded_oldest.superseded_by = Some("next-2".to_string());
        let mut current_oldest = entry("current oldest");
        current_oldest.last_accessed = now - chrono::Duration::seconds(20);
        let id_superseded_newer = superseded_newer.id.clone();
        let id_superseded_oldest = superseded_oldest.id.clone();
        let id_current_oldest = current_oldest.id.clone();
        store.entries = vec![superseded_newer, superseded_oldest, current_oldest];

        assert_eq!(store.evict_lru().unwrap().1.id, id_superseded_oldest);
        assert_eq!(store.evict_lru().unwrap().1.id, id_superseded_newer);
        assert_eq!(store.evict_lru().unwrap().1.id, id_current_oldest);
    }

    #[test]
    fn knowledge_failed_supersede_preserves_entries_link_and_index() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(2), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        store.learn_direct("beta fact", None, Some(1.0)).unwrap();
        let old_id = store.export_entries()[0].id.clone();
        let before_entries: Vec<String> = store
            .export_entries()
            .into_iter()
            .map(|e| e.content)
            .collect();

        let json_path = store_dir.join("knowledge.json");
        let original_permissions = fs::metadata(&json_path).unwrap().permissions();
        let mut readonly_permissions = fs::metadata(&json_path).unwrap().permissions();
        readonly_permissions.set_readonly(true);
        fs::set_permissions(&json_path, readonly_permissions).unwrap();

        let err = store
            .supersede(&old_id, "gamma fact", Some(1.0))
            .expect_err("supersede on a read-only target must fail");
        assert!(
            matches!(&err, RuntimeError::Storage { .. }),
            "expected Storage error, got: {err:?}"
        );

        let after_entries: Vec<String> = store
            .export_entries()
            .into_iter()
            .map(|e| e.content)
            .collect();
        assert_eq!(after_entries, before_entries);
        assert_eq!(store.entry_count(), 2);
        let old = store.entries.iter().find(|e| e.id == old_id).unwrap();
        assert!(old.superseded_by.is_none());
        assert!(!store.tf_index.contains_key("gamma"));
        assert_eq!(store.doc_count, 2);

        fs::set_permissions(&json_path, original_permissions).unwrap();
        let new_id = store
            .supersede(&old_id, "gamma fact", Some(1.0))
            .expect("retry once writable should succeed");
        assert_eq!(store.entry_count(), 2);
        let exported = store.export_entries();
        assert!(exported
            .iter()
            .any(|e| e.id == new_id && e.content == "gamma fact"));
        assert!(!exported.iter().any(|e| e.content == "alpha fact"));
    }

    #[test]
    fn knowledge_supersede_persists_and_reloads() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_direct("old reload fact", Some("FACTS"), Some(1.0))
            .unwrap();
        let old_id = store.export_entries()[0].id.clone();
        let new_id = store
            .supersede(&old_id, "new reload fact", Some(1.0))
            .unwrap();

        let raw = fs::read_to_string(store_dir.join("knowledge.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = json.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let old_json = entries.iter().find(|e| e["id"] == old_id.as_str()).unwrap();
        assert_eq!(old_json["superseded_by"], new_id.as_str());
        let new_json = entries.iter().find(|e| e["id"] == new_id.as_str()).unwrap();
        assert!(new_json.get("superseded_by").is_none());

        let mut reloaded = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(reloaded.entry_count(), 1);
        let exported = reloaded.export_entries();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].id, new_id);
        assert_eq!(exported[0].content, "new reload fact");
        assert_eq!(exported[0].category.as_deref(), Some("FACTS"));
        assert_eq!(reloaded.recall("old", 1000).confidence, Some(0.0));
        assert!(
            format!("{}", reloaded.recall("new reload", 1000).value).contains("new reload fact")
        );
        assert!(listed_records(&reloaded.list("old", 5)).is_empty());
        assert!(matches!(
            reloaded.open(&old_id, 100),
            Err(RuntimeError::FlowError(m)) if m.contains(&new_id)
        ));
    }

    #[test]
    fn knowledge_loads_old_file_without_superseded_by_field() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("ks");
        fs::create_dir_all(&store_dir).unwrap();
        let legacy = vec![entry("legacy fact")];
        let raw = serde_json::to_string_pretty(&legacy).unwrap();
        assert!(!raw.contains("superseded_by"));
        fs::write(store_dir.join("knowledge.json"), &raw).unwrap();

        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        assert_eq!(store.entry_count(), 1);
        let id = store.export_entries()[0].id.clone();
        assert!(store.export_entries()[0].is_current());
        assert!(format!("{}", store.recall("legacy", 1000).value).contains("legacy fact"));
        let new_id = store.supersede(&id, "modern fact", Some(1.0)).unwrap();
        assert_ne!(new_id, id);
        assert_eq!(store.entry_count(), 1);
    }

    #[test]
    fn knowledge_supersede_damaged_cycle_and_missing_successor_terminate() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("cycle");
        fs::create_dir_all(&store_dir).unwrap();
        let mut a = entry("cycle a");
        let mut b = entry("cycle b");
        let id_a = a.id.clone();
        let id_b = b.id.clone();
        a.superseded_by = Some(id_b.clone());
        b.superseded_by = Some(id_a.clone());
        fs::write(
            store_dir.join("knowledge.json"),
            serde_json::to_string_pretty(&vec![a, b]).unwrap(),
        )
        .unwrap();
        let store_path = store_dir.to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();

        let open_err = store
            .open(&id_a, 100)
            .expect_err("a cycle still names a superseded entry");
        match open_err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("superseded"), "{message}");
                assert!(
                    message.contains(&id_a) || message.contains(&id_b),
                    "{message}"
                );
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
        let supersede_err = store
            .supersede(&id_a, "replacement", Some(1.0))
            .expect_err("a cycle still refuses superseding twice");
        match supersede_err {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("superseded"), "{message}");
                assert!(
                    message.contains(&id_a) || message.contains(&id_b),
                    "{message}"
                );
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }

        let missing_dir = tmp.path().join("missing-successor");
        fs::create_dir_all(&missing_dir).unwrap();
        let mut dangling = entry("dangling");
        let dangling_id = dangling.id.clone();
        dangling.superseded_by = Some("gone-id".to_string());
        fs::write(
            missing_dir.join("knowledge.json"),
            serde_json::to_string_pretty(&vec![dangling]).unwrap(),
        )
        .unwrap();
        let dangling_path = missing_dir.to_string_lossy().to_string();
        let mut dangling_store = KnowledgeStore::new(&dangling_path, Some(100), None).unwrap();
        match dangling_store.open(&dangling_id, 100).unwrap_err() {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("gone-id"), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
        match dangling_store
            .supersede(&dangling_id, "replacement", Some(1.0))
            .unwrap_err()
        {
            RuntimeError::FlowError(message) => {
                assert!(message.contains("gone-id"), "{message}");
            }
            other => panic!("expected FlowError, got: {other:?}"),
        }
    }

    #[test]
    fn knowledge_export_filters_only_current_entries() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store
            .learn_direct("old A fact", Some("CAT"), Some(1.0))
            .unwrap();
        store
            .learn_direct("keep B fact", Some("CAT"), Some(1.0))
            .unwrap();
        store
            .learn_from_interaction("low question", "low answer", Some(0.4), None)
            .unwrap();
        let old_id = store
            .export_entries()
            .into_iter()
            .find(|e| e.content == "old A fact")
            .unwrap()
            .id;
        let new_id = store.supersede(&old_id, "new A fact", Some(1.0)).unwrap();

        let all = store.export_entries();
        assert_eq!(all.len(), 3);
        assert!(!all.iter().any(|e| e.id == old_id));
        assert!(all.iter().any(|e| e.id == new_id));

        let filtered = store.export_filtered(|e| e.content.contains(" A fact"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, new_id);

        let by_category = store.export_by_category("CAT");
        assert_eq!(by_category.len(), 2);
        assert!(by_category.iter().any(|e| e.id == new_id));
        assert!(!by_category.iter().any(|e| e.id == old_id));

        let above = store.export_above_confidence(0.5);
        assert_eq!(above.len(), 2);
        assert!(!above.iter().any(|e| e.id == old_id));
        assert!(above.iter().any(|e| e.id == new_id));
    }

    #[test]
    fn merge_imported_ignores_superseded_entries_for_duplicates() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        let old_id = store.export_entries()[0].id.clone();
        store.supersede(&old_id, "beta fact", Some(1.0)).unwrap();

        let added = store
            .merge_imported(vec![entry("alpha fact"), entry("beta fact")])
            .unwrap();
        assert_eq!(
            added, 1,
            "alpha is stored anew; beta is a current duplicate"
        );
        assert_eq!(store.entry_count(), 2);
        let exported = store.export_entries();
        assert_eq!(exported.len(), 2);
        assert!(exported.iter().any(|e| e.content == "beta fact"));
        assert!(exported.iter().any(|e| e.content == "alpha fact"));
        assert!(format!("{}", store.recall("alpha", 1000).value).contains("alpha fact"));
    }

    #[test]
    fn merge_imported_skips_entries_whose_id_is_stored_as_superseded() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("ks").to_string_lossy().to_string();
        let mut store = KnowledgeStore::new(&store_path, Some(100), None).unwrap();
        store.learn_direct("alpha fact", None, Some(1.0)).unwrap();
        let old_id = store.export_entries()[0].id.clone();
        let new_id = store.supersede(&old_id, "beta fact", Some(1.0)).unwrap();

        let mut incoming = entry("alpha fact");
        incoming.id = old_id.clone();
        let added = store.merge_imported(vec![incoming]).unwrap();

        assert_eq!(added, 0, "a superseded id transfer is skipped");
        assert_eq!(store.entries.len(), 2, "the id is not stored twice");
        assert_eq!(store.entry_count(), 1);
        assert!(format!("{}", store.recall("alpha", 1000).value).is_empty());
        assert!(matches!(
            store.open(&old_id, 100),
            Err(RuntimeError::FlowError(message)) if message.contains(&new_id)
        ));
        assert!(matches!(
            store.supersede(&old_id, "gamma fact", Some(1.0)),
            Err(RuntimeError::FlowError(message)) if message.contains(&new_id)
        ));
    }
}
