//! File transfer: path sanitisation, receiving into a sandbox, and sending.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tandem_proto::input::InputEvent;
use tandem_proto::message::{DropTarget, FileEntry, FileOffer, Message};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tokio::time::Duration;

use crate::state::{clean_text, SharedState, TransferInfo};

/// Size of one file chunk on the wire.
pub const FILE_CHUNK: usize = 32 * 1024;

/// How long an offered transfer waits for `FileAccept` before giving up.
///
/// A rejected or unanswered offer must never stream data: the receiver has not
/// allocated disk space for it and a 2 GiB send would be pure waste.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a sender waits for the receiver's `FileResult` after `FileDone`.
///
/// The receiver only answers after it has verified the sizes and renamed the
/// `.part` files, so this covers disk work on the other machine. Without the
/// wait the card turned "done" the moment the last byte left this side, even
/// when the receiver could not finish writing it.
pub const RESULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Outbound transfers allowed to run at once per session.
///
/// Beyond this the user gets a clear error instead of N detached tasks each
/// pulling multi-gigabyte files through the same socket.
pub const MAX_CONCURRENT_SENDS: usize = 3;

/// Verdict for an offered transfer.
#[derive(Debug, Clone)]
pub enum OfferVerdict {
    /// The receiver will take the chunks.
    Accepted,
    /// The receiver refused; the reason is shown in the transfer card.
    Rejected(String),
}

/// Offers waiting for `FileAccept`/`FileReject`, keyed by transfer id.
///
/// One map per session: transfer ids restart at 1 on every connection, so a
/// stale accept from a previous session must never resolve a new transfer.
pub type PendingAccepts = Arc<Mutex<HashMap<u64, oneshot::Sender<OfferVerdict>>>>;

/// Create an empty verdict map for a session.
pub fn pending_accepts() -> PendingAccepts {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Sender-side receivers waiting for the peer's `FileResult`, keyed by id.
///
/// One map per session: ids restart at 1 on every connection, so a stale
/// verdict from a previous session must never resolve a new transfer.
pub type PendingResults = Arc<Mutex<HashMap<u64, oneshot::Sender<(bool, String)>>>>;

/// Create an empty result map for a session.
pub fn pending_results() -> PendingResults {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Owns one `PendingResults` entry and removes it when the send task ends.
///
/// A `oneshot::Sender` left in the map lives until the session ends, so every
/// early return of [`send_files`] (a failed `File::open`/`read`, a size
/// mismatch, a timeout) must drop it. Doing that in `Drop` covers the paths
/// that exist today and the ones added later; an entry already consumed by the
/// session's `FileResult` handler disappears the same way.
struct ResultSlot {
    results: PendingResults,
    transfer_id: u64,
}

impl ResultSlot {
    /// Register `waiter` for `transfer_id` and return the guard that owns it.
    fn register(
        results: PendingResults,
        transfer_id: u64,
        waiter: oneshot::Sender<(bool, String)>,
    ) -> Self {
        results.lock().insert(transfer_id, waiter);
        Self {
            results,
            transfer_id,
        }
    }
}

impl Drop for ResultSlot {
    fn drop(&mut self) {
        self.results.lock().remove(&self.transfer_id);
    }
}

/// Outbound work for a session writer.
#[derive(Debug)]
pub enum Outbound {
    /// A control/bulk message.
    Message(Message),
    /// A batch of input events (highest priority).
    Input(Vec<InputEvent>),
}

/// Reserved DOS device names (case-insensitive, extension ignored).
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6",
    "LPT7", "LPT8", "LPT9",
];

/// Sanitise a peer-supplied relative path.
///
/// Returns a `/`-separated path that is safe to join under the transfer root.
pub fn sanitize_relative(input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Err("empty path".to_string());
    }
    if input.len() > 200 {
        return Err("path is too long".to_string());
    }
    let normalized = input.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err("absolute paths are not allowed".to_string());
    }
    if normalized.as_bytes().get(1) == Some(&b':') {
        return Err("drive-qualified paths are not allowed".to_string());
    }

    let mut parts = Vec::new();
    for component in normalized.split('/') {
        if component.is_empty() {
            return Err("empty path component".to_string());
        }
        if component == "." || component == ".." {
            return Err("path traversal is not allowed".to_string());
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err("path component ends with a dot or space".to_string());
        }
        if component
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err("path component contains an illegal character".to_string());
        }
        let stem = component
            .split('.')
            .next()
            .unwrap_or(component)
            .trim_end_matches([' ', '.']);
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            return Err(format!("reserved Windows name: {component}"));
        }
        parts.push(component);
    }
    Ok(parts.join("/"))
}

fn sanitize_peer(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    if out.is_empty() {
        out.push_str("peer");
    }
    out
}

/// Limits for an incoming transfer.
#[derive(Debug, Clone, Copy)]
pub struct TransferLimits {
    /// Maximum number of files.
    pub max_files: usize,
    /// Maximum total bytes.
    pub max_total_bytes: u64,
}

/// One file within an incoming transfer.
#[derive(Debug)]
struct IncomingFile {
    relative: String,
    size: u64,
    written: u64,
    part_path: PathBuf,
    final_path: PathBuf,
}

/// Active incoming transfer.
#[derive(Debug)]
pub struct IncomingTransfer {
    /// Transfer id from the offer.
    pub transfer_id: u64,
    /// Root directory for this transfer.
    pub root: PathBuf,
    files: Vec<IncomingFile>,
    total_bytes: u64,
    max_total_bytes: u64,
    written: u64,
    active: Option<(u16, std::fs::File)>,
    completed: bool,
    last_activity: std::time::Instant,
    set_clipboard: bool,
    drop_target: Option<DropTarget>,
}

impl IncomingTransfer {
    /// Validate an offer and create the destination directory.
    pub fn new(
        offer: &FileOffer,
        base_dir: &Path,
        peer_name: &str,
        limits: TransferLimits,
    ) -> Result<Self, String> {
        if offer.files.is_empty() {
            return Err("offer contains no files".to_string());
        }
        if offer.files.len() > limits.max_files {
            return Err(format!(
                "too many files: {} (limit {})",
                offer.files.len(),
                limits.max_files
            ));
        }
        let total = offer
            .files
            .iter()
            .try_fold(0u64, |acc, file| acc.checked_add(file.size))
            .ok_or_else(|| "offer size overflow".to_string())?;
        if total != offer.total_bytes {
            return Err("offer total does not match file sizes".to_string());
        }
        if offer
            .files
            .iter()
            .any(|file| file.size > limits.max_total_bytes)
        {
            return Err("a file exceeds the transfer size limit".to_string());
        }
        if total > limits.max_total_bytes {
            return Err(format!(
                "transfer too large: {total} bytes (limit {})",
                limits.max_total_bytes
            ));
        }

        let mut seen = HashSet::new();
        let mut files = Vec::with_capacity(offer.files.len());
        for entry in &offer.files {
            let relative = sanitize_relative(&entry.relative_path)?;
            if !seen.insert(relative.clone()) {
                return Err(format!("duplicate path in offer: {relative}"));
            }
            files.push(IncomingFile {
                relative,
                size: entry.size,
                written: 0,
                part_path: PathBuf::new(),
                final_path: PathBuf::new(),
            });
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // A nonce makes the directory unique even when a retry lands in the
        // same second and the peer restarts its transfer ids at 1.
        let nonce: u32 = rand::random();
        let root = base_dir.join(format!(
            "{}-{}-{}-{:08x}",
            sanitize_peer(peer_name),
            stamp,
            offer.transfer_id,
            nonce
        ));
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("cannot create transfer directory: {e}"))?;

        for file in &mut files {
            let full = root.join(&file.relative);
            file.final_path = full.clone();
            file.part_path = full.with_file_name(format!(
                "{}.part",
                full.file_name().and_then(|n| n.to_str()).unwrap_or("file")
            ));
            if !file.final_path.starts_with(&root) || !file.part_path.starts_with(&root) {
                return Err("path escapes the transfer directory".to_string());
            }
        }

        Ok(Self {
            transfer_id: offer.transfer_id,
            root,
            files,
            total_bytes: total,
            max_total_bytes: limits.max_total_bytes,
            written: 0,
            active: None,
            completed: false,
            last_activity: std::time::Instant::now(),
            set_clipboard: offer.set_clipboard,
            drop_target: offer.drop,
        })
    }

    /// Number of files in the transfer.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Bytes written so far.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Absolute paths of the fully written files (valid after `finish`).
    pub fn final_paths(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .map(|file| file.final_path.clone())
            .collect()
    }

    /// Whether the receiver should put the saved files on the clipboard.
    pub fn set_clipboard(&self) -> bool {
        self.set_clipboard
    }

    /// Where a completed drag should be dropped, if this was a drag transfer.
    pub fn drop_target(&self) -> Option<DropTarget> {
        self.drop_target
    }

    /// Total bytes.
    pub fn total(&self) -> u64 {
        self.total_bytes
    }

    /// Append a chunk. Chunks must arrive in order within a file.
    pub fn write_chunk(&mut self, index: u16, offset: u64, data: &[u8]) -> Result<(), String> {
        let index_usize = index as usize;
        if index_usize >= self.files.len() {
            return Err("file index out of range".to_string());
        }

        if self.active.as_ref().map(|(i, _)| *i) != Some(index) {
            self.close_active()?;
            let file = &self.files[index_usize];
            if let Some(parent) = file.part_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create directory: {e}"))?;
            }
            let handle = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file.part_path)
                .map_err(|e| format!("cannot create {}: {e}", file.part_path.display()))?;
            self.active = Some((index, handle));
        }

        let file = &self.files[index_usize];
        if offset != file.written {
            return Err(format!(
                "file chunk out of order: got {offset}, expected {}",
                file.written
            ));
        }
        if file.written + data.len() as u64 > file.size {
            return Err("file chunk exceeds declared size".to_string());
        }
        if self.written.saturating_add(data.len() as u64) > self.max_total_bytes {
            return Err("transfer exceeds the configured size limit".to_string());
        }

        let (_, handle) = self.active.as_mut().expect("opened above");
        handle
            .write_all(data)
            .map_err(|e| format!("write failed: {e}"))?;
        self.files[index_usize].written += data.len() as u64;
        self.written += data.len() as u64;
        self.last_activity = std::time::Instant::now();
        Ok(())
    }

    /// A transfer that receives no chunk for this long is abandoned.
    pub fn is_stale(&self, timeout: std::time::Duration) -> bool {
        self.last_activity.elapsed() > timeout
    }

    fn close_active(&mut self) -> Result<(), String> {
        if let Some((_, mut handle)) = self.active.take() {
            handle.flush().map_err(|e| format!("flush failed: {e}"))?;
        }
        Ok(())
    }

    /// Finish the transfer, verifying sizes and renaming `.part` files.
    pub fn finish(mut self) -> Result<PathBuf, String> {
        self.close_active()?;
        for file in &self.files {
            if file.written != file.size {
                return Err(format!(
                    "incomplete file {}: {} of {} bytes",
                    file.relative, file.written, file.size
                ));
            }
            if file.final_path.exists() {
                return Err(format!(
                    "refusing to overwrite {}",
                    file.final_path.display()
                ));
            }
        }
        // Rename one by one, rolling back on failure: a user must never get an
        // unexplained half-set of files.
        let mut renamed: Vec<PathBuf> = Vec::new();
        for file in &self.files {
            match std::fs::rename(&file.part_path, &file.final_path) {
                Ok(()) => renamed.push(file.final_path.clone()),
                Err(error) => {
                    for path in &renamed {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(format!("cannot finalise {}: {error}", file.relative));
                }
            }
        }
        self.completed = true;
        Ok(self.root.clone())
    }

    /// Remove partial files and the transfer directory.
    pub fn abort(mut self) {
        self.active = None;
        self.completed = true;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Drop for IncomingTransfer {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.active = None;
        for file in &self.files {
            let _ = std::fs::remove_file(&file.part_path);
        }
    }
}

/// Walk the user-supplied paths and build a transfer manifest.
///
/// Directories are included recursively; symlinks are skipped. Returns the
/// manifest and the absolute paths in the same order.
pub fn collect_files(
    inputs: &[PathBuf],
    limits: TransferLimits,
) -> Result<(Vec<FileEntry>, Vec<PathBuf>), String> {
    let mut entries = Vec::new();
    let mut absolute = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0u64;

    for input in inputs {
        let metadata = std::fs::symlink_metadata(input)
            .map_err(|e| format!("cannot read {}: {e}", input.display()))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() {
            let name = input
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("invalid file name: {}", input.display()))?;
            push_file(
                input,
                name.to_string(),
                metadata.len(),
                &mut entries,
                &mut absolute,
                &mut seen,
                &mut total,
                limits,
            )?;
        } else if metadata.is_dir() {
            let base_name = input
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("folder")
                .to_string();
            collect_dir(
                input,
                &base_name,
                &mut entries,
                &mut absolute,
                &mut seen,
                &mut total,
                limits,
            )?;
        }
    }

    if entries.is_empty() {
        return Err("nothing to send".to_string());
    }
    Ok((entries, absolute))
}

#[allow(clippy::too_many_arguments)]
fn collect_dir(
    dir: &Path,
    prefix: &str,
    entries: &mut Vec<FileEntry>,
    absolute: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    total: &mut u64,
    limits: TransferLimits,
) -> Result<(), String> {
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    children.sort();
    for child in children {
        let metadata = std::fs::symlink_metadata(&child)
            .map_err(|e| format!("cannot stat {}: {e}", child.display()))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let name = child
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("invalid name in {}", dir.display()))?;
        let relative = format!("{prefix}/{name}");
        if metadata.is_dir() {
            collect_dir(&child, &relative, entries, absolute, seen, total, limits)?;
        } else if metadata.is_file() {
            push_file(
                &child,
                relative,
                metadata.len(),
                entries,
                absolute,
                seen,
                total,
                limits,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_file(
    absolute_path: &Path,
    relative: String,
    size: u64,
    entries: &mut Vec<FileEntry>,
    absolute: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    total: &mut u64,
    limits: TransferLimits,
) -> Result<(), String> {
    let relative = sanitize_relative(&relative)?;
    if !seen.insert(relative.clone()) {
        return Err(format!("duplicate file name: {relative}"));
    }
    if entries.len() >= limits.max_files {
        return Err(format!("too many files (limit {})", limits.max_files));
    }
    *total = total.saturating_add(size);
    if *total > limits.max_total_bytes {
        return Err("transfer exceeds the size limit".to_string());
    }
    entries.push(FileEntry {
        relative_path: relative,
        size,
    });
    absolute.push(absolute_path.to_path_buf());
    Ok(())
}

/// Stream a prepared manifest through the session's outbound queue.
///
/// The offer is sent first and no byte follows until the receiver answers with
/// `FileAccept`; `FileReject`, a closed session or a 10 s timeout cancels the
/// send and marks the transfer failed. `drop` is set for a drag transfer: the
/// receiver posts `WM_DROPFILES` there after the last file is written.
///
/// After `FileDone` the task waits up to [`RESULT_TIMEOUT`] for the receiver's
/// `FileResult`. The transfer is only "done" when the receiver reports that it
/// verified and saved the files; a timeout or an `ok: false` verdict is a
/// failure with the peer's reason on the card.
#[allow(clippy::too_many_arguments)]
pub async fn send_files(
    out: Sender<Outbound>,
    state: SharedState,
    accepts: PendingAccepts,
    results: PendingResults,
    transfer_id: u64,
    files: Vec<FileEntry>,
    paths: Vec<PathBuf>,
    set_clipboard: bool,
    drop: Option<DropTarget>,
) -> Result<(), String> {
    let total: u64 = files.iter().map(|f| f.size).sum();
    state.write().upsert_transfer(TransferInfo {
        id: transfer_id,
        direction: "send",
        files: files.len(),
        total_bytes: total,
        transferred: 0,
        status: "pending",
        detail: "ждём подтверждения получателя".to_string(),
    });

    // Register both waiters before the offer goes out: the receiver can answer
    // immediately, and a refusal in the middle of the stream must not be lost
    // either. The guard removes the result entry on every exit path, a disk
    // error on open/read included, so a series of failed sends cannot grow the
    // map for the lifetime of the session.
    let (verdict_tx, verdict_rx) = oneshot::channel();
    accepts.lock().insert(transfer_id, verdict_tx);
    let (result_tx, mut result_rx) = oneshot::channel();
    let _result_slot = ResultSlot::register(results, transfer_id, result_tx);

    let offer = Message::FileOffer(FileOffer::new(
        transfer_id,
        files.clone(),
        total,
        set_clipboard,
        drop,
    ));
    if out.send(Outbound::Message(offer)).await.is_err() {
        accepts.lock().remove(&transfer_id);
        mark_failed(
            &state,
            transfer_id,
            "session closed before the offer was sent",
        );
        return Err("session closed".to_string());
    }

    let verdict = match tokio::time::timeout(ACCEPT_TIMEOUT, verdict_rx).await {
        Ok(Ok(OfferVerdict::Accepted)) => OfferVerdict::Accepted,
        Ok(Ok(OfferVerdict::Rejected(reason))) => {
            mark_failed(
                &state,
                transfer_id,
                &format!("получатель отклонил передачу: {reason}"),
            );
            return Err(format!("transfer rejected: {reason}"));
        }
        Ok(Err(_)) => {
            // The session dropped the map (disconnect/bye).
            mark_failed(
                &state,
                transfer_id,
                "session closed before the transfer was accepted",
            );
            return Err("session closed".to_string());
        }
        Err(_) => {
            accepts.lock().remove(&transfer_id);
            mark_failed(
                &state,
                transfer_id,
                "получатель не подтвердил передачу; данные не отправлялись",
            );
            return Err("offer was not accepted in time".to_string());
        }
    };
    debug_assert!(matches!(verdict, OfferVerdict::Accepted));

    if let Some(transfer) = state.write().transfer_mut("send", transfer_id) {
        transfer.status = "active";
        transfer.detail = String::new();
    }

    let mut sent = 0u64;
    for (index, (entry, path)) in files.iter().zip(paths.iter()).enumerate() {
        // The file was in the manifest `collect_files` built, but it can be
        // gone or unreadable by now. Fail the card here instead of returning
        // a bare error, so the transfer does not stay `active` while the
        // result guard quietly cleans up.
        let mut file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) => {
                let detail = format!("cannot open {}: {error}", path.display());
                mark_failed(&state, transfer_id, &detail);
                return Err(detail);
            }
        };
        let mut offset = 0u64;
        let mut buffer = vec![0u8; FILE_CHUNK];
        loop {
            let read = match file.read(&mut buffer).await {
                Ok(read) => read,
                Err(error) => {
                    let detail = format!("read failed: {error}");
                    mark_failed(&state, transfer_id, &detail);
                    return Err(detail);
                }
            };
            if read == 0 {
                break;
            }
            offset += read as u64;
            if offset > entry.size {
                mark_failed(&state, transfer_id, "file changed while sending");
                return Err("file changed while sending".to_string());
            }
            let message = Message::FileChunk {
                transfer_id,
                file_index: index as u16,
                offset: offset - read as u64,
                data: buffer[..read].to_vec(),
            };
            if out.send(Outbound::Message(message)).await.is_err() {
                mark_failed(&state, transfer_id, "session closed during the transfer");
                return Err("session closed".to_string());
            }
            sent += read as u64;
            if let Some(transfer) = state.write().transfer_mut("send", transfer_id) {
                transfer.transferred = sent;
            }

            // A receiver can refuse mid-stream (a chunk it cannot write). Stop
            // streaming into a transfer it has already discarded, instead of
            // finishing a transfer the peer threw away.
            match result_rx.try_recv() {
                Ok((false, message)) => {
                    mark_failed(
                        &state,
                        transfer_id,
                        &format!("получатель не сохранил файлы: {message}"),
                    );
                    return Err(format!("receiver rejected the transfer: {message}"));
                }
                Ok((true, _)) => {}
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    mark_failed(
                        &state,
                        transfer_id,
                        "session closed before the receiver confirmed the files",
                    );
                    return Err("session closed".to_string());
                }
            }
        }
        if offset != entry.size {
            mark_failed(&state, transfer_id, "file changed while sending");
            return Err(format!(
                "file changed while sending: {}",
                entry.relative_path
            ));
        }
    }

    // The waiter is already registered; a `FileResult` may even have arrived
    // between the last chunk and this message.
    if out
        .send(Outbound::Message(Message::FileDone { transfer_id }))
        .await
        .is_err()
    {
        mark_failed(
            &state,
            transfer_id,
            "session closed before the receiver confirmed the files",
        );
        return Err("session closed".to_string());
    }

    // The last byte leaving is not a finished transfer. Only the receiver can
    // say that the files were verified and saved.
    match tokio::time::timeout(RESULT_TIMEOUT, result_rx).await {
        Ok(Ok((true, _))) => {}
        Ok(Ok((false, message))) => {
            mark_failed(
                &state,
                transfer_id,
                &format!("получатель не сохранил файлы: {message}"),
            );
            return Err(format!("receiver rejected the transfer: {message}"));
        }
        Ok(Err(_)) => {
            // The session dropped its result map (disconnect/bye).
            mark_failed(
                &state,
                transfer_id,
                "session closed before the receiver confirmed the files",
            );
            return Err("session closed".to_string());
        }
        Err(_) => {
            mark_failed(
                &state,
                transfer_id,
                "получатель не подтвердил запись файлов; проверьте папку передач на другом ПК",
            );
            return Err("receiver did not confirm the files in time".to_string());
        }
    }

    if let Some(transfer) = state.write().transfer_mut("send", transfer_id) {
        transfer.status = "done";
        transfer.detail = format!("{sent} bytes in {} files", files.len());
    }
    Ok(())
}

fn mark_failed(state: &SharedState, transfer_id: u64, detail: &str) {
    if let Some(transfer) = state.write().transfer_mut("send", transfer_id) {
        transfer.status = "failed";
        // The detail can carry the receiver's reason, which is peer text: the
        // card must not gain a newline or an escape sequence from it.
        transfer.detail = clean_text(detail);
    }
}

/// Mark a send failed from the task that called [`send_files`].
///
/// [`send_files`] already writes a user-facing reason before returning the
/// error, so the caller must not replace it with the shorter English error
/// string: the card is what the user reads.
pub(crate) fn mark_send_failed(state: &SharedState, transfer_id: u64, fallback: &str) {
    if let Some(transfer) = state.write().transfer_mut("send", transfer_id) {
        let explained = transfer.status == "failed" && !transfer.detail.is_empty();
        transfer.status = "failed";
        if !explained {
            transfer.detail = fallback.to_string();
        }
    }
}

/// Helper used by tests and diagnostics.
pub fn describe_transfer(offer: &FileOffer) -> String {
    format!(
        "{} files, {} bytes (id {})",
        offer.files.len(),
        offer.total_bytes,
        offer.transfer_id
    )
}

/// Timestamp helper for transfer folders.
pub fn transfer_stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    #[test]
    fn sanitizer_accepts_nested_paths() {
        assert_eq!(
            sanitize_relative("docs/readme.txt").unwrap(),
            "docs/readme.txt"
        );
        assert_eq!(
            sanitize_relative("docs\\windows\\a.txt").unwrap(),
            "docs/windows/a.txt"
        );
    }

    #[test]
    fn sanitizer_rejects_attacks() {
        for bad in [
            "../secret",
            "docs/../../secret",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "C:/Windows/win.ini",
            "file.txt:stream",
            "CON",
            "nul.txt",
            "file.",
            "file ",
            "a//b",
            "",
        ] {
            assert!(sanitize_relative(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn incoming_transfer_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let offer = FileOffer::new(
            7,
            vec![
                FileEntry {
                    relative_path: "a.txt".to_string(),
                    size: 5,
                },
                FileEntry {
                    relative_path: "nested/b.bin".to_string(),
                    size: 3,
                },
            ],
            8,
            false,
            None,
        );
        let mut incoming = IncomingTransfer::new(
            &offer,
            dir.path(),
            "DESKTOP-TEST",
            TransferLimits {
                max_files: 10,
                max_total_bytes: 1024,
            },
        )
        .unwrap();
        incoming.write_chunk(0, 0, b"hello").unwrap();
        incoming.write_chunk(1, 0, b"\x01\x02\x03").unwrap();
        let root = incoming.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(std::fs::read(root.join("nested/b.bin")).unwrap().len(), 3);
    }

    #[test]
    fn incoming_rejects_traversal_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let bad = FileOffer::new(
            1,
            vec![FileEntry {
                relative_path: "../evil".to_string(),
                size: 1,
            }],
            1,
            false,
            None,
        );
        assert!(IncomingTransfer::new(
            &bad,
            dir.path(),
            "peer",
            TransferLimits {
                max_files: 10,
                max_total_bytes: 1024,
            }
        )
        .is_err());

        let big = FileOffer::new(
            2,
            vec![FileEntry {
                relative_path: "a".to_string(),
                size: 2048,
            }],
            2048,
            false,
            None,
        );
        assert!(IncomingTransfer::new(
            &big,
            dir.path(),
            "peer",
            TransferLimits {
                max_files: 10,
                max_total_bytes: 1024,
            }
        )
        .is_err());
    }

    #[test]
    fn rejects_size_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let offer = FileOffer::new(
            3,
            vec![
                FileEntry {
                    relative_path: "a".to_string(),
                    size: u64::MAX,
                },
                FileEntry {
                    relative_path: "b".to_string(),
                    size: 2,
                },
            ],
            1,
            false,
            None,
        );
        assert!(IncomingTransfer::new(
            &offer,
            dir.path(),
            "peer",
            TransferLimits {
                max_files: 10,
                max_total_bytes: 1024,
            }
        )
        .is_err());
    }

    #[test]
    fn collect_files_from_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), b"world").unwrap();
        let (entries, paths) = collect_files(
            &[dir.path().to_path_buf()],
            TransferLimits {
                max_files: 10,
                max_total_bytes: 1024,
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(paths.len(), 2);
        assert!(entries.iter().any(|e| e.relative_path.ends_with("a.txt")));
        assert!(entries
            .iter()
            .any(|e| e.relative_path.ends_with("sub/b.txt")));
    }

    #[test]
    fn transfer_roots_stay_unique_when_an_id_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let offer = FileOffer::new(
            1,
            vec![FileEntry {
                relative_path: "a.txt".to_string(),
                size: 0,
            }],
            0,
            false,
            None,
        );
        let limits = TransferLimits {
            max_files: 10,
            max_total_bytes: 1024,
        };
        // Same peer, same transfer id, same second: a retry must not collide
        // with the previous directory.
        let first = IncomingTransfer::new(&offer, dir.path(), "PEER", limits).unwrap();
        let second = IncomingTransfer::new(&offer, dir.path(), "PEER", limits).unwrap();
        assert_ne!(first.root, second.root);
        assert!(first.root.is_dir());
        assert!(second.root.is_dir());
    }

    /// A send that dies on a disk error must not leave a waiter in the map.
    ///
    /// The `oneshot::Sender` in `PendingResults` lives until the session ends,
    /// so a manifest whose file disappeared between `collect_files` and the
    /// first read used to leak one entry per failed send for the whole
    /// connection. The RAII guard must clean it up on that early return too.
    #[tokio::test]
    async fn a_send_that_cannot_open_a_file_leaves_no_result_waiter() {
        use crate::state::AppState;

        let dir = tempfile::tempdir().unwrap();
        let state: SharedState = Arc::new(parking_lot::RwLock::new(AppState::new(
            "primary", "PC", "mock",
        )));
        let accepts = pending_accepts();
        let results = pending_results();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(8);

        // The manifest saw the file; the send task cannot open it.
        let missing = dir.path().join("gone.bin");
        let files = vec![FileEntry {
            relative_path: "gone.bin".to_string(),
            size: 4,
        }];

        // Play the receiver: accept the offer and otherwise stay quiet.
        let accepts_for_peer = Arc::clone(&accepts);
        let peer = tokio::spawn(async move {
            while let Some(outbound) = out_rx.recv().await {
                if let Outbound::Message(Message::FileOffer(offer)) = outbound {
                    if let Some(verdict) = accepts_for_peer.lock().remove(&offer.transfer_id) {
                        let _ = verdict.send(OfferVerdict::Accepted);
                    }
                }
            }
        });

        let outcome = send_files(
            out_tx,
            Arc::clone(&state),
            accepts,
            Arc::clone(&results),
            1,
            files,
            vec![missing],
            false,
            None,
        )
        .await;
        peer.await.unwrap();

        assert!(
            outcome.is_err(),
            "a file that cannot be opened must fail the send"
        );
        let leaked: Vec<u64> = results.lock().keys().copied().collect();
        assert!(
            leaked.is_empty(),
            "the result waiter leaked into the session map: {leaked:?}"
        );
        let mut state = state.write();
        assert_eq!(
            state
                .transfer_mut("send", 1)
                .map(|transfer| transfer.status),
            Some("failed"),
            "the card must not stay active after the send gave up"
        );
    }
}
