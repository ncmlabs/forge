// FORGE sandbox isolation — issue #194, worktree leases #904
// Creates, leases and removes git worktrees for agent/session filesystem
// isolation. Every removal goes through one close-then-drain path: the
// worktree is closed for new processes, processes already reserved inside it
// are waited for (up to the stop limit), and only then removed.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Condvar, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::watch;

use crate::runtime::task_owner::RunOwner;

const REMOVE_LIMIT: Duration = crate::cli_signal::STOP_LIMIT;
const GIT_REMOVE_LIMIT: Duration = Duration::from_secs(30);

/// Slug a branch name for use as a filesystem directory name.
/// `"feature/fix-123"` → `"feature-fix-123"`
pub fn branch_slug(branch: &str) -> String {
    branch.replace(['/', '\\'], "-")
}

/// Compute the worktree path: `.forge-data/worktrees/{slug}/`
pub fn worktree_path(branch: &str) -> PathBuf {
    Path::new(".forge-data")
        .join("worktrees")
        .join(branch_slug(branch))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Removing,
    Removed,
    LeftBehind,
}

struct WorktreeState {
    phase: Phase,
    reservations: usize,
}

/// Shared worktree bookkeeping. Process reservations keep this alive, never the
/// [`Worktree`] handle, so the last handle can leave while a process still
/// runs inside the directory.
struct WorktreeInner {
    dir: PathBuf,
    state: Mutex<WorktreeState>,
    changed: watch::Sender<u64>,
    condvar: Condvar,
    owner: Mutex<Option<RunOwner>>,
    /// The per-name file lock, held until the worktree is really removed.
    file_lock: Mutex<Option<File>>,
}

fn lock_state(inner: &WorktreeInner) -> MutexGuard<'_, WorktreeState> {
    inner.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_owner(inner: &WorktreeInner) -> MutexGuard<'_, Option<RunOwner>> {
    inner.owner.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_file(inner: &WorktreeInner) -> MutexGuard<'_, Option<File>> {
    inner.file_lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn notify(inner: &WorktreeInner) {
    inner.changed.send_modify(|v| *v = v.wrapping_add(1));
    inner.condvar.notify_all();
}

/// A leased git worktree. The last [`WorkDir`] (or clone of this handle) that
/// drops closes the worktree, drains the processes reserved inside it and
/// removes it.
pub struct Worktree {
    inner: Arc<WorktreeInner>,
    /// Set when a live session at program end gives up its lease without
    /// removing the worktree (#904).
    keep: AtomicBool,
}

impl fmt::Debug for Worktree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Worktree")
            .field("dir", &self.inner.dir)
            .finish()
    }
}

impl Worktree {
    pub fn path(&self) -> &Path {
        &self.inner.dir
    }

    fn is_kept(&self) -> bool {
        self.keep.load(Ordering::SeqCst)
    }

    /// Give up the lease without closing or removing the worktree (#904).
    fn keep_worktree(&self) {
        self.keep.store(true, Ordering::SeqCst);
    }

    /// Track the removal under `owner`. The latest owner wins so a builder's
    /// default owner cannot shadow the run owner attached later (#904).
    pub(crate) fn attach_owner(&self, owner: &RunOwner) {
        *lock_owner(&self.inner) = Some(owner.clone());
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if self.is_kept() {
            return;
        }
        begin_close(&self.inner);
        let owner = lock_owner(&self.inner).clone();
        schedule_removal(Arc::clone(&self.inner), owner);
    }
}

/// A working directory, optionally holding the lease of a worktree.
/// Serializes as its path so persisted session state stays a plain string.
#[derive(Clone)]
pub struct WorkDir {
    path: PathBuf,
    worktree: Option<Arc<Worktree>>,
}

impl fmt::Debug for WorkDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkDir")
            .field("path", &self.path)
            .field("leased", &self.worktree.is_some())
            .finish()
    }
}

impl WorkDir {
    pub fn plain(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            worktree: None,
        }
    }

    pub fn worktree(worktree: Arc<Worktree>) -> Self {
        let path = worktree.path().to_path_buf();
        Self {
            path,
            worktree: Some(worktree),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn attach_owner(&self, owner: &RunOwner) {
        if let Some(ref worktree) = self.worktree {
            worktree.attach_owner(owner);
        }
    }

    /// Release the worktree lease while keeping the path.
    pub(crate) fn clear_worktree_lease(&mut self) {
        self.worktree = None;
    }

    /// Release the lease, awaiting the worktree removal when this is the last
    /// holder (#904). Another holder keeps the worktree open for itself.
    pub(crate) async fn release(self) {
        let WorkDir { worktree, .. } = self;
        let Some(worktree) = worktree else {
            return;
        };
        if worktree.is_kept() {
            return;
        }
        // The atomic take elects exactly one of the last holders to wait for
        // removal; a plain count check lets two holders both see each other.
        let Some(worktree) = Arc::into_inner(worktree) else {
            return;
        };
        let inner = Arc::clone(&worktree.inner);
        let mut changed = inner.changed.subscribe();
        drop(worktree);
        loop {
            match lock_state(&inner).phase {
                Phase::Removed | Phase::LeftBehind => return,
                Phase::Open | Phase::Removing => {}
            }
            if changed.changed().await.is_err() {
                return;
            }
        }
    }

    /// Give up this lease without removing the worktree (#904).
    pub(crate) fn keep_worktree(&self) {
        if let Some(ref worktree) = self.worktree {
            worktree.keep_worktree();
        }
    }
}

impl std::ops::Deref for WorkDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for WorkDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl From<PathBuf> for WorkDir {
    fn from(path: PathBuf) -> Self {
        Self::plain(path)
    }
}

impl From<&Path> for WorkDir {
    fn from(path: &Path) -> Self {
        Self::plain(path.to_path_buf())
    }
}

impl From<Arc<Worktree>> for WorkDir {
    fn from(worktree: Arc<Worktree>) -> Self {
        Self::worktree(worktree)
    }
}

impl fmt::Display for WorkDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())
    }
}

impl Serialize for WorkDir {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.path.to_string_lossy())
    }
}

impl<'de> Deserialize<'de> for WorkDir {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let path = String::deserialize(deserializer)?;
        Ok(Self::plain(PathBuf::from(path)))
    }
}

/// A process's reservation of a worktree: it must stay until the process is
/// confirmed to have exited, whatever happens to the process handle.
pub(crate) struct ProcessReservation {
    targets: Vec<Arc<WorktreeInner>>,
}

impl ProcessReservation {
    pub(crate) fn has_targets(&self) -> bool {
        !self.targets.is_empty()
    }
}

impl Drop for ProcessReservation {
    fn drop(&mut self) {
        for inner in self.targets.drain(..) {
            let retry = {
                let mut state = lock_state(&inner);
                state.reservations = state.reservations.saturating_sub(1);
                let retry = state.reservations == 0 && state.phase == Phase::LeftBehind;
                if retry {
                    // A new creation waits for this removal instead of racing it.
                    state.phase = Phase::Removing;
                }
                notify(&inner);
                retry
            };
            if retry {
                let owner = lock_owner(&inner).clone();
                schedule_removal(Arc::clone(&inner), owner);
            }
        }
    }
}

struct Registry {
    worktrees: HashMap<PathBuf, Arc<WorktreeInner>>,
    creating: HashSet<PathBuf>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| {
    Mutex::new(Registry {
        worktrees: HashMap::new(),
        creating: HashSet::new(),
    })
});

/// Process starts take the read side from before they inspect the worktree
/// registry until their spawn returns; a creation takes the write side while
/// it checks the registry and puts its `creating` marker in.
static START_GATE: RwLock<()> = RwLock::new(());

pub(crate) fn read_start_gate() -> RwLockReadGuard<'static, ()> {
    START_GATE.read().unwrap_or_else(|e| e.into_inner())
}

fn write_start_gate() -> RwLockWriteGuard<'static, ()> {
    START_GATE.write().unwrap_or_else(|e| e.into_inner())
}

fn lock_registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// True when any worktree is registered or being created (#904).
pub(crate) fn has_active_worktrees() -> bool {
    let registry = lock_registry();
    !registry.worktrees.is_empty() || !registry.creating.is_empty()
}

/// True when `inner` is still the registry entry for its directory.
fn still_registered(inner: &Arc<WorktreeInner>) -> bool {
    lock_registry()
        .worktrees
        .get(&inner.dir)
        .is_some_and(|entry| Arc::ptr_eq(entry, inner))
}

/// Whether a worktree path exists; a path that cannot be inspected is an
/// error, never "gone" (#904).
fn worktree_exists(dir: &Path) -> Result<bool, String> {
    dir.try_exists()
        .map_err(|e| format!("failed to inspect worktree '{}': {}", dir.display(), e))
}

/// Reserve every worktree containing the resolved process directory. Fails
/// when a containing worktree is closed for new processes.
pub(crate) fn reserve_process_dir(dir: &Path) -> std::io::Result<ProcessReservation> {
    let registry = lock_registry();
    for creating in &registry.creating {
        if dir.starts_with(creating) {
            return Err(std::io::Error::other(format!(
                "worktree '{}' is being created; cannot start a process in it",
                creating.display()
            )));
        }
    }
    let mut targets = Vec::new();
    for inner in registry.worktrees.values() {
        if !dir.starts_with(&inner.dir) {
            continue;
        }
        if lock_state(inner).phase != Phase::Open {
            let dir_display = inner.dir.display().to_string();
            return Err(std::io::Error::other(format!(
                "worktree '{}' is being removed; cannot start a process in it",
                dir_display
            )));
        }
        targets.push(Arc::clone(inner));
    }
    for inner in &targets {
        lock_state(inner).reservations += 1;
    }
    Ok(ProcessReservation { targets })
}

fn collision_error(branch: &str) -> String {
    format!(
        "worktree path already exists: {} — another agent may be using branch '{}'",
        worktree_path(branch).display(),
        branch
    )
}

fn begin_close(inner: &WorktreeInner) {
    let registry = lock_registry();
    let same = registry
        .worktrees
        .get(&inner.dir)
        .is_some_and(|entry| std::ptr::eq(entry.as_ref(), inner));
    if !same {
        return;
    }
    let mut state = lock_state(inner);
    if state.phase == Phase::Open {
        state.phase = Phase::Removing;
        notify(inner);
    }
}

fn schedule_removal(inner: Arc<WorktreeInner>, owner: Option<RunOwner>) {
    if let Some(owner) = owner {
        let task_inner = Arc::clone(&inner);
        let task_owner = owner.clone();
        let task = async move {
            remove_async(task_inner, Some(task_owner)).await;
        };
        if owner.spawn_cleanup(task).is_some() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || remove_sync(&inner, Some(&owner)));
        } else {
            remove_sync(&inner, Some(&owner));
        }
    } else if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || remove_sync(&inner, None));
    } else {
        remove_sync(&inner, None);
    }
}

async fn remove_async(inner: Arc<WorktreeInner>, owner: Option<RunOwner>) {
    if !wait_drained_async(&inner, REMOVE_LIMIT).await && leave_behind(&inner, owner.as_ref()) {
        return;
    }
    if !still_registered(&inner) {
        finish_removal(&inner, owner.as_ref(), None);
        return;
    }
    let dir = inner.dir.clone();
    let removed = tokio::task::spawn_blocking(move || remove_git_worktree(&dir))
        .await
        .unwrap_or_else(|_| Err("worktree removal task failed".to_string()));
    finish_removal(&inner, owner.as_ref(), removed.err());
}

fn remove_sync(inner: &Arc<WorktreeInner>, owner: Option<&RunOwner>) {
    if !wait_drained_sync(inner, REMOVE_LIMIT) && leave_behind(inner, owner) {
        return;
    }
    if !still_registered(inner) {
        finish_removal(inner, owner, None);
        return;
    }
    let removed = remove_git_worktree(&inner.dir);
    finish_removal(inner, owner, removed.err());
}

async fn wait_drained_async(inner: &Arc<WorktreeInner>, limit: Duration) -> bool {
    let mut rx = inner.changed.subscribe();
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if lock_state(inner).reservations == 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        match tokio::time::timeout_at(deadline, rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return false,
            Err(_) => return false,
        }
    }
}

fn wait_drained_sync(inner: &WorktreeInner, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let mut state = lock_state(inner);
    loop {
        if state.reservations == 0 {
            return true;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let (guard, timeout) = inner
            .condvar
            .wait_timeout(state, remaining)
            .unwrap_or_else(|e| e.into_inner());
        state = guard;
        if timeout.timed_out() && state.reservations != 0 {
            return false;
        }
    }
}

/// Leave a worktree that is still held at the limit. `false` when the last
/// reservation ended just now, so the caller removes it after all.
fn leave_behind(inner: &Arc<WorktreeInner>, owner: Option<&RunOwner>) -> bool {
    if !abandon(inner, owner, true) {
        return false;
    }
    eprintln!(
        "warning: worktree '{}' left behind: a process is still running in it",
        inner.dir.display()
    );
    true
}

/// Mark a worktree closed and left behind, and count it as outstanding on the
/// owner. Its registry entry stays so it is still refused and reported. With
/// `only_if_held`, nothing changes once no reservation is left.
fn abandon(inner: &Arc<WorktreeInner>, owner: Option<&RunOwner>, only_if_held: bool) -> bool {
    // Counted before the phase changes: from then on a retry may clear it.
    if let Some(owner) = owner {
        owner.mark_worktree_abandoned(inner.dir.clone());
    }
    let mut state = lock_state(inner);
    if only_if_held && state.reservations == 0 {
        drop(state);
        if let Some(owner) = owner {
            owner.clear_worktree_abandoned(&inner.dir);
        }
        return false;
    }
    state.phase = Phase::LeftBehind;
    notify(inner);
    true
}

fn finish_removal(inner: &Arc<WorktreeInner>, owner: Option<&RunOwner>, failure: Option<String>) {
    if let Some(error) = failure {
        abandon(inner, owner, false);
        eprintln!(
            "warning: worktree '{}' left behind: {}",
            inner.dir.display(),
            error
        );
        return;
    }
    let mut registry = lock_registry();
    let registered = registry
        .worktrees
        .get(&inner.dir)
        .is_some_and(|entry| Arc::ptr_eq(entry, inner));
    if registered {
        registry.worktrees.remove(&inner.dir);
        if let Some(owner) = owner {
            owner.clear_worktree_abandoned(&inner.dir);
        }
    }
    // Release the name only after the worktree is really removed, while the
    // registry still hides the entry from a new creation.
    let file_lock = lock_file(inner).take();
    drop(file_lock);
    drop(registry);
    let mut state = lock_state(inner);
    state.phase = Phase::Removed;
    notify(inner);
}

fn run_git_removal(args: &[&str], limit: Duration) -> Result<std::process::ExitStatus, String> {
    let mut child = Command::new("git")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run git {}: {}", args.join(" "), e))?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {} timed out after {:?}",
                        args.join(" "),
                        limit
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed to wait for git {}: {}", args.join(" "), e));
            }
        }
    }
}

/// Where git records a lock of the worktree at `dir`; `None` without a `.git`
/// file. Read from the worktree's own `.git` file: asking git would follow a
/// `GIT_DIR` in the environment.
fn worktree_lock_record(dir: &Path) -> Result<Option<PathBuf>, String> {
    let link = match std::fs::read_to_string(dir.join(".git")) {
        Ok(link) => link,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    match link.strip_prefix("gitdir:") {
        Some(git_dir) => Ok(Some(dir.join(git_dir.trim()).join("locked"))),
        None => Err("its .git file names no git directory".to_string()),
    }
}

/// Whether git records the worktree at `dir` as locked. An error when that
/// cannot be read: such a worktree must not be deleted.
fn worktree_is_locked(dir: &Path) -> Result<bool, String> {
    match worktree_lock_record(dir)? {
        Some(lock) => lock.try_exists().map_err(|err| err.to_string()),
        None => Ok(false),
    }
}

fn git_worktree_remove_within(wt_str: &str, limit: Duration) -> Result<(), String> {
    let path = Path::new(wt_str);
    let status = run_git_removal(&["worktree", "remove", "--force", wt_str], limit)?;
    if status.success() {
        return Ok(());
    }
    match worktree_is_locked(path) {
        Ok(false) => {}
        Ok(true) => return Err(format!("worktree '{}' is locked", wt_str)),
        Err(err) => {
            return Err(format!(
                "cannot tell whether worktree '{}' is locked: {}",
                wt_str, err
            ))
        }
    }
    // Git reported a failure: remove the directory directly and prune its
    // metadata. A successful git removal deletes nothing further.
    let remove_error = std::fs::remove_dir_all(path).err();
    let _ = run_git_removal(&["worktree", "prune"], limit);
    if let Some(err) = remove_error {
        if worktree_exists(path)? {
            return Err(format!("failed to remove worktree '{}': {}", wt_str, err));
        }
    }
    if worktree_exists(path)? {
        return Err(format!(
            "worktree directory still exists after removal: {}",
            wt_str
        ));
    }
    Ok(())
}

fn git_worktree_remove(wt_str: &str) -> Result<(), String> {
    git_worktree_remove_within(wt_str, GIT_REMOVE_LIMIT)
}

/// `canonicalize` returns a verbatim path on Windows (`\\?\C:\...`), which
/// `git worktree` rejects. Git accepts the same path without that prefix.
fn git_path(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = dir.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    dir.to_path_buf()
}

fn remove_git_worktree(dir: &Path) -> Result<(), String> {
    git_worktree_remove(&git_path(dir).to_string_lossy())
}

/// Adds the worktree for `branch`. A missing branch is created in its own
/// `git branch` step first, so `created_branch` is only set when this attempt
/// made it and may roll it back. `--`: a program computes the name, and git
/// must not read one that starts with a dash as an option.
fn git_worktree_add(dir: &Path, branch: &str, created_branch: &mut bool) -> Result<(), String> {
    let wt_str = git_path(dir).to_string_lossy().to_string();
    let output = Command::new("git")
        .args(["worktree", "add", "--", &wt_str, branch])
        .output()
        .map_err(|e| format!("failed to run git worktree add: {}", e))?;
    if output.status.success() {
        return Ok(());
    }
    let first_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let branch_output = Command::new("git")
        .args(["branch", "--", branch])
        .output()
        .map_err(|e| format!("failed to run git branch: {}", e))?;
    *created_branch = branch_output.status.success();
    // `worktree add -b` hands the name to `git branch`, some versions as an option.
    if !*created_branch && branch.starts_with('-') {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&branch_output.stderr).trim()
        ));
    }
    if !*created_branch && branch_exists(branch) {
        // The branch already exists, so `worktree add -b` can only repeat
        // that. The first add's error names the real reason, such as the
        // worktree that already uses the branch.
        return Err(format!("git worktree add failed: {}", first_error));
    }
    let args = if *created_branch {
        ["worktree", "add", "--", &wt_str, branch].to_vec()
    } else {
        // Without a commit there is nothing a branch could point to, but git
        // adds the worktree with an unborn one. Otherwise this names the fault.
        ["worktree", "add", "-b", branch, "--", &wt_str].to_vec()
    };
    let retry = Command::new("git")
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git worktree add: {}", e))?;
    if retry.status.success() {
        return Ok(());
    }
    Err(format!(
        "git worktree add failed: {}",
        String::from_utf8_lossy(&retry.stderr).trim()
    ))
}

fn branch_exists(branch: &str) -> bool {
    Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", branch),
        ])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Undo what a failed `git worktree add` left behind: the directory, which is
/// this attempt's own, and the branch only when this attempt made it. The
/// non-force delete refuses a branch with commits, so those commits stay.
/// Removals that fail are reported so the creation error names what was left
/// behind (#904).
fn rollback_failed_creation(dir: &Path, branch: &str, created_branch: bool) -> Vec<String> {
    let mut failures = Vec::new();
    // Git locks a worktree while adding it; a killed add can leave that lock
    // behind. This attempt owns the directory, so clear the lock record before
    // removing it.
    if let Ok(Some(lock)) = worktree_lock_record(dir) {
        let _ = std::fs::remove_file(lock);
    }
    if let Err(error) = remove_git_worktree(dir) {
        failures.push(error);
    }
    if created_branch {
        match Command::new("git")
            .args(["branch", "-d", "--", branch])
            .output()
        {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let detail = if detail.is_empty() {
                    "git branch -d failed".to_string()
                } else {
                    detail
                };
                failures.push(format!("failed to remove branch '{}': {}", branch, detail));
            }
            Err(error) => failures.push(format!("failed to remove branch '{}': {}", branch, error)),
        }
    }
    failures
}

fn creation_error(error: String, rollback_failures: Vec<String>) -> String {
    if rollback_failures.is_empty() {
        error
    } else {
        format!(
            "{}; rollback failed: {}",
            error,
            rollback_failures.join("; ")
        )
    }
}

/// Held while a creation owns its `.forge-data/worktrees/<slug>` name. The
/// lock file itself is never deleted: deleting it would let a second creator
/// lock a new file at the same path while the first still holds the old one.
fn acquire_worktree_lock(base: &Path, branch: &str) -> Result<File, String> {
    let locks = base.join(".locks");
    std::fs::create_dir_all(&locks)
        .map_err(|e| format!("failed to create worktree lock dir: {}", e))?;
    let path = locks.join(branch_slug(branch));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("failed to open worktree lock '{}': {}", path.display(), e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(collision_error(branch)),
        Err(TryLockError::Error(e)) => Err(format!(
            "failed to lock worktree '{}': {}",
            path.display(),
            e
        )),
    }
}

/// Removes the `creating` marker on every path out of a creation until it is
/// handed over to the registered worktree.
struct CreatingMarker {
    dir: PathBuf,
}

impl Drop for CreatingMarker {
    fn drop(&mut self) {
        lock_registry().creating.remove(&self.dir);
    }
}

/// The whole creation, run on a blocking thread: it owns the `creating`
/// marker, rollback and registration, so a cancelled caller cannot leave a
/// half-created worktree or a stuck marker behind. Returning the `Worktree`
/// handle means a dropped result removes the worktree through its `Drop`.
fn create_worktree_blocking(
    branch: &str,
    owner: Option<&RunOwner>,
) -> Result<Arc<Worktree>, String> {
    let base = Path::new(".forge-data").join("worktrees");
    std::fs::create_dir_all(&base)
        .map_err(|e| format!("failed to create worktree parent dir: {}", e))?;
    let base = std::fs::canonicalize(&base)
        .map_err(|e| format!("failed to resolve worktree parent dir: {}", e))?;
    let dir = base.join(branch_slug(branch));

    let mut inherited_lock = None;
    loop {
        let wait_on = {
            let _start_gate = write_start_gate();
            let mut registry = lock_registry();
            if registry.creating.contains(&dir) {
                return Err(collision_error(branch));
            }
            if let Some(existing) = registry.worktrees.get(&dir).cloned() {
                let phase = lock_state(&existing).phase;
                match phase {
                    Phase::Open => return Err(collision_error(branch)),
                    Phase::Removing => Some(existing),
                    Phase::Removed | Phase::LeftBehind => {
                        if lock_state(&existing).reservations > 0 || worktree_exists(&dir)? {
                            return Err(collision_error(branch));
                        }
                        registry.worktrees.remove(&dir);
                        if phase == Phase::LeftBehind {
                            // A left-behind entry had no worktree to remove; the
                            // replacement takes over its name and its lock.
                            inherited_lock = lock_file(&existing).take();
                        }
                        registry.creating.insert(dir.clone());
                        None
                    }
                }
            } else if worktree_exists(&dir)? {
                return Err(collision_error(branch));
            } else {
                registry.creating.insert(dir.clone());
                None
            }
        };
        match wait_on {
            Some(existing) => {
                let mut state = lock_state(&existing);
                while state.phase == Phase::Removing {
                    let (guard, _) = existing
                        .condvar
                        .wait_timeout(state, Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
            None => break,
        }
    }
    let _marker = CreatingMarker { dir: dir.clone() };
    let file_lock = match inherited_lock {
        Some(lock) => lock,
        None => acquire_worktree_lock(&base, branch)?,
    };

    // Made here and not by git, so that a failed creation can only ever remove
    // its own directory: another FORGE process may be creating the same one.
    if let Err(e) = std::fs::create_dir(&dir) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            collision_error(branch)
        } else {
            format!("failed to create worktree '{}': {}", dir.display(), e)
        });
    }
    let mut created_branch = false;
    if let Err(error) = git_worktree_add(&dir, branch, &mut created_branch) {
        let failures = rollback_failed_creation(&dir, branch, created_branch);
        return Err(creation_error(error, failures));
    }

    let dir = match std::fs::canonicalize(&dir) {
        Ok(dir) => dir,
        Err(e) => {
            let failures = rollback_failed_creation(&dir, branch, created_branch);
            return Err(creation_error(
                format!("failed to resolve worktree path: {}", e),
                failures,
            ));
        }
    };
    let inner = Arc::new(WorktreeInner {
        dir: dir.clone(),
        state: Mutex::new(WorktreeState {
            phase: Phase::Open,
            reservations: 0,
        }),
        changed: watch::channel(0).0,
        condvar: Condvar::new(),
        owner: Mutex::new(owner.cloned()),
        file_lock: Mutex::new(Some(file_lock)),
    });
    {
        let mut registry = lock_registry();
        registry.creating.remove(&dir);
        registry.worktrees.insert(dir.clone(), Arc::clone(&inner));
    }
    Ok(Arc::new(Worktree {
        inner,
        keep: AtomicBool::new(false),
    }))
}

/// Create (or reuse after its last holder removed it) the worktree for
/// `branch`. The returned handle is the lease: drop it to close, drain and
/// remove the worktree.
pub async fn create_worktree(branch: &str) -> Result<Arc<Worktree>, String> {
    create_worktree_for(branch, None).await
}

/// Create the worktree for `branch`, attaching `owner` from the start so its
/// creation and any cancelled result's removal are tracked by the run (#904).
pub(crate) async fn create_worktree_for(
    branch: &str,
    owner: Option<RunOwner>,
) -> Result<Arc<Worktree>, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            if let Some(ref owner) = owner {
                let owner = owner.clone();
                let call_owner = owner.clone();
                let branch = branch.to_string();
                let (tx, rx) = tokio::sync::oneshot::channel();
                let spawned = owner.spawn_cleanup_blocking(move || {
                    let result = create_worktree_blocking(&branch, Some(&call_owner));
                    // Sending inside the tracked call drops a result whose
                    // receiver is gone before the task guard is released, so
                    // its removal is scheduled while the stop still waits.
                    let _ = tx.send(result);
                });
                if spawned.is_some() {
                    return rx
                        .await
                        .map_err(|e| format!("worktree creation task failed: {}", e))?;
                }
            }
            let branch = branch.to_string();
            handle
                .spawn_blocking(move || create_worktree_blocking(&branch, owner.as_ref()))
                .await
                .map_err(|e| format!("worktree creation task failed: {}", e))?
        }
        Err(_) => create_worktree_blocking(branch, owner.as_ref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use crate::runtime::instance_registry::InstanceRegistry;

    // Synthetic registry entry for a worktree directory. `Worktree::drop`
    // without a registry entry would still call git in the repository's
    // current directory, so tests either keep the handle or unregister it
    // before dropping it.
    fn register_synthetic(dir: &Path) -> Arc<WorktreeInner> {
        let inner = Arc::new(WorktreeInner {
            dir: dir.to_path_buf(),
            state: Mutex::new(WorktreeState {
                phase: Phase::Open,
                reservations: 0,
            }),
            changed: watch::channel(0).0,
            condvar: Condvar::new(),
            owner: Mutex::new(None),
            file_lock: Mutex::new(None),
        });
        lock_registry()
            .worktrees
            .insert(dir.to_path_buf(), Arc::clone(&inner));
        inner
    }

    fn unregister_synthetic(dir: &Path) {
        lock_registry().worktrees.remove(dir);
    }

    static NEXT_TEST_TMP: AtomicUsize = AtomicUsize::new(1);

    fn canonical_temp_root(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("temp dir");
        let id = NEXT_TEST_TMP.fetch_add(1, Ordering::Relaxed);
        let root = std::fs::canonicalize(tmp.path()).expect("canonical temp dir");
        let root = root.join(format!("{tag}-{id}"));
        std::fs::create_dir_all(&root).expect("create test root");
        (tmp, root)
    }

    #[test]
    fn branch_slug_replaces_slashes() {
        assert_eq!(branch_slug("feature/fix-123"), "feature-fix-123");
        assert_eq!(branch_slug("main"), "main");
        assert_eq!(branch_slug("a/b/c"), "a-b-c");
        assert_eq!(branch_slug("back\\slash"), "back-slash");
    }

    #[test]
    fn worktree_path_uses_slug() {
        let path = worktree_path("feature/fix-123");
        assert_eq!(path, PathBuf::from(".forge-data/worktrees/feature-fix-123"));
    }

    #[test]
    fn worktree_path_simple_branch() {
        let path = worktree_path("main");
        assert_eq!(path, PathBuf::from(".forge-data/worktrees/main"));
    }

    #[test]
    fn workdir_serializes_as_its_path() {
        let dir = WorkDir::plain(PathBuf::from("/tmp/example"));
        let json = serde_json::to_string(&dir).expect("serialize workdir");
        assert_eq!(json, "\"/tmp/example\"");
        let back: WorkDir = serde_json::from_str(&json).expect("deserialize workdir");
        assert_eq!(back.path(), Path::new("/tmp/example"));
    }

    #[test]
    fn reservation_covers_only_directories_below_the_worktree() {
        let (_tmp, root) = canonical_temp_root("reserve");
        let dir = root.join("foo");
        let inner = register_synthetic(&dir);

        let sibling = reserve_process_dir(&root.join("foo-2")).expect("sibling reserve");
        assert!(
            lock_state(&inner).reservations == 0,
            "a sibling sharing a name prefix must not reserve the worktree"
        );
        drop(sibling);

        let sub = reserve_process_dir(&dir.join("sub")).expect("subdir reserve");
        assert_eq!(lock_state(&inner).reservations, 1);
        let exact = reserve_process_dir(&dir).expect("exact reserve");
        assert_eq!(lock_state(&inner).reservations, 2);

        drop(sub);
        assert_eq!(lock_state(&inner).reservations, 1);
        drop(exact);
        assert_eq!(lock_state(&inner).reservations, 0);
        unregister_synthetic(&dir);
    }

    #[test]
    fn closed_worktree_refuses_new_reservations_and_names_it() {
        let (_tmp, root) = canonical_temp_root("closed");
        let dir = root.join("closed");
        let inner = register_synthetic(&dir);
        begin_close(&inner);

        let err = match reserve_process_dir(&dir.join("sub")) {
            Ok(_) => panic!("a closed worktree must refuse new reservations"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(
            message.contains(&dir.display().to_string()),
            "the refusal must name the worktree: {message}"
        );
        assert!(
            message.contains("being removed"),
            "the refusal must say why: {message}"
        );
        assert_eq!(lock_state(&inner).reservations, 0);
        unregister_synthetic(&dir);
    }

    #[tokio::test]
    async fn async_drain_waits_for_a_reservation_and_gives_up_at_the_limit() {
        let (_tmp, root) = canonical_temp_root("drain-async");
        let dir = root.join("drained");
        let inner = register_synthetic(&dir);
        let reservation = reserve_process_dir(&dir).expect("reserve");

        assert!(
            !wait_drained_async(&inner, Duration::ZERO).await,
            "a held reservation must fail a zero limit"
        );

        let mut wait = Box::pin(wait_drained_async(&inner, Duration::from_secs(30)));
        tokio::select! {
            biased;
            drained = &mut wait => panic!("drain returned while a reservation was held: {drained}"),
            _ = std::future::ready(()) => {}
        }
        drop(reservation);
        let drained = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("drain must wake when the reservation ends");
        assert!(drained);
        unregister_synthetic(&dir);
    }

    #[test]
    fn sync_drain_waits_for_a_reservation_and_gives_up_at_the_limit() {
        let (_tmp, root) = canonical_temp_root("drain-sync");
        let dir = root.join("drained");
        let inner = register_synthetic(&dir);
        let reservation = reserve_process_dir(&dir).expect("reserve");
        assert!(
            !wait_drained_sync(&inner, Duration::ZERO),
            "a held reservation must fail a zero limit"
        );
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| wait_drained_sync(&inner, Duration::from_secs(5)));
            drop(reservation);
            assert!(waiter.join().expect("drain thread"), "drain must succeed");
        });
        unregister_synthetic(&dir);
    }

    #[test]
    fn a_reservation_that_ends_at_the_limit_does_not_leave_the_worktree_behind() {
        let (_tmp, root) = canonical_temp_root("limit-race");
        let dir = root.join("raced");
        let inner = register_synthetic(&dir);
        let owner = RunOwner::new();
        let reservation = reserve_process_dir(&dir).expect("reserve");
        begin_close(&inner);
        assert!(!wait_drained_sync(&inner, Duration::ZERO));
        drop(reservation);

        assert!(!leave_behind(&inner, Some(&owner)));
        assert_eq!(lock_state(&inner).phase, Phase::Removing);
        unregister_synthetic(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_late_removal_counts_as_running() {
        let (_tmp, root) = canonical_temp_root("late");
        let dir = root.join("late");
        let inner = register_synthetic(&dir);
        let owner = RunOwner::new();
        *lock_owner(&inner) = Some(owner.clone());
        let reservation = reserve_process_dir(&dir).expect("reserve");
        begin_close(&inner);
        assert!(leave_behind(&inner, Some(&owner)));

        // The removal task cannot run before the next await, so a creation in
        // between has to see that one is under way.
        drop(reservation);
        assert_eq!(lock_state(&inner).phase, Phase::Removing);
        unregister_synthetic(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn removal_limit_leaves_the_worktree_and_reports_it_outstanding() {
        let (_tmp, root) = canonical_temp_root("limit");
        let dir = root.join("limited");
        std::fs::create_dir_all(&dir).expect("create worktree dir");
        let owner = RunOwner::new();
        let inner = register_synthetic(&dir);
        let worktree = Worktree {
            inner: Arc::clone(&inner),
            keep: AtomicBool::new(false),
        };
        worktree.attach_owner(&owner);
        let reservation = reserve_process_dir(&dir).expect("reserve");
        drop(worktree);

        tokio::time::timeout(Duration::from_secs(10), async {
            while lock_state(&inner).phase != Phase::LeftBehind {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the removal must leave the worktree behind at the stop limit");
        assert!(dir.exists(), "the worktree must stay while it is held");
        assert_ne!(lock_state(&inner).phase, Phase::Open);

        let registry = Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let outstanding = owner.stop(&registry, None, Duration::from_secs(1)).await;
        assert_eq!(
            outstanding, 1,
            "the left-behind worktree must count as outstanding at the stop"
        );

        drop(reservation);
        unregister_synthetic(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_start_reserves_the_canonical_worktree_and_releases_after_exit() {
        let (_tmp, root) = canonical_temp_root("canonical");
        let real = root.join("real");
        std::fs::create_dir_all(real.join("sub")).expect("create real dir");
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let inner = register_synthetic(&real);
        let started = real.join("sub/started.txt");
        let release = root.join("release");

        let mut command = tokio::process::Command::new("sh");
        command
            .args([
                "-c",
                "pwd -P > started.tmp; mv started.tmp started.txt; while [ ! -e \"$1\" ]; do sleep 0.01; done",
                "sh",
            ])
            .arg(&release)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let cwd = std::env::current_dir().expect("current dir");
        let target = link.join("sub");
        let from: Vec<_> = cwd.components().collect();
        let to: Vec<_> = target.components().collect();
        let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut relative = PathBuf::new();
        for _ in &from[common..] {
            relative.push("..");
        }
        for part in &to[common..] {
            relative.push(part.as_os_str());
        }
        command.current_dir(&relative);
        let mut group = crate::runtime::process_group::start(&mut command)
            .expect("start in symlinked worktree directory");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.exists() {
            assert!(
                Instant::now() < deadline,
                "the process did not start in the resolved worktree directory"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pwd = std::fs::read_to_string(&started).expect("read started marker");
        assert_eq!(pwd.trim(), real.join("sub").display().to_string());
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(relative.as_path()),
            "a command keeps the working directory the caller gave"
        );
        assert_eq!(
            lock_state(&inner).reservations,
            1,
            "the start must reserve the worktree while the process runs"
        );

        std::fs::write(&release, "go").expect("release process");
        let status = group.wait().await.expect("wait");
        assert!(status.success());
        assert!(
            lock_state(&inner).reservations == 0,
            "the reservation must end once the process exited"
        );
        unregister_synthetic(&real);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_start_in_a_closed_worktree_is_refused() {
        let (_tmp, root) = canonical_temp_root("start-closed");
        let dir = root.join("closed");
        std::fs::create_dir_all(&dir).expect("create worktree dir");
        let inner = register_synthetic(&dir);
        begin_close(&inner);
        let marker = dir.join("ran");

        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "printf ran > ran"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.current_dir(&dir);
        let err = match crate::runtime::process_group::start(&mut command) {
            Ok(_) => panic!("a process must not start in a closed worktree"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("being removed"),
            "the refusal must say the worktree is being removed: {err}"
        );
        assert!(!marker.exists(), "the refused command must not run");
        unregister_synthetic(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exactly_one_of_two_last_holders_waits_for_removal() {
        for round in 0..32 {
            let (_tmp, root) = canonical_temp_root("release-last");
            let dir = root.join("worktree");
            let inner = register_synthetic(&dir);
            let reservation = reserve_process_dir(&dir).expect("reserve the worktree");
            let worktree = Arc::new(Worktree {
                inner: Arc::clone(&inner),
                keep: AtomicBool::new(false),
            });
            let holders = [
                WorkDir::worktree(Arc::clone(&worktree)),
                WorkDir::worktree(Arc::clone(&worktree)),
            ];
            drop(worktree);

            let gate = Arc::new(AtomicUsize::new(0));
            let arrived = Arc::new(AtomicUsize::new(0));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            for holder in holders {
                let gate = Arc::clone(&gate);
                let arrived = Arc::clone(&arrived);
                let tx = tx.clone();
                tokio::spawn(async move {
                    arrived.fetch_add(1, Ordering::SeqCst);
                    while gate.load(Ordering::SeqCst) == 0 {
                        std::hint::spin_loop();
                    }
                    let mut release = std::pin::pin!(holder.release());
                    let mut cx = Context::from_waker(Waker::noop());
                    let waited = matches!(release.as_mut().poll(&mut cx), Poll::Pending);
                    let _ = tx.send(waited);
                });
            }
            while arrived.load(Ordering::SeqCst) < 2 {
                std::hint::spin_loop();
            }
            gate.store(1, Ordering::SeqCst);
            let first = rx.recv().await.expect("first release outcome");
            let second = rx.recv().await.expect("second release outcome");
            let waited = usize::from(first) + usize::from(second);

            let mut changed = inner.changed.subscribe();
            unregister_synthetic(&dir);
            drop(reservation);
            while !matches!(lock_state(&inner).phase, Phase::Removed | Phase::LeftBehind) {
                changed.changed().await.expect("removal notification");
            }
            assert_eq!(
                waited, 1,
                "round {round}: exactly one of the two last holders must wait for removal"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn ownerless_removal_does_not_block_the_runtime_and_retries_after_the_limit() {
        let (_tmp, root) = canonical_temp_root("ownerless");
        let dir = root.join("ownerless");
        std::fs::create_dir_all(&dir).expect("create worktree dir");
        let inner = register_synthetic(&dir);
        let worktree = Worktree {
            inner: Arc::clone(&inner),
            keep: AtomicBool::new(false),
        };
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "sleep 600"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.current_dir(&dir);
        let mut group = crate::runtime::process_group::start(&mut command).expect("start");

        let drop_started = Instant::now();
        drop(worktree);
        assert!(
            drop_started.elapsed() < Duration::from_millis(500),
            "dropping an ownerless worktree blocked the runtime thread for {:?}",
            drop_started.elapsed()
        );

        // The current-thread runtime stays responsive while the removal waits.
        tokio::time::timeout(Duration::from_secs(1), async {
            let task = tokio::spawn(async { 7 });
            assert_eq!(task.await.expect("task"), 7);
        })
        .await
        .expect("the runtime must not be blocked by the removal wait");

        let deadline = Instant::now() + Duration::from_secs(10);
        while lock_state(&inner).phase != Phase::LeftBehind {
            assert!(
                Instant::now() < deadline,
                "the removal never gave up at the stop limit"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            dir.exists(),
            "the worktree must stay while the process runs"
        );

        // Ending the process drops the last reservation, which retries the
        // removal once more.
        group.kill();
        let _ = group.wait().await.expect("wait for process");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if lock_state(&inner).phase == Phase::Removed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the removal was not retried after the last process ended"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !dir.exists(),
            "the retried removal must remove the worktree"
        );
        unregister_synthetic(&dir);
    }

    #[test]
    fn old_removal_does_not_touch_a_recreated_worktree() {
        let (_tmp, root) = canonical_temp_root("recreated");
        let dir = root.join("worktree");
        std::fs::create_dir_all(&dir).expect("create worktree dir");
        let keep = dir.join("keep.txt");
        std::fs::write(&keep, "new").expect("write file");
        let old = register_synthetic(&dir);
        lock_state(&old).phase = Phase::LeftBehind;
        let new = Arc::new(WorktreeInner {
            dir: dir.clone(),
            state: Mutex::new(WorktreeState {
                phase: Phase::Open,
                reservations: 0,
            }),
            changed: watch::channel(0).0,
            condvar: Condvar::new(),
            owner: Mutex::new(None),
            file_lock: Mutex::new(None),
        });
        lock_registry()
            .worktrees
            .insert(dir.clone(), Arc::clone(&new));

        remove_sync(&old, None);

        assert!(
            keep.exists(),
            "the old removal must not delete the directory of the new entry"
        );
        assert_eq!(lock_state(&old).phase, Phase::Removed);
        assert!(
            lock_registry()
                .worktrees
                .get(&dir)
                .is_some_and(|entry| Arc::ptr_eq(entry, &new)),
            "the new registry entry must stay"
        );
        unregister_synthetic(&dir);
    }

    #[test]
    fn a_worktree_whose_lock_cannot_be_read_is_not_deleted() {
        let (_temp, root) = canonical_temp_root("lock-unknown");
        // Git refuses to remove it, and its `.git` is no link to read.
        let dir = root.join("worktree");
        std::fs::create_dir_all(dir.join(".git")).expect("create unreadable .git");
        std::fs::write(dir.join("keep.txt"), "keep").expect("write file");

        let err = git_worktree_remove(&dir.to_string_lossy())
            .expect_err("an unknown lock must fail the removal");
        assert!(err.contains("cannot tell whether"), "{err}");
        assert!(dir.join("keep.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_inspected_is_a_failed_removal() {
        let (_tmp, root) = canonical_temp_root("unreadable");
        let blocker = root.join("file");
        std::fs::write(&blocker, "not a directory").expect("write blocker file");
        let dir = blocker.join("worktree");

        let direct = match git_worktree_remove(&dir.to_string_lossy()) {
            Ok(()) => panic!("a path that cannot be inspected must fail removal"),
            Err(error) => error,
        };
        assert!(
            direct.contains(&dir.display().to_string()),
            "the error must name the path: {direct}"
        );
        let removal = match remove_git_worktree(&dir) {
            Ok(()) => panic!("a path that cannot be inspected must fail removal"),
            Err(error) => error,
        };
        assert!(
            removal.contains(&dir.display().to_string()),
            "the error must name the path: {removal}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_git_removal_is_killed_at_the_limit_and_deletes_nothing() {
        if let Some(root) = std::env::var_os("FORGE_TEST_HANGING_GIT_ROOT") {
            let root = PathBuf::from(root);
            let dir = root.join("worktree");
            let marker = root.join("git-ran");
            std::fs::create_dir_all(&dir).expect("create worktree dir");
            std::fs::write(dir.join("keep.txt"), "keep").expect("write keep file");

            let start = Instant::now();
            let err = match git_worktree_remove_within(
                &dir.to_string_lossy(),
                Duration::from_millis(200),
            ) {
                Ok(()) => panic!("a hanging git removal must fail"),
                Err(err) => err,
            };
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "git removal was not killed at the limit: {:?}",
                start.elapsed()
            );
            assert!(err.contains("timed out"), "timeout must be reported: {err}");
            assert!(marker.exists(), "the fake git did not run");
            assert!(
                dir.join("keep.txt").exists(),
                "no directory may be deleted when git hangs"
            );
            return;
        }

        let tmp = tempfile::tempdir().expect("temp dir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonical temp root");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).expect("create bin dir");
        let marker = root.join("git-ran");
        let script = bin.join("git");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n: > '{}'\nexec sleep 60\n", marker.display()),
        )
        .expect("write fake git");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake git");
        }
        let mut path = std::ffi::OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let test_name = format!(
            "{}::a_hanging_git_removal_is_killed_at_the_limit_and_deletes_nothing",
            module_path!()
                .split_once("::")
                .map(|(_, rest)| rest)
                .unwrap_or(module_path!())
        );
        let output = Command::new(std::env::current_exe().expect("current exe"))
            .args(["--exact", &test_name, "--nocapture"])
            .env("PATH", path)
            .env("FORGE_TEST_HANGING_GIT_ROOT", &root)
            .output()
            .expect("run child test");
        assert!(
            output.status.success(),
            "child test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
