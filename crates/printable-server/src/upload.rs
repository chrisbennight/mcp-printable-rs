//! Process-wide chunked-upload registry backing the streaming write tools.
//!
//! rmcp buffers each request body whole before dispatch, so a single-shot write
//! of a large base64 payload retains that whole payload per in-flight request —
//! an unbounded aggregate under concurrency. The streaming path caps every
//! request to one small chunk: `write_begin` opens a private staging file,
//! `write_chunk` appends a bounded decoded chunk to it (the base64 body never
//! arrives whole), and `write_commit` promotes the completed staging file into
//! the workspace through the same atomic path as a server-generated artifact.
//!
//! All open uploads share one leased staging directory, so an idle upload holds
//! no file descriptor of its own. Each upload removes itself once it has been
//! idle for the timeout; its staging file goes with its registry entry. The
//! registry is shared across all MCP sessions. Per-request chunks bound
//! transport memory; streamed artifacts use the configured workspace storage
//! budget.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

#[cfg(test)]
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use printable_workspace::{ArtifactMeta, ManagedScratch, Workspace};

use crate::error::ToolError;
use crate::tools::blocking;

/// Largest decoded payload a single request (`write_chunk` or single-shot
/// `write`) accepts. Bounds any one request's base64 body to ~4/3 of this, so a
/// burst of concurrent writes cannot buffer an unbounded aggregate before
/// dispatch; larger artifacts are streamed as a sequence of these chunks.
pub const CHUNK_MAX_DECODED: usize = 1024 * 1024;

/// An upload with no `begin`, `chunk` or `commit` for this long is removed.
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// One upload's mutable state. Guarded by an async mutex so a client's chunks
/// serialize (and `commit` waits for an in-flight chunk) without blocking other
/// uploads. `committed` fences a chunk that raced a `commit`: once the artifact
/// is published, a later chunk that already held the upload handle must fail
/// rather than append bytes the published artifact excludes.
struct UploadState {
    written: u64,
    last_activity: Instant,
    committed: bool,
}

/// One in-flight upload. Dropping it removes its staging file, whether the
/// upload was committed or reclaimed by the timeout. The last open upload also
/// releases the shared staging directory.
///
/// `state` is `Arc`-wrapped so its guard can be taken *owned* and moved into the
/// blocking append/commit job. `spawn_blocking` detaches: a guard held in the
/// async future would be dropped on cancellation while the append ran on,
/// letting a later chunk/commit interleave with the orphaned append. Owned into
/// the job, the guard — and the append and `written` update it protects —
/// release only when the job itself finishes.
struct Upload {
    staged: StagedFile,
    target: String,
    overwrite: bool,
    state: Arc<AsyncMutex<UploadState>>,
}

/// One file in a staging directory that several files share, so that a file
/// holds no descriptor of its own. Dropping it removes the file.
pub(crate) struct StagedFile {
    scratch: Arc<ManagedScratch>,
    name: String,
}

impl StagedFile {
    pub(crate) fn create(scratch: Arc<ManagedScratch>) -> Result<(Self, std::fs::File), ToolError> {
        let name = random_hex_id()?;
        let file = scratch.create_file(&name)?;
        Ok((Self { scratch, name }, file))
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.scratch.path().join(&self.name)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Err(error) = self.scratch.remove_file(&self.name) {
            tracing::warn!(%error, "a staging file could not be removed");
        }
    }
}

/// Process-wide registry of chunked uploads. The outer mutex guards the map;
/// each upload's own async mutex serializes that upload's chunks. The map is
/// `Arc`-wrapped so `commit` can drop its own registry entry *inside* the
/// detached blocking job — never in the cancellable async future before the
/// upload reaches that job — so a cancelled commit can never orphan the entry.
pub struct UploadRegistry {
    uploads: Arc<Mutex<HashMap<String, Arc<Upload>>>>,
    /// The staging directory shared by all open uploads, while there are any.
    scratch: Arc<AsyncMutex<Weak<ManagedScratch>>>,
}

impl UploadRegistry {
    pub fn new() -> Self {
        Self {
            uploads: Arc::new(Mutex::new(HashMap::new())),
            scratch: Arc::default(),
        }
    }

    /// Open a new upload for `target`, returning its opaque id. Rejects on an
    /// unconfined server and reserved internal destinations.
    pub async fn begin(
        &self,
        workspace: &Arc<Workspace>,
        target: String,
        overwrite: bool,
    ) -> Result<String, ToolError> {
        let workspace = Arc::clone(workspace);
        let mut shared = Arc::clone(&self.scratch).lock_owned().await;
        // Create the staging file off the async workers. The upload owns it
        // from the start, so a cancelled request leaves nothing behind.
        let upload = blocking(move || {
            // Validate every destination invariant before allocating staging or
            // a registry entry; commit repeats the checks. Only the cleaned-up
            // path is kept while the upload is open.
            let target = workspace.clean_public_mutation_path(&target)?;
            let scratch = match shared.upgrade() {
                Some(scratch) => scratch,
                None => {
                    let scratch = Arc::new(workspace.scratch(0, "chunked_upload")?);
                    *shared = Arc::downgrade(&scratch);
                    scratch
                }
            };
            let (staged, _) = StagedFile::create(scratch)?;
            Ok::<_, ToolError>(Arc::new(Upload {
                staged,
                target,
                overwrite,
                state: Arc::new(AsyncMutex::new(UploadState {
                    written: 0,
                    last_activity: Instant::now(),
                    committed: false,
                })),
            }))
        })
        .await?;

        let id = random_hex_id()?;
        let state = Arc::clone(&upload.state);
        self.uploads
            .lock()
            .expect("upload registry mutex poisoned")
            .insert(id.clone(), upload);
        tokio::spawn(remove_when_idle(
            Arc::downgrade(&self.uploads),
            id.clone(),
            state,
        ));
        Ok(id)
    }

    /// Append one decoded chunk to an open upload, returning the running total.
    /// Chunks for one upload are serialized; the configured workspace budget
    /// governs their cumulative storage.
    pub async fn chunk(&self, upload_id: &str, decoded: Vec<u8>) -> Result<u64, ToolError> {
        if decoded.len() > CHUNK_MAX_DECODED {
            return Err(ToolError::PayloadTooLarge(CHUNK_MAX_DECODED));
        }
        let upload = self.get(upload_id)?;
        // In tests, widen the window between the lookup and the lock so a
        // concurrent commit can be interleaved deterministically.
        #[cfg(test)]
        tokio::task::yield_now().await;
        // Serialize this upload's chunks with an OWNED guard moved into the
        // blocking job, so the guard, the append, and the `written` update all
        // release together only when the job finishes — a cancelled request
        // cannot orphan a half-applied append (see `Upload`).
        let guard = Arc::clone(&upload.state).lock_owned().await;
        // Move the guard *and* `upload` (which owns the staging file) into the
        // blocking job, so the guard, the append, the `written` update, and the
        // staging file all release together only when the job finishes — a
        // cancelled request can neither orphan a half-applied append nor drop the
        // staging file mid-write.
        blocking(move || {
            let mut state = guard;
            // A committed upload rejects further chunks: appending after the
            // artifact was published would add bytes it excludes.
            if state.committed {
                return Err(ToolError::UploadNotFound);
            }
            let new_total = state
                .written
                .checked_add(decoded.len() as u64)
                .ok_or_else(|| {
                    ToolError::Validation("upload size exceeds the runtime integer range".into())
                })?;
            // A prior append may have written a partial prefix before erroring
            // (write_all can write some bytes then fail), leaving the file longer
            // than `written`. Roll it back to the tracked length so it holds only
            // fully-appended chunks, then append this one.
            // A refused chunk can be retried, so it restarts the idle time too.
            state.last_activity = Instant::now();
            truncate(&upload.staged.path(), state.written)?;
            let _storage = upload.staged.scratch.admit_growth(decoded.len() as u64)?;
            append(&upload.staged.path(), &decoded)?;
            state.written = new_total;
            state.last_activity = Instant::now();
            Ok(new_total)
        })
        .await
    }

    /// Promote a completed upload's staging file into the workspace atomically,
    /// removing the registry entry on success. Waits for any in-flight chunk, then
    /// commits through the workspace's server-generated-artifact path (which
    /// enforces path confinement, storage admission, and overwrite/symlink rules).
    pub async fn commit(
        &self,
        upload_id: &str,
        workspace: &Arc<Workspace>,
    ) -> Result<ArtifactMeta, ToolError> {
        // Clone the handle *without* removing the registry entry, so the entry —
        // and the staging file it owns — is retained until the commit actually
        // runs. If this future is cancelled while awaiting the per-upload lock or
        // the workspace permit below, the registry still holds the upload: the
        // staged data survives and the caller can retry. The entry is dropped only
        // inside the detached blocking job, on success, so a cancelled commit can
        // never orphan it (either the job runs and removes it, or it never does).
        let upload = self.get(upload_id)?;
        let guard = Arc::clone(&upload.state).lock_owned().await;
        let ws = Arc::clone(workspace);
        let uploads = Arc::clone(&self.uploads);
        let id = upload_id.to_string();
        blocking(move || {
            let mut state = guard;
            // A prior commit already published this upload (its detached job may
            // have completed even after that request was cancelled): reject the
            // duplicate rather than committing twice.
            if state.committed {
                return Err(ToolError::UploadNotFound);
            }
            // Discard any bytes a prior append left after erroring mid-write, so
            // the committed artifact contains only complete chunks.
            truncate(&upload.staged.path(), state.written)?;
            let committed = ws.commit_generated_artifact(
                &upload.target,
                &upload.staged.path(),
                upload.overwrite,
            );
            // A failed commit can be retried for the full idle time.
            state.last_activity = Instant::now();
            let meta = committed?;
            // On success only: fence any racing chunk and drop the registry entry,
            // atomically with the commit in this detached job. On failure the entry
            // is kept so the caller can retry.
            state.committed = true;
            uploads
                .lock()
                .expect("upload registry mutex poisoned")
                .remove(&id);
            Ok(meta)
            // `upload` (and its staging file) drops here, after the source is read.
        })
        .await
    }

    /// Clone the `Arc` for an open upload, or report it unknown/expired.
    fn get(&self, upload_id: &str) -> Result<Arc<Upload>, ToolError> {
        self.uploads
            .lock()
            .expect("upload registry mutex poisoned")
            .get(upload_id)
            .cloned()
            .ok_or(ToolError::UploadNotFound)
    }
}

impl Default for UploadRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Remove the upload `id` once it has been idle for the timeout. Ends when the
/// upload is committed or the registry is gone.
async fn remove_when_idle(
    uploads: Weak<Mutex<HashMap<String, Arc<Upload>>>>,
    id: String,
    state: Arc<AsyncMutex<UploadState>>,
) {
    loop {
        // Waits for a running chunk or commit, which holds this lock.
        let guard = state.lock().await;
        let deadline = guard.last_activity + UPLOAD_IDLE_TIMEOUT;
        if Instant::now() < deadline {
            drop(guard);
            tokio::time::sleep_until(deadline).await;
            continue;
        }
        let Some(uploads) = uploads.upgrade() else {
            return;
        };
        let expired = {
            let mut map = uploads.lock().expect("upload registry mutex poisoned");
            match map.get(&id) {
                None => return,
                // A chunk or commit has looked the upload up and waits for its
                // state lock. Removing it now would lose that request's bytes.
                Some(upload) if Arc::strong_count(upload) > 1 => None,
                Some(_) => map.remove(&id),
            }
        };
        drop(guard);
        if let Some(upload) = expired {
            // Dropping the upload deletes its staging file.
            let _ = tokio::task::spawn_blocking(move || drop(upload)).await;
            return;
        }
        drop(uploads);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Append bytes to the staging file (`O_APPEND`). Durability is deferred to
/// commit, which fsyncs through the workspace's atomic write.
fn append(path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

/// Truncate the staging file to `len` bytes, discarding any trailing bytes a
/// prior partially-completed append left behind. `len` is the tracked `written`
/// count, which is never greater than the file (appends only grow it), so this
/// only ever shortens the file.
fn truncate(path: &Path, len: u64) -> Result<(), ToolError> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    Ok(())
}

/// A 128-bit random, hex-encoded identifier used for unguessable upload ids and
/// collision-resistant visual-render batch paths. Uses the same CSPRNG as the
/// workspace's temporary names.
pub(crate) fn random_hex_id() -> Result<String, ToolError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| ToolError::Io(std::io::Error::other(e.to_string())))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use printable_workspace::{MAX_TRANSFER_BYTES, WsError};

    #[tokio::test]
    async fn chunked_upload_exceeds_inline_transfer_size_and_honors_workspace_budget() {
        let root = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(root.path()), None).unwrap());
        let registry = UploadRegistry::new();
        let id = registry
            .begin(&ws, "large.stl".into(), false)
            .await
            .unwrap();
        for _ in 0..26 {
            registry
                .chunk(&id, vec![0; CHUNK_MAX_DECODED])
                .await
                .unwrap();
        }
        let artifact = registry.commit(&id, &ws).await.unwrap();
        assert!(artifact.size_bytes > MAX_TRANSFER_BYTES);
        ws.configure_storage_budget(Some(artifact.size_bytes + 8192))
            .unwrap();
        let id = registry
            .begin(&ws, "budget.stl".into(), false)
            .await
            .unwrap();
        registry.chunk(&id, b"complete".to_vec()).await.unwrap();
        let error = registry
            .chunk(&id, vec![0; CHUNK_MAX_DECODED])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ToolError::Workspace(WsError::StorageBudgetExceeded)
        ));
        assert_eq!(registry.get(&id).unwrap().state.lock().await.written, 8);
    }

    fn open_uploads(registry: &UploadRegistry) -> usize {
        registry.uploads.lock().unwrap().len()
    }

    #[tokio::test]
    async fn open_uploads_share_one_lease_that_ends_with_the_last_upload() {
        let root = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(root.path()), None).unwrap());
        let registry = UploadRegistry::new();
        let mut ids = Vec::new();
        for n in 0..50 {
            ids.push(
                registry
                    .begin(&ws, format!("{n}.stl"), false)
                    .await
                    .unwrap(),
            );
        }
        // One leased directory holds the descriptors for all of them.
        assert_eq!(ws.cleanup_preview().unwrap().len(), 1);
        assert_eq!(ws.cleanup_preview().unwrap()[0].state, "protected");
        for (n, id) in ids.iter().enumerate() {
            registry
                .chunk(id, n.to_string().into_bytes())
                .await
                .unwrap();
        }
        for (n, id) in ids.iter().enumerate() {
            registry.commit(id, &ws).await.unwrap();
            assert_eq!(
                ws.read_artifact(&format!("{n}.stl")).unwrap().1,
                n.to_string().into_bytes()
            );
        }
        assert!(ws.cleanup_preview().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_upload_is_removed_without_another_upload_starting() {
        let root = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(root.path()), None).unwrap());
        let registry = UploadRegistry::new();
        let id = registry.begin(&ws, "idle.stl".into(), false).await.unwrap();
        tokio::time::sleep(UPLOAD_IDLE_TIMEOUT - Duration::from_secs(10)).await;
        registry.chunk(&id, b"model".to_vec()).await.unwrap();
        // The chunk restarts the idle time.
        tokio::time::sleep(UPLOAD_IDLE_TIMEOUT - Duration::from_secs(10)).await;
        assert_eq!(open_uploads(&registry), 1);
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(open_uploads(&registry), 0);
        assert!(matches!(
            registry.chunk(&id, b"late".to_vec()).await,
            Err(ToolError::UploadNotFound)
        ));
        assert!(ws.cleanup_preview().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_commit_near_the_deadline_can_still_be_retried() {
        let root = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(root.path()), None).unwrap());
        ws.write_artifact("taken.stl", b"existing", false).unwrap();
        let registry = UploadRegistry::new();
        let id = registry
            .begin(&ws, "taken.stl".into(), false)
            .await
            .unwrap();
        registry.chunk(&id, b"model".to_vec()).await.unwrap();
        tokio::time::sleep(UPLOAD_IDLE_TIMEOUT - Duration::from_secs(10)).await;
        assert!(registry.commit(&id, &ws).await.is_err());
        tokio::time::sleep(Duration::from_secs(60)).await;
        std::fs::remove_file(root.path().join("taken.stl")).unwrap();
        registry.commit(&id, &ws).await.unwrap();
        assert_eq!(ws.read_artifact("taken.stl").unwrap().1, b"model");
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_upload_that_a_request_still_holds_is_kept() {
        let root = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(root.path()), None).unwrap());
        let registry = UploadRegistry::new();
        let id = registry.begin(&ws, "held.stl".into(), false).await.unwrap();
        let held = registry.get(&id).unwrap();
        tokio::time::sleep(UPLOAD_IDLE_TIMEOUT * 2).await;
        assert_eq!(open_uploads(&registry), 1);
        drop(held);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(open_uploads(&registry), 0);
    }

    #[tokio::test]
    async fn begin_rejects_reserved_job_state_before_allocating_an_upload() {
        let dir = TempDir::new().expect("workspace tempdir");
        let ws = Arc::new(Workspace::open(Some(dir.path()), None).expect("open workspace"));
        let reg = UploadRegistry::new();

        let error = reg
            .begin(&ws, ".printable/jobs/job/source.blend".to_string(), true)
            .await
            .expect_err("reserved destination must fail at begin");
        assert!(
            matches!(error, ToolError::Workspace(WsError::ReservedPath)),
            "got {error:?}"
        );
        assert!(
            reg.uploads.lock().expect("upload registry").is_empty(),
            "rejected destination must not consume registry capacity"
        );
    }

    #[tokio::test]
    async fn begin_keeps_only_a_clean_path_the_file_system_accepts() {
        let dir = TempDir::new().unwrap();
        let ws = Arc::new(Workspace::open(Some(dir.path()), None).unwrap());
        let reg = UploadRegistry::new();
        let padded = format!("new{}x/../part.stl", "/".repeat(1024 * 1024));
        let id = reg.begin(&ws, padded, false).await.unwrap();
        assert_eq!(reg.get(&id).unwrap().target, "new/part.stl");
        reg.chunk(&id, b"model".to_vec()).await.unwrap();
        reg.commit(&id, &ws).await.unwrap();
        assert_eq!(ws.read_artifact("new/part.stl").unwrap().1, b"model");
        for long in [
            format!("{}part.stl", "a/".repeat(5000)),
            format!("missing/{}.stl", "a".repeat(300)),
        ] {
            let error = reg.begin(&ws, long, false).await.unwrap_err();
            assert!(
                error.to_string().to_lowercase().contains("name too long"),
                "{error}"
            );
        }
        assert!(reg.uploads.lock().unwrap().is_empty());
        assert!(ws.cleanup_preview().unwrap().is_empty());
    }

    #[tokio::test]
    async fn chunk_racing_commit_fails_loudly_without_silent_loss() {
        let dir = TempDir::new().expect("workspace tempdir");
        let ws = Arc::new(Workspace::open(Some(dir.path()), None).expect("open workspace"));
        let reg = Arc::new(UploadRegistry::new());

        let id = reg
            .begin(&ws, "race.stl".to_string(), false)
            .await
            .expect("begin");
        reg.chunk(&id, b"first".to_vec())
            .await
            .expect("first chunk");

        // A late chunk that loses the race with commit. The cfg(test) yield in
        // `chunk` parks it right after the registry lookup, so `commit` below
        // runs to completion (removing the id and publishing "first") before the
        // chunk acquires the state lock.
        let reg2 = Arc::clone(&reg);
        let id2 = id.clone();
        let late = tokio::spawn(async move { reg2.chunk(&id2, b"late".to_vec()).await });

        // Let the spawned chunk reach its yield (after the lookup, before lock).
        tokio::task::yield_now().await;

        let meta = reg.commit(&id, &ws).await.expect("commit");
        assert_eq!(
            meta.size_bytes,
            b"first".len() as u64,
            "commit publishes only the pre-commit bytes"
        );

        // The racing chunk fails loudly rather than silently appending after the
        // artifact was published.
        let late_result = late.await.expect("join late chunk");
        assert!(
            matches!(late_result, Err(ToolError::UploadNotFound)),
            "a post-commit chunk must fail, got {late_result:?}"
        );

        // The committed artifact is exactly the pre-commit content.
        let (_, bytes) = ws
            .read_artifact("race.stl")
            .expect("read committed artifact");
        assert_eq!(
            bytes, b"first",
            "no post-commit bytes leaked into the artifact"
        );
    }

    #[tokio::test]
    async fn commit_does_not_consume_the_upload_until_it_succeeds() {
        // `commit` clones the entry (never removes it up front) and drops it only
        // inside the blocking job on success. So a commit that fails — here a
        // no-overwrite conflict — must leave the upload staged and usable, which is
        // also what protects a cancelled commit from discarding staged data. A
        // reversion to remove-before-commit would strand the upload on failure.
        let dir = TempDir::new().expect("workspace tempdir");
        let ws = Arc::new(Workspace::open(Some(dir.path()), None).expect("open workspace"));
        let reg = Arc::new(UploadRegistry::new());

        // Occupy the target so a no-overwrite commit conflicts.
        ws.write_artifact("taken.stl", b"existing", false)
            .expect("seed the target");

        let id = reg
            .begin(&ws, "taken.stl".to_string(), false)
            .await
            .expect("begin");
        reg.chunk(&id, b"data".to_vec()).await.expect("chunk");

        let err = reg
            .commit(&id, &ws)
            .await
            .expect_err("commit conflicts with the existing target");
        assert!(
            matches!(err, ToolError::Workspace(WsError::AlreadyExists(_))),
            "got {err:?}"
        );

        // The upload survived the failed commit: it is still registered and can
        // still be appended to (a reversion to remove-before-commit would have
        // discarded it, and this chunk would fail UploadNotFound).
        let total = reg
            .chunk(&id, b"more".to_vec())
            .await
            .expect("upload retained after a failed commit");
        assert_eq!(total, b"datamore".len() as u64);
    }

    #[tokio::test]
    async fn stray_bytes_from_a_partial_append_are_truncated_before_reuse() {
        // A partial (errored) append can leave bytes in the staging file that the
        // tracked `written` count excludes. The next chunk and commit must roll
        // the file back to `written` first, so those stray bytes never reach the
        // committed artifact.
        let dir = TempDir::new().expect("workspace tempdir");
        let ws = Arc::new(Workspace::open(Some(dir.path()), None).expect("open workspace"));
        let reg = Arc::new(UploadRegistry::new());

        let id = reg
            .begin(&ws, "heal.stl".to_string(), false)
            .await
            .expect("begin");
        reg.chunk(&id, b"good".to_vec()).await.expect("chunk"); // written = 4

        // Simulate a prior chunk whose append wrote a prefix then errored: extra
        // bytes are in the staging file but not reflected in `written`.
        let staging = {
            let map = reg.uploads.lock().expect("map");
            map.get(&id).expect("upload present").staged.path()
        };
        append(&staging, b"XX").expect("inject stray bytes");

        // The next chunk truncates the stray bytes (back to `written`) before it
        // appends, and commit publishes only complete chunks.
        reg.chunk(&id, b"next".to_vec()).await.expect("next chunk");
        let meta = reg.commit(&id, &ws).await.expect("commit");
        assert_eq!(meta.size_bytes, b"goodnext".len() as u64);

        let (_, bytes) = ws.read_artifact("heal.stl").expect("read committed");
        assert_eq!(
            bytes, b"goodnext",
            "stray partial-append bytes must not reach the artifact"
        );
    }
}
