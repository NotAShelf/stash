use std::{
  collections::BinaryHeap,
  hash::Hasher,
  io::Read,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::Duration,
};

use wl_clipboard_rs::{
  copy::{MimeType as CopyMimeType, Options, Source},
  paste::Seat,
  watch::ClipboardEvent,
};

use crate::{
  clipboard::{self, ClipboardData},
  db::{SqliteClipboardDb, nonblocking::AsyncClipboardDb},
  hash::Fnv1aHasher,
};

/// Wrapper to provide [`Ord`] implementation for `f64` by negating values.
/// This allows [`BinaryHeap`], which is a max-heap, to function as a min-heap.
/// Also see:
///  - <https://doc.rust-lang.org/std/cmp/struct.Reverse.html>
///  - <https://doc.rust-lang.org/std/primitive.f64.html#method.total_cmp>
///  - <https://docs.rs/ordered-float/latest/ordered_float/>
#[derive(Debug, Clone, Copy)]
struct Neg(f64);

impl Neg {
  fn inner(&self) -> f64 {
    self.0
  }
}

impl std::cmp::PartialEq for Neg {
  fn eq(&self, other: &Self) -> bool {
    self.0 == other.0
  }
}

impl std::cmp::Eq for Neg {}

impl std::cmp::PartialOrd for Neg {
  fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

impl std::cmp::Ord for Neg {
  fn cmp(&self, other: &Self) -> std::cmp::Ordering {
    // Reverse ordering for min-heap behavior
    other
      .0
      .partial_cmp(&self.0)
      .unwrap_or(std::cmp::Ordering::Equal)
  }
}

/// Min-heap for tracking entry expirations with sub-second precision.
/// Uses Neg wrapper to turn `BinaryHeap` (max-heap) into min-heap behavior.
#[derive(Debug, Default)]
struct ExpirationQueue {
  heap: BinaryHeap<(Neg, i64)>,
}

impl ExpirationQueue {
  /// Create a new empty expiration queue
  fn new() -> Self {
    Self {
      heap: BinaryHeap::new(),
    }
  }

  /// Push a new expiration into the queue
  fn push(&mut self, expires_at: f64, id: i64) {
    self.heap.push((Neg(expires_at), id));
  }

  /// Peek at the next expiration timestamp without removing it
  fn peek_next(&self) -> Option<f64> {
    self.heap.peek().map(|(neg, _)| neg.inner())
  }

  /// Remove and return all entries that have expired by `now`
  fn pop_expired(&mut self, now: f64) -> Vec<i64> {
    let mut expired = Vec::new();
    while let Some((neg_exp, id)) = self.heap.peek() {
      let expires_at = neg_exp.inner();
      if expires_at <= now {
        expired.push(*id);
        self.heap.pop();
      } else {
        break;
      }
    }
    expired
  }

  /// Check if the queue is empty
  fn is_empty(&self) -> bool {
    self.heap.is_empty()
  }

  /// Get the number of entries in the queue
  fn len(&self) -> usize {
    self.heap.len()
  }
}

/// Total read budget per selection (primary plus fallback).
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Reset on every read so active streams are not cut off as stalled.
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(5);

// Producer-to-consumer events. Each selection is read before waiting again.
enum WatchFetch {
  Fetched(Vec<u8>, String, Vec<String>, u64),
  // Current clipboard at startup for dedup only, never stored directly.
  Seeded(Vec<u8>, String, u64),
  Cleared(u64),
  // Separate from Failed so the consumer clears dedup state on a bad offer.
  FetchFailed(String, u64),
  Failed(String, u64),
}

/// Read an offer payload up to `cap` bytes within `deadline`.
pub(crate) fn read_offer_timed(
  offer: &mut wl_clipboard_rs::watch::Offer,
  mime_type: &str,
  cap: usize,
  deadline: std::time::Instant,
  cancel: Option<(&AtomicU64, u64)>,
) -> Result<Vec<u8>, String> {
  let mut reader = offer.receive(mime_type).map_err(|e| e.to_string())?;
  read_pipe_timed(&mut reader, cap, deadline, cancel)
}

/// Read until EOF, `cap` bytes, `deadline`, or IDLE_READ_TIMEOUT.
fn read_pipe_timed<R: Read + std::os::fd::AsFd>(
  reader: &mut R,
  cap: usize,
  deadline: std::time::Instant,
  cancel: Option<(&AtomicU64, u64)>,
) -> Result<Vec<u8>, String> {
  use std::os::fd::AsRawFd;

  let fd = reader.as_fd().as_raw_fd();
  let mut buf: Vec<u8> = Vec::new();
  let mut chunk = [0u8; 8192];
  let mut last_progress = std::time::Instant::now();

  loop {
    // Stop promptly when a newer selection supersedes this read.
    if let Some((latest_seq, stamp)) = cancel
      && latest_seq.load(Ordering::SeqCst) > stamp
    {
      return Err(ERR_SUPERSEDED.to_string());
    }
    if buf.len() > cap {
      break;
    }
    let now = std::time::Instant::now();
    let total_left = deadline
      .checked_duration_since(now)
      .filter(|d| !d.is_zero());
    let idle_left = (last_progress + IDLE_READ_TIMEOUT)
      .checked_duration_since(now)
      .filter(|d| !d.is_zero());
    let remaining = match (total_left, idle_left) {
      (Some(total), Some(idle)) => total.min(idle),
      (Some(_), None) => {
        return Err("clipboard read stalled".to_string());
      },
      _ => return Err("clipboard read timed out".to_string()),
    };
    let mut pfd = libc::pollfd {
      fd,
      events: libc::POLLIN,
      revents: 0,
    };
    // Wake periodically to check for supersession.
    let slice = if cancel.is_some() {
      remaining.min(Duration::from_millis(100))
    } else {
      remaining
    };
    let timeout_ms = slice.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: `pfd` is a valid, uniquely borrowed pollfd and `fd` is
    // owned by `reader`, which outlives this call.
    let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ret < 0 {
      let err = std::io::Error::last_os_error();
      if err.kind() == std::io::ErrorKind::Interrupted {
        continue;
      }
      return Err(err.to_string());
    }
    if ret == 0 {
      continue; // Let the loop head report which limit expired.
    }
    if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
      return Err("clipboard pipe error".to_string());
    }
    if pfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
      match reader.read(&mut chunk) {
        Ok(0) => break,
        Ok(n) => {
          buf.extend_from_slice(&chunk[..n]);
          last_progress = std::time::Instant::now();
        },
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
        Err(e) => return Err(e.to_string()),
      }
    }
  }
  Ok(buf)
}

/// Fetch the primary MIME target, falling back once on error or empty read.
pub(crate) fn fetch_from_offer(
  offer: &mut wl_clipboard_rs::watch::Offer,
  mime_types: &[String],
  preference: &str,
  cap: usize,
  cancel: Option<(&AtomicU64, u64)>,
) -> Result<(Vec<u8>, String), String> {
  let primary = crate::mime::select_primary_mime(mime_types, preference)
    .cloned()
    .ok_or_else(|| wl_clipboard_rs::paste::Error::NoMimeType.to_string())?;

  // Share one total budget across both attempts.
  let deadline = std::time::Instant::now() + READ_TIMEOUT;
  let primary_result = read_offer_timed(offer, &primary, cap, deadline, cancel);
  match primary_result {
    Ok(buf) if !buf.is_empty() => Ok((buf, primary)),
    // Skip fallback when superseded mid-read.
    Err(e) if e == ERR_SUPERSEDED => Err(e),
    // Retry once without the failed target.
    primary_result => {
      let candidates: Vec<String> = mime_types
        .iter()
        .filter(|mime| *mime != &primary)
        .cloned()
        .collect();
      let fallback =
        crate::mime::select_primary_mime(&candidates, preference).cloned();
      match fallback {
        Some(mime) => {
          match read_offer_timed(offer, &mime, cap, deadline, cancel) {
            Ok(buf) => Ok((buf, mime)),
            Err(fallback_err) if fallback_err == ERR_SUPERSEDED => {
              Err(fallback_err)
            },
            // Treat an empty primary plus a failed fallback as a failed fetch.
            Err(fallback_err) => {
              match primary_result {
                Ok(buf) if buf.is_empty() => Err(fallback_err),
                other => other.map(|buf| (buf, primary)),
              }
            },
          }
        },
        None => primary_result.map(|buf| (buf, primary)),
      }
    },
  }
}

// One-shot startup read for dedup seeding. Empty clipboards return None.
fn seed_current_selection(
  preference: &str,
  cap: usize,
) -> Option<(Vec<u8>, String)> {
  let types = wl_clipboard_rs::paste::get_mime_types_ordered(
    wl_clipboard_rs::paste::ClipboardType::Regular,
    Seat::Unspecified,
  )
  .ok()?;
  let mime = crate::mime::select_primary_mime(&types, preference)?.clone();
  let (mut reader, _) = wl_clipboard_rs::paste::get_contents(
    wl_clipboard_rs::paste::ClipboardType::Regular,
    Seat::Unspecified,
    wl_clipboard_rs::paste::MimeType::Specific(&mime),
  )
  .ok()?;
  let deadline = std::time::Instant::now() + READ_TIMEOUT;
  match read_pipe_timed(&mut reader, cap, deadline, None) {
    Ok(buf) => Some((buf, mime)),
    Err(e) => {
      // Non-empty selection failed to read, so continue without a seed.
      log::debug!("clipboard seed read failed: {e}");
      None
    },
  }
}

// Whether a Cleared may be a delayed echo of the source already replaced
// by our persist offer. Only then is a live recheck worthwhile because a
// real clear and a stale echo look identical by generation alone.
fn cleared_keeps_cached_state(
  seq: u64,
  persisted_gen: u64,
  cached: &[u8],
) -> bool {
  persisted_gen > 0 && seq <= persisted_gen && !cached.is_empty()
}

// True when the current selection is still our persist offer serving the
// expected payload. The compositor is the only reliable witness here
// because event order alone cannot separate a stale echo from a clear
// that landed right after persisting.
fn persisted_offer_is_live(expected: &[u8]) -> bool {
  let types = match wl_clipboard_rs::paste::get_mime_types_ordered(
    wl_clipboard_rs::paste::ClipboardType::Regular,
    Seat::Unspecified,
  ) {
    Ok(types) => types,
    Err(_) => return false,
  };
  if !types
    .iter()
    .any(|mime| crate::mime::is_stash_persist_marker(mime))
  {
    return false;
  }
  let marker = crate::mime::STASH_PERSIST_MARKER_BASE;
  let mut reader = match wl_clipboard_rs::paste::get_contents(
    wl_clipboard_rs::paste::ClipboardType::Regular,
    Seat::Unspecified,
    wl_clipboard_rs::paste::MimeType::Specific(marker),
  ) {
    Ok((reader, _)) => reader,
    Err(_) => return false,
  };
  let deadline = std::time::Instant::now() + READ_TIMEOUT;
  match read_pipe_timed(&mut reader, expected.len(), deadline, None) {
    Ok(buf) => buf.as_slice() == expected,
    Err(_) => false,
  }
}

// Event generation announcements from dispatcher to reader (matched FIFO).
enum GenMsg {
  Changed(u64, Vec<String>),
  Cleared(u64),
}

// Sentinel for a read abandoned when a newer selection arrived.
const ERR_SUPERSEDED: &str = "clipboard read superseded";

// Split into two watchers sharing `latest_seq` because `watch::Offer` borrows
// its `Watcher` and is not `Send`. The dispatcher bumps `latest_seq` promptly
// without blocking on reads, and the reader matches events to fetch payloads
// while aborting superseded reads.
fn run_watcher_producer(
  tx: std::sync::mpsc::Sender<WatchFetch>,
  preference: String,
  cap: usize,
  latest_seq: Arc<AtomicU64>,
) {
  // Seed explicitly because compositors may omit an empty startup event.
  if let Some((buf, mime)) = seed_current_selection(&preference, cap)
    && tx.send(WatchFetch::Seeded(buf, mime, 0)).is_err()
  {
    return;
  }

  let (gen_tx, gen_rx) = std::sync::mpsc::channel::<GenMsg>();
  let reader_tx = tx.clone();
  let reader_latest = latest_seq.clone();
  let reader_preference = preference.clone();
  if let Err(e) = std::thread::Builder::new()
    .name("stash-reader".to_string())
    .spawn(move || {
      run_reader_loop(reader_tx, gen_rx, reader_preference, cap, reader_latest)
    })
  {
    log::error!("failed to spawn clipboard reader thread: {e}");
    return;
  }

  let mut backoff = Duration::from_millis(500);
  loop {
    let mut watcher = match wl_clipboard_rs::watch::Watcher::new(
      wl_clipboard_rs::watch::ClipboardType::Regular,
      Seat::Unspecified,
    ) {
      Ok(watcher) => watcher,
      Err(e) => {
        if tx
          .send(WatchFetch::Failed(
            e.to_string(),
            latest_seq.load(Ordering::SeqCst),
          ))
          .is_err()
        {
          return;
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(30));
        continue;
      },
    };

    loop {
      match watcher.next_event() {
        Ok(Some(ClipboardEvent::Changed { mime_types, .. })) => {
          // Reset backoff only after a delivered event.
          backoff = Duration::from_millis(500);
          // Skip our own persist offers without bumping latest_seq.
          if mime_types
            .iter()
            .any(|mime| crate::mime::is_stash_persist_marker(mime))
          {
            continue;
          }
          let seq = latest_seq.fetch_add(1, Ordering::SeqCst) + 1;
          if gen_tx.send(GenMsg::Changed(seq, mime_types)).is_err() {
            // Reader exited, so stop dispatching.
            return;
          }
        },
        Ok(Some(ClipboardEvent::Cleared { .. })) => {
          backoff = Duration::from_millis(500);
          // Cleared must not bump latest_seq. A paste-once source exits
          // right after serving the read and the trailing Cleared would
          // abort that read as superseded or make the consumer skip
          // persisting a valid entry. Keeping the current generation lets
          // the consumer recheck any active persist offer before clearing.
          let seq = latest_seq.load(Ordering::SeqCst);
          if gen_tx.send(GenMsg::Cleared(seq)).is_err() {
            return;
          }
        },
        Ok(None) => break,
        Err(e) => {
          if tx
            .send(WatchFetch::Failed(
              e.to_string(),
              latest_seq.load(Ordering::SeqCst),
            ))
            .is_err()
          {
            return;
          }
          break;
        },
      }
    }

    std::thread::sleep(backoff);
    backoff = (backoff * 2).min(Duration::from_secs(30));
  }
}

// Owns the second Watcher and reads payloads (retries locally on errors).
fn run_reader_loop(
  tx: std::sync::mpsc::Sender<WatchFetch>,
  gen_rx: std::sync::mpsc::Receiver<GenMsg>,
  preference: String,
  cap: usize,
  latest_seq: Arc<AtomicU64>,
) {
  let mut backoff = Duration::from_millis(500);
  loop {
    let mut watcher = match wl_clipboard_rs::watch::Watcher::new(
      wl_clipboard_rs::watch::ClipboardType::Regular,
      Seat::Unspecified,
    ) {
      Ok(watcher) => watcher,
      Err(_) => {
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(30));
        continue;
      },
    };

    loop {
      match watcher.next_event() {
        Ok(Some(ClipboardEvent::Changed {
          mime_types,
          mut offer,
          ..
        })) => {
          backoff = Duration::from_millis(500);
          if mime_types
            .iter()
            .any(|mime| crate::mime::is_stash_persist_marker(mime))
          {
            continue;
          }
          let seq = match_gen(&gen_rx, Some(&mime_types), &latest_seq);
          let fetched = fetch_from_offer(
            &mut offer,
            &mime_types,
            &preference,
            cap,
            Some((&latest_seq, seq)),
          );
          let msg = match fetched {
            Ok((buf, mime)) => {
              Some(WatchFetch::Fetched(buf, mime, mime_types, seq))
            },
            // Drop silently since the newer generation follows.
            Err(e) if e == ERR_SUPERSEDED => None,
            Err(e) => Some(WatchFetch::FetchFailed(e, seq)),
          };
          if let Some(msg) = msg
            && tx.send(msg).is_err()
          {
            return;
          }
        },
        Ok(Some(ClipboardEvent::Cleared { .. })) => {
          backoff = Duration::from_millis(500);
          let seq = match_gen(&gen_rx, None, &latest_seq);
          if tx.send(WatchFetch::Cleared(seq)).is_err() {
            return;
          }
        },
        Ok(None) => break,
        Err(_) => break,
      }
    }

    std::thread::sleep(backoff);
    backoff = (backoff * 2).min(Duration::from_secs(30));
  }
}

// Match a reader event to the dispatcher's FIFO announcement by MIME list.
// Waits briefly if the dispatcher lags, then falls back to `latest_seq` so
// watcher restarts can resync.
fn match_gen(
  gen_rx: &std::sync::mpsc::Receiver<GenMsg>,
  sig: Option<&[String]>,
  latest_seq: &AtomicU64,
) -> u64 {
  let matches = |msg: &GenMsg| {
    match (msg, sig) {
      (GenMsg::Changed(_, types), Some(want)) => types.as_slice() == want,
      (GenMsg::Cleared(_), None) => true,
      _ => false,
    }
  };
  let seq_of = |msg: &GenMsg| {
    match msg {
      GenMsg::Changed(seq, _) | GenMsg::Cleared(seq) => *seq,
    }
  };

  loop {
    match gen_rx.try_recv() {
      Ok(msg) => {
        if matches(&msg) {
          return seq_of(&msg);
        }
      },
      Err(std::sync::mpsc::TryRecvError::Empty) => break,
      Err(std::sync::mpsc::TryRecvError::Disconnected) => {
        return latest_seq.load(Ordering::SeqCst);
      },
    }
  }

  let deadline = std::time::Instant::now() + Duration::from_secs(1);
  loop {
    let Some(remaining) =
      deadline.checked_duration_since(std::time::Instant::now())
    else {
      return latest_seq.load(Ordering::SeqCst);
    };
    match gen_rx.recv_timeout(remaining) {
      Ok(msg) => {
        if matches(&msg) {
          return seq_of(&msg);
        }
      },
      Err(_) => return latest_seq.load(Ordering::SeqCst),
    }
  }
}

#[expect(
  clippy::too_many_arguments,
  reason = "watch command options are passed through from clap"
)]
pub trait WatchCommand {
  async fn watch(
    &self,
    max_dedupe_search: u64,
    max_items: u64,
    excluded_apps: &[String],
    expire_after: Option<Duration>,
    mime_type_preference: &str,
    min_size: Option<usize>,
    max_size: usize,
    persist: bool,
  );
}

impl WatchCommand for SqliteClipboardDb {
  async fn watch(
    &self,
    max_dedupe_search: u64,
    max_items: u64,
    excluded_apps: &[String],
    expire_after: Option<Duration>,
    mime_type_preference: &str,
    min_size: Option<usize>,
    max_size: usize,
    persist: bool,
  ) {
    let async_db = AsyncClipboardDb::new(self.db_path.clone());
    log::info!(
      "starting clipboard watch daemon with MIME type preference: \
       {mime_type_preference}"
    );

    if persist {
      log::info!("clipboard persistence enabled");
    }

    // Build expiration queue from existing entries
    let mut exp_queue = ExpirationQueue::new();

    // Load all expirations from database asynchronously
    match async_db.load_all_expirations().await {
      Ok(expirations) => {
        for (expires_at, id) in expirations {
          exp_queue.push(expires_at, id);
        }
        if !exp_queue.is_empty() {
          log::info!("loaded {} expirations from database", exp_queue.len());
        }
      },
      Err(e) => {
        log::warn!("failed to load expirations: {e}");
      },
    }

    // We use hashes for comparison instead of storing full contents
    let mut last_hash: Option<u64> = None;
    // Generation of last_buf/last_mime for persist and expiry guards.
    let mut last_gen: u64 = 0;
    // Generation of the last successful persist offer.
    let mut persisted_gen: u64 = 0;
    // Last normalized payload, kept to check expiry without re-reading.
    let mut last_buf: Vec<u8> = Vec::new();
    let mut last_mime = String::new();

    // Helper to hash clipboard contents using FNV-1a (deterministic across
    // runs)
    let hash_contents = |data: &[u8]| -> u64 {
      let mut hasher = Fnv1aHasher::new();
      hasher.write(data);
      hasher.finish()
    };
    // Include base MIME so text/plain and text/uri-list stay distinct.
    let content_fingerprint = |mime: &str, data: &[u8]| -> u64 {
      let base = crate::mime::mime_base(mime);
      let mut hasher = Fnv1aHasher::new();
      hasher.write(base.as_bytes());
      hasher.write(&[0]);
      hasher.write(data);
      hasher.finish()
    };

    // Read past max_size so UTF-16 payloads that shrink on decode still fit.
    let read_cap = max_size.saturating_mul(2).saturating_add(8192);

    let (tx, rx) = std::sync::mpsc::channel::<WatchFetch>();
    // Mutex lets unblock wait on the single-consumer receiver.
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    let preference_owned = mime_type_preference.to_owned();
    let latest_seq = Arc::new(AtomicU64::new(0));
    let producer_seq = latest_seq.clone();
    if let Err(e) = std::thread::Builder::new()
      .name("stash-watcher".to_string())
      .spawn(move || {
        run_watcher_producer(tx, preference_owned, read_cap, producer_seq)
      })
    {
      log::error!("failed to spawn clipboard watcher thread: {e}");
      return;
    }

    loop {
      // Process any pending expirations that are due now
      if let Some(next_exp) = exp_queue.peek_next() {
        let now = SqliteClipboardDb::now();
        if next_exp <= now {
          // Expired entries to process
          let expired_ids = exp_queue.pop_expired(now);
          for id in expired_ids {
            // Check the DB because re-copied rows leave stale queue times.
            let expiry_state = match async_db.get_expiry_state(id).await {
              Ok(state) => state,
              Err(e) => {
                log::warn!(
                  "failed to read expiration state for entry {id}: {e}"
                );
                exp_queue.push(now + 1.0, id);
                None
              },
            };

            let Some((stored_hash, Some(db_expires_at))) = expiry_state else {
              continue;
            };
            if db_expires_at > now {
              log::debug!(
                "ignoring stale expiration for entry {id} (expires at \
                 {db_expires_at}, now {now})"
              );
              continue;
            }

            if let Err(e) = async_db.mark_expired(id).await {
              log::warn!("failed to mark entry {id} as expired: {e}");
              exp_queue.push(now + 1.0, id);
              continue;
            }
            log::info!("entry {id} marked as expired");

            if let Some(stored_hash) = stored_hash
              && !last_buf.is_empty()
              && latest_seq.load(Ordering::SeqCst) == last_gen
            {
              // Normalize so legacy or X11 offers match the stored hash.
              let (_, stored_buf) =
                crate::mime::normalize_text_payload(&last_mime, &last_buf);
              if hash_contents(&stored_buf) == stored_hash {
                let mut opts = Options::new();
                opts.clipboard(wl_clipboard_rs::copy::ClipboardType::Regular);
                if opts
                  .copy(
                    Source::Bytes(Vec::new().into()),
                    CopyMimeType::Autodetect,
                  )
                  .is_ok()
                {
                  log::info!("cleared clipboard containing expired entry {id}");
                  last_hash = None;
                  last_buf.clear();
                  last_mime.clear();
                } else {
                  log::warn!(
                    "failed to clear clipboard for expired entry {id}"
                  );
                }
              }
            }
          }
        }
      }

      // Bound the wait by the next due expiration.
      let wait_for = match exp_queue.peek_next() {
        Some(next_exp) => {
          let now = SqliteClipboardDb::now();
          // Clamp so corrupt or non-finite timestamps cannot panic.
          let wait_secs = (next_exp - now).clamp(0.05, 3600.0);
          Duration::from_secs_f64(if wait_secs.is_finite() {
            wait_secs
          } else {
            3600.0
          })
        },
        None => Duration::from_secs(3600),
      };
      let rx_wait = rx.clone();
      let event = smol::unblock(move || {
        rx_wait
          .lock()
          .unwrap_or_else(|e| e.into_inner())
          .recv_timeout(wait_for)
      })
      .await;

      match event {
        Ok(WatchFetch::Seeded(buf, mime_type, seq)) => {
          let (normalized_mime, normalized) =
            crate::mime::normalize_text_payload(&mime_type, &buf);
          if !normalized.is_empty() && normalized.len() <= max_size {
            last_buf.clone_from(&normalized);
            last_mime.clone_from(&normalized_mime);
            last_hash =
              Some(content_fingerprint(&normalized_mime, &normalized));
            last_gen = seq;
          }
        },
        Ok(WatchFetch::Fetched(fetched, mime_type, all_mimes, seq)) => {
          last_gen = seq;
          let buf = fetched;
          if buf.is_empty() {
            // Reset dedup state so re-copying the previous text is not skipped.
            last_hash = None;
            last_buf.clear();
            last_mime.clear();
          }

          if !buf.is_empty() {
            let (selected_mime, buf_clone) =
              crate::mime::normalize_text_payload(&mime_type, &buf);
            // Keep only payloads small enough to have been stored.
            if buf_clone.len() <= max_size {
              last_buf.clone_from(&buf_clone);
              last_mime.clone_from(&selected_mime);
            } else {
              last_buf.clear();
              last_mime.clear();
            }
            let current_hash = content_fingerprint(&selected_mime, &buf_clone);
            if last_hash != Some(current_hash) {
              #[expect(
                clippy::cast_possible_wrap,
                reason = "stored hash preserves the u64 bit pattern in sqlite"
              )]
              let content_hash = Some(hash_contents(&buf_clone) as i64);
              let buf_for_persist = buf_clone.clone();

              match async_db
                .store_entry(
                  buf_clone,
                  max_dedupe_search,
                  max_items,
                  Some(excluded_apps.to_vec()),
                  min_size,
                  max_size,
                  content_hash,
                  Some(all_mimes),
                  Some(selected_mime.clone()),
                )
                .await
              {
                Ok(id) => {
                  log::info!("stored new clipboard entry (id: {id})");
                  last_hash = Some(current_hash);

                  if persist && latest_seq.load(Ordering::SeqCst) > seq {
                    // Skip if a newer selection already landed.
                    log::debug!(
                      "skipping persistence for superseded entry {id}"
                    );
                  } else if persist {
                    let clipboard_data =
                      ClipboardData::new(buf_for_persist, selected_mime);

                    if let Err(e) = clipboard_data.is_valid() {
                      log::debug!("clipboard persistence skipped: {e}");
                    } else {
                      // Await so persists cannot overtake each other.
                      match smol::unblock(move || {
                        clipboard::persist_clipboard(clipboard_data)
                      })
                      .await
                      {
                        Ok(()) => {
                          persisted_gen = seq;
                        },
                        Err(e) => {
                          log::debug!("clipboard persistence failed: {e}");
                        },
                      }
                    }
                  }

                  // Set expiration if configured
                  if let Some(duration) = expire_after {
                    let expires_at =
                      SqliteClipboardDb::now() + duration.as_secs_f64();
                    if let Err(e) =
                      async_db.set_expiration(id, expires_at).await
                    {
                      log::warn!(
                        "failed to set expiration for entry {id}: {e}"
                      );
                    } else {
                      exp_queue.push(expires_at, id);
                    }
                  }
                },
                Err(crate::db::StashError::ExcludedByApp(_)) => {
                  log::info!("clipboard entry excluded by app filter");
                  last_hash = Some(current_hash);
                },
                Err(crate::db::StashError::FilteredBySensitiveRegex) => {
                  log::debug!("clipboard entry excluded by sensitive regex");
                  last_hash = Some(current_hash);
                },
                Err(crate::db::StashError::SensitiveMimeHint) => {
                  log::debug!(
                    "clipboard entry excluded by password manager hint, \
                     skipping"
                  );
                  last_hash = Some(current_hash);
                },
                Err(crate::db::StashError::AllWhitespace) => {
                  log::debug!("clipboard entry is all whitespace, skipping");
                  last_hash = Some(current_hash);
                },
                Err(crate::db::StashError::TooSmall(_)) => {
                  log::debug!("clipboard entry below minimum size, skipping");
                  last_hash = Some(current_hash);
                },
                Err(
                  crate::db::StashError::TooLarge(_)
                  | crate::db::StashError::EmptyOrTooLarge,
                ) => {
                  log::debug!("clipboard entry too large, skipping");
                  last_hash = Some(current_hash);
                },
                Err(e) => {
                  log::error!("failed to store clipboard entry: {e}");
                },
              }
            }
          }
        },
        Ok(WatchFetch::Cleared(seq)) => {
          // A delayed echo from the replaced source can arrive after
          // our persist offer landed. Dropping state then would strand
          // the live entry with no expiry path. Keep state only while
          // the marker offer still serves the cached payload so a real
          // clear right after persisting still resets dedup state.
          let mut keep_cached = false;
          if cleared_keeps_cached_state(seq, persisted_gen, &last_buf) {
            let expected = last_buf.clone();
            keep_cached =
              smol::unblock(move || persisted_offer_is_live(&expected)).await;
          }
          if keep_cached {
            log::debug!(
              "ignoring stale clear for generation {seq} with live persist \
               offer"
            );
          } else {
            last_gen = seq;
            last_hash = None;
            last_buf.clear();
            last_mime.clear();
          }
        },
        Ok(WatchFetch::FetchFailed(e, seq)) => {
          last_gen = seq;
          if !e.contains("empty") {
            log::error!("failed to get clipboard contents: {e}");
          }
          // Clear cached state since the previous offer is gone.
          last_hash = None;
          last_buf.clear();
          last_mime.clear();
        },
        Ok(WatchFetch::Failed(e, _seq)) => {
          if !e.contains("empty") {
            log::error!("failed to get clipboard contents: {e}");
          }
        },
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {},
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
          log::error!("clipboard watcher producer thread exited");
          break;
        },
      }
    }
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn test_electron_private_metadata_is_not_content() {
    let token = "chromium/x-internal-source-rfh-token";
    let cases = [
      (vec![token, "text/plain"], Some("text/plain")),
      (
        vec![token, "text/html", "text/plain;charset=utf-8"],
        Some("text/plain;charset=utf-8"),
      ),
      (vec![token, "text/plain", "image/png"], Some("image/png")),
      (
        vec!["UTF8_STRING", "text/plain;charset=utf-8", "STRING", "TEXT"],
        Some("UTF8_STRING"),
      ),
      // Legacy STRING yields to the UTF-8 representations.
      (
        vec!["STRING", "text/plain", "UTF8_STRING"],
        Some("text/plain"),
      ),
      (vec!["UTF8_STRING", "STRING"], Some("UTF8_STRING")),
      (vec!["text/x-moz-url", "text/plain"], Some("text/plain")),
      (
        vec!["image/png", "text/x-moz-url", "text/plain"],
        Some("image/png"),
      ),
      (
        vec![token, "text/uri-list", "text/plain"],
        Some("text/uri-list"),
      ),
      (vec![token, "application/json"], Some("application/json")),
      (
        vec![token, "chromium/x-internal-custom-data", "text/plain"],
        Some("text/plain"),
      ),
      (vec![token], None),
    ];

    for (types, expected) in cases {
      let offered: Vec<String> = types.into_iter().map(String::from).collect();
      assert_eq!(
        crate::mime::select_primary_mime(&offered, "any").map(String::as_str),
        expected,
        "offered MIME types: {offered:?}",
      );
    }

    let offered = vec![token.to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "text/plain"
    );
  }

  #[test]
  fn test_pick_first_offered() {
    let offered = vec!["text/uri-list".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/uri-list"
    );
  }

  #[test]
  fn test_pick_image_preference_finds_image() {
    let offered = vec![
      "text/html".to_string(),
      "image/png".to_string(),
      "text/plain".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "image/png"
    );
  }

  #[test]
  fn test_pick_image_preference_falls_back() {
    // No image types in offer set; first type is used as fallback.
    let offered = vec!["text/html".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "text/html"
    );
  }

  #[test]
  fn test_pick_empty_offered() {
    let offered: Vec<String> = vec![];
    assert!(crate::mime::select_primary_mime(&offered, "any").is_none());
  }

  #[test]
  fn test_pick_image_over_html_firefox_copy_image() {
    // Firefox "Copy Image" offers html first, then image, then text.
    // We should pick the image, not the html wrapper.
    let offered = vec![
      "text/html".to_string(),
      "image/png".to_string(),
      "text/plain".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/png"
    );
  }

  #[test]
  fn test_pick_image_over_html_electron() {
    // Electron apps also put text/html before image types
    let offered = vec!["text/html".to_string(), "image/jpeg".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/jpeg"
    );
  }

  #[test]
  fn test_pick_html_fallback_when_only_html() {
    // text/html is used when it is the only offered type.
    let offered = vec!["text/html".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/html"
    );
  }

  #[test]
  fn test_pick_text_over_html_when_no_image() {
    // html + plain with no image type; plain text wins over html.
    let offered = vec!["text/html".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain"
    );
  }

  #[test]
  fn test_pick_plain_text_over_uri_list_after_html() {
    // Plain text beats uri-list after HTML. A leading uri-list still wins.
    let offered = vec![
      "text/html".to_string(),
      "text/uri-list".to_string(),
      "text/plain;charset=utf-8".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain;charset=utf-8"
    );
  }

  #[test]
  fn test_pick_skips_moz_internal_wrappers() {
    // Firefox text selection: text/html and the Mozilla-internal wrappers are
    // offered ahead of text/plain. All are UTF-16 encoded and would truncate
    // at the first NUL byte on paste, so we must skip past them to text/plain.
    // Regression test for HTML entries decoding to `<`.
    let offered = vec![
      "text/html".to_string(),
      "text/_moz_htmlcontext".to_string(),
      "text/_moz_htmlinfo".to_string(),
      "text/plain".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain"
    );
  }

  #[test]
  fn test_pick_html_with_charset_is_deprioritized() {
    let offered = vec![
      "text/html;charset=utf-8".to_string(),
      "text/plain".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain"
    );
  }

  #[test]
  fn test_pick_file_manager_uri_list_first() {
    // File managers typically offer uri-list first
    let offered = vec!["text/uri-list".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/uri-list"
    );
  }

  /// Test MIME type selection priority for "any" preference with multiple
  /// types. Documents that:
  /// 1. Image types are preferred over text representations
  /// 2. Plain text is preferred over a leading HTML wrapper
  /// 3. First offered type is used when no special cases match
  #[test]
  fn test_any_preference_selection_priority() {
    // Priority 1: Image over HTML and over plain text
    let offered = vec!["text/html".to_string(), "image/png".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/png"
    );

    let offered = vec!["text/plain".to_string(), "image/png".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/png"
    );

    // Priority 2: Plain text over HTML
    let offered = vec!["text/html".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain"
    );

    // Priority 3: First type when no special handling
    let offered =
      vec!["application/json".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "application/json"
    );
  }

  /// Test "image" preference behavior.
  /// Documents that:
  /// 1. First image/* type is selected
  /// 2. Falls back to first type if no images
  #[test]
  fn test_image_preference_selection_behavior() {
    // Multiple images - pick first one
    let offered = vec![
      "image/jpeg".to_string(),
      "image/png".to_string(),
      "text/plain".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "image/jpeg"
    );

    // No images - fall back to first
    let offered = vec!["text/html".to_string(), "text/plain".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "text/html"
    );
  }

  /// Test edge case: text/html as only option.
  /// Documents that text/html is used when it's the only type available.
  #[test]
  fn test_html_fallback_as_only_option() {
    let offered = vec!["text/html".to_string()];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/html"
    );
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "text/html"
    );
  }

  /// Test complex Firefox scenario with all MIME types.
  /// Documents expected behavior when source offers many types.
  #[test]
  fn test_firefox_copy_image_all_types() {
    // Firefox "Copy Image" offers:
    // text/html, text/_moz_htmlcontext, text/_moz_htmlinfo,
    // image/png, image/bmp, image/x-bmp, image/x-ico,
    // text/ico, application/ico, image/ico, image/icon,
    // text/icon, image/x-win-bitmap, image/x-win-bmp,
    // image/x-icon, text/plain
    let offered = vec![
      "text/html".to_string(),
      "text/_moz_htmlcontext".to_string(),
      "image/png".to_string(),
      "image/bmp".to_string(),
      "text/plain".to_string(),
    ];

    // "any" should pick image/png (first image, skipping HTML)
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/png"
    );

    // "image" should pick image/png
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "image/png"
    );
  }

  /// Test complex Electron app scenario.
  #[test]
  fn test_electron_app_mime_types() {
    // Electron apps often offer: text/html, image/png, text/plain
    let offered = vec![
      "text/html".to_string(),
      "image/png".to_string(),
      "text/plain".to_string(),
    ];

    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "image/png"
    );
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "image/png"
    );
  }

  /// Test that the function handles empty offers correctly.
  /// Documents that empty offers yield no selection.
  #[test]
  fn test_empty_offers_behavior() {
    let offered: Vec<String> = vec![];
    assert!(crate::mime::select_primary_mime(&offered, "any").is_none());
    assert!(crate::mime::select_primary_mime(&offered, "image").is_none());
    assert!(crate::mime::select_primary_mime(&offered, "text").is_none());
  }

  /// Test file manager behavior with URI lists.
  #[test]
  fn test_file_manager_uri_list_behavior() {
    // File managers typically offer: text/uri-list, text/plain,
    // x-special/gnome-copied-files
    let offered = vec![
      "text/uri-list".to_string(),
      "text/plain".to_string(),
      "x-special/gnome-copied-files".to_string(),
    ];

    // "any" should pick text/uri-list (first)
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/uri-list"
    );

    // "image" should fall back to text/uri-list
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "image").unwrap(),
      "text/uri-list"
    );
  }

  /// ICCCM control targets must never be chosen as content.
  #[test]
  fn test_control_targets_are_not_content() {
    for target in ["TARGETS", "TIMESTAMP", "SAVE_TARGETS", "MULTIPLE"] {
      assert!(
        crate::mime::is_control_target(target),
        "{target} should be a control"
      );
    }
    // X11 text atoms carry content and must not be treated as controls.
    for atom in ["STRING", "UTF8_STRING", "TEXT"] {
      assert!(
        !crate::mime::is_control_target(atom),
        "{atom} carries content"
      );
    }
  }

  #[test]
  fn test_pick_skips_leading_control_targets() {
    let offered = vec![
      "TIMESTAMP".to_string(),
      "TARGETS".to_string(),
      "text/plain;charset=utf-8".to_string(),
    ];
    assert_eq!(
      crate::mime::select_primary_mime(&offered, "any").unwrap(),
      "text/plain;charset=utf-8"
    );

    // An offer of only control targets yields no content choice.
    let controls = vec!["TARGETS".to_string(), "SAVE_TARGETS".to_string()];
    assert!(crate::mime::select_primary_mime(&controls, "any").is_none());
  }

  #[test]
  fn test_cleared_keeps_cached_state_gate() {
    // No persist landed yet so every clear applies.
    assert!(!super::cleared_keeps_cached_state(1, 0, b"data"));
    assert!(!super::cleared_keeps_cached_state(0, 0, b"data"));
    // A stale echo at or before the persisted generation may be kept
    // pending the live recheck against the compositor.
    assert!(super::cleared_keeps_cached_state(1, 1, b"data"));
    assert!(super::cleared_keeps_cached_state(1, 2, b"data"));
    // Clears past the persisted generation always apply.
    assert!(!super::cleared_keeps_cached_state(3, 2, b"data"));
    // Nothing cached means there is no state worth keeping.
    assert!(!super::cleared_keeps_cached_state(1, 1, b""));
  }
}
