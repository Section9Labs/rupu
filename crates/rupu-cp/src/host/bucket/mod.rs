//! Bucket port — shared dead-drop storage for the multi-host pull transport (Slice 2b).
//!
//! [`Bucket`] is the abstract port; [`ObjectStoreBucket`] is the object_store-backed impl.
//! The key layout is:
//!
//! ```text
//! jobs/<run_id>.json          — job envelope (dispatched by CP)
//! jobs/<run_id>.claim         — claim marker (written atomically by the first node that picks up)
//! control/<run_id>/<seq:020>.json — control messages from CP to node, zero-padded seq
//! runs/<run_id>/<key>         — result objects uploaded by the node
//! runs/<run_id>/finished      — terminal status string written by the node
//! nodes/<worker_id>.json      — a pull worker's self-description (version + capabilities)
//! artifacts/<sha256>          — finding-artifact blobs a worker uploaded at run end
//! skills/<hash>.tar           — a shipped skill's archive, put by the CP (content-addressed)
//! ```

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub mod connector;
pub use connector::BucketHostConnector;
pub(crate) mod object_store_bucket;
pub use object_store_bucket::ObjectStoreBucket;
pub mod poller;
pub use poller::poll_bucket_run;

// ── control envelope ──────────────────────────────────────────────────────────

/// Control message written by the CP into `control/<run_id>/<seq:020>.json`
/// and consumed by the node agent (Task 6).
///
/// Both the connector (T3) and the node agent (T6) use this SAME type so
/// there is no wire-format drift between the two ends of the protocol.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlEnvelope {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ── worker self-description ───────────────────────────────────────────────────

/// What a pull worker (`rupu node pull`) writes to `nodes/<worker_id>.json`
/// at startup. The bucket transport has no handshake, so this is how the
/// connector learns which [`crate::node::protocol::RunSpec`] fields the
/// workers on this bucket will honour before it puts a job that needs one
/// (see [`BucketHostConnector`]'s `launch_agent`). A worker predating this
/// marker writes none.
///
/// Both ends use this SAME type, like [`ControlEnvelope`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerInfo {
    pub worker_id: String,
    pub rupu_version: String,
    /// Same vocabulary as the tunnel's `Hello.capabilities`, minus the
    /// tunnel-only entries
    /// ([`crate::node::protocol::bucket_worker_capabilities`]).
    #[serde(default)]
    pub capabilities: Vec<String>,
}

// ── error ─────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum BucketError {
    #[error("bucket io: {0}")]
    Io(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// An object is bigger than the cap the reader set. Retrying cannot help,
    /// unlike every `Io`.
    #[error("{key} exceeds {max} bytes")]
    TooLarge { key: String, max: u64 },
}

// ── port trait ────────────────────────────────────────────────────────────────

/// Abstract port for the bucket dead-drop transport.
///
/// Implementations must be `Send + Sync`; all methods are async.
#[async_trait]
pub trait Bucket: Send + Sync {
    /// Write the job envelope for `run_id` at `jobs/<run_id>.json`.
    async fn put_job(&self, run_id: &str, envelope: &[u8]) -> Result<(), BucketError>;

    /// List run_ids that have a `jobs/<run_id>.json` but NO `jobs/<run_id>.claim`.
    async fn list_jobs(&self) -> Result<Vec<String>, BucketError>;

    /// Atomically claim `run_id` for `worker` by writing `jobs/<run_id>.claim`
    /// with `PutMode::Create`.  Returns `Ok(true)` if this call won the race,
    /// `Ok(false)` if the object already existed (another node claimed it first).
    async fn claim_job(&self, run_id: &str, worker: &str) -> Result<bool, BucketError>;

    /// Fetch the job envelope at `jobs/<run_id>.json`.
    async fn get_job(&self, run_id: &str) -> Result<Vec<u8>, BucketError>;

    /// Write a control message at `control/<run_id>/<seq:020>.json`.
    async fn put_control(&self, run_id: &str, seq: u64, envelope: &[u8])
        -> Result<(), BucketError>;

    /// Return all control messages for `run_id`, sorted ascending by seq.
    async fn list_control(&self, run_id: &str) -> Result<Vec<(u64, Vec<u8>)>, BucketError>;

    /// Write a result object at `runs/<run_id>/<key>`.
    async fn put_result(&self, run_id: &str, key: &str, body: &[u8]) -> Result<(), BucketError>;

    /// Return all result objects for `run_id`, sorted ascending by key.
    async fn list_results(&self, run_id: &str) -> Result<Vec<(String, Vec<u8>)>, BucketError>;

    /// Write the terminal status string to `runs/<run_id>/finished`.
    async fn put_finished(&self, run_id: &str, status: &str) -> Result<(), BucketError>;

    /// Return the terminal status string for `run_id`, or `None` if the
    /// finished marker has not been written yet.
    async fn get_finished(&self, run_id: &str) -> Result<Option<String>, BucketError>;

    /// Lightweight connectivity probe — succeeds on a reachable bucket,
    /// returns `Err` on a misconfigured or unreachable one.
    async fn probe(&self) -> Result<(), BucketError>;

    /// Write `worker_id`'s [`WorkerInfo`] at `nodes/<worker_id>.json`,
    /// overwriting any previous one.
    async fn put_worker_info(&self, worker_id: &str, body: &[u8]) -> Result<(), BucketError>;

    /// Every worker self-description under `nodes/`, in key order. Empty when
    /// no worker has written one.
    async fn list_worker_info(&self) -> Result<Vec<Vec<u8>>, BucketError>;

    /// Whether `artifacts/<sha256>` exists.
    async fn artifact_exists(&self, sha256: &str) -> Result<bool, BucketError>;

    /// Upload the file at `src` to `artifacts/<sha256>` (streamed multipart).
    /// `src` is opened without ever blocking on it and must be a regular
    /// file; nothing is uploaded when it can't be read.
    async fn put_artifact_file(
        &self,
        sha256: &str,
        src: &std::path::Path,
    ) -> Result<(), BucketError>;

    /// Stream `artifacts/<sha256>` into `dest`, failing once MORE than
    /// `max_bytes` have arrived. `NotFound` when no worker uploaded it. On any
    /// error after `dest` was created it is left for the caller to remove.
    async fn get_artifact_to_file(
        &self,
        sha256: &str,
        dest: &std::path::Path,
        max_bytes: u64,
    ) -> Result<(), BucketError>;

    /// Write a shipped skill's archive at `skills/<hash>.tar`, only if absent:
    /// the key is its content hash, so an existing object is the same bytes
    /// and the call is `Ok`.
    async fn put_skill(&self, hash: &str, bytes: &[u8]) -> Result<(), BucketError>;

    /// Fetch `skills/<hash>.tar`. `NotFound` when absent; `TooLarge` when
    /// the object is over `max_bytes` (checked before any byte is read).
    async fn get_skill(&self, hash: &str, max_bytes: u64) -> Result<Vec<u8>, BucketError>;
}

// ── key-layout helpers ────────────────────────────────────────────────────────

/// `jobs/<run_id>.json`
pub(crate) fn key_job(run_id: &str) -> String {
    format!("jobs/{run_id}.json")
}

/// `jobs/<run_id>.claim`
pub(crate) fn key_claim(run_id: &str) -> String {
    format!("jobs/{run_id}.claim")
}

/// `control/<run_id>/<seq:020>.json`
pub(crate) fn key_control(run_id: &str, seq: u64) -> String {
    format!("control/{run_id}/{seq:020}.json")
}

/// Directory prefix for control messages of a run: `control/<run_id>/`
pub(crate) fn prefix_control(run_id: &str) -> String {
    format!("control/{run_id}/")
}

/// `runs/<run_id>/<key>`
pub(crate) fn key_result(run_id: &str, key: &str) -> String {
    format!("runs/{run_id}/{key}")
}

/// Directory prefix for result objects of a run: `runs/<run_id>/`
pub(crate) fn prefix_results(run_id: &str) -> String {
    format!("runs/{run_id}/")
}

/// `runs/<run_id>/finished`
pub(crate) fn key_finished(run_id: &str) -> String {
    format!("runs/{run_id}/finished")
}

/// `nodes/<worker_id>.json`
pub(crate) fn key_worker_info(worker_id: &str) -> String {
    format!("nodes/{worker_id}.json")
}

/// `artifacts/<sha256>`
pub(crate) fn key_artifact(sha256: &str) -> String {
    format!("artifacts/{sha256}")
}

/// `skills/<hash>.tar`
pub(crate) fn key_skill(hash: &str) -> String {
    format!("skills/{hash}.tar")
}
