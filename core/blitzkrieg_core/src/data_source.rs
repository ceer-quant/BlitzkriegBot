//! Data abstraction (P-1.2/P-1.3): one market-data event stream shared by live
//! and backtest.
//!
//! Live path: every event the engine consumes passes through
//! [`Core::engine_on_data`](crate::service::Core::engine_on_data), which is the
//! single choke point for Book / TopOfBook / Spot / RoundMarkets. With
//! `--event-archive <path>` the core mirrors each event into an [`EventArchive`]
//! ([`DataSink`]) while it trades.
//!
//! Backtest path: [`ReplaySource`] ([`DataSource`]) reads that same archive back
//! in timestamp order and feeds it to the backtester, so both sides speak one
//! format and one event taxonomy. The read side ([`DataSource`], [`TimedEvent`],
//! [`SourceStats`], [`ReplaySource`], [`SegmentSource`], `open_replay*`) is
//! canonically owned by the `blitzkrieg_data_model` leaf since #840 PR3 and
//! re-exported here; this module owns only the live writer.
//!
//! Archive format — JSONL, one event per line, Decimals as strings (exact, unlike
//! the f64-number convention used on the IPC wire):
//!
//! ```text
//! {"at":1757851200123,"k":"book","t":"<token>","b":[["0.42","100"]],"a":[["0.43","50"]]}
//! {"at":1757851200150,"k":"top","t":"<token>","bb":"0.42","ba":"0.43"}
//! {"at":1757851200200,"k":"spot","s":"BTC","p":"62850.12"}
//! {"at":1757851200000,"k":"round","m":[{...CryptoMarket camelCase...}]}
//! {"at":1757851200300,"k":"trade","t":"<token>","s":"BUY","p":"0.42","q":"100"}
//! {"at":1757851200000,"k":"resolution","c":"<conditionId>","p":[["<winner>","1"],["<loser>","0"]],"n":false}
//! {"at":1757851200500,"k":"cashflow","which":"rebate","usd":"331.2175"}
//! {"at":1757851500000,"k":"round_end"}
//! ```
//!
//! `trade` / `round_end` (#352) are INFORMATION events: the onchain converter
//! emits them so a replay carries the observed wallet prints and round
//! boundaries. The engine does not trade on them; they exist so a replay is
//! complete (no skipped lines) and a benchmark can read the wallet's fills.
//!
//! `resolution` (#377, 治 #2) is a SETTLEMENT event: the converter recovered
//! the market's on-chain winner from the wallet's own redemption rows and
//! stamps it at the round's expiry instant. The core settles positions from
//! it directly — this is what closes the dry ladder's blind spot (book
//! evidence below the coin-flip withheld every settlement and stuck the
//! legs). Markets it covers are flagged `archiveVerdict` in their
//! `CryptoMarket`, so the dry synthesis never races it.
//!
//! `cashflow` (#388) is a CASH event: the converter carries each activity
//! ledger MAKER_REBATE / REWARD row — money the venue paid the wallet outside
//! any fill, priced in whole-ledger rows — at the row's own timestamp. The
//! core credits the active account's ledger at that instant; orders,
//! positions and settlements never see it, and a corpus without cashflow
//! rows replays exactly as before.
//!
//! `at` is the event's own `now_ms` (venue time when available) — the same value
//! the live core stamped the event with, so a replay reconstructs the identical
//! decision clock.

use crate::engine::DataEvent;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

// #648 C / #840 PR3 (replay 家址): the whole read side of the stream contract
// moved verbatim to `blitzkrieg_data_model` — the leaf the offline
// `tools/onchain_pull` crate also compiles against. Canonical home:
//
// * `blitzkrieg_data_model::replay` — [`DataSource`], [`TimedEvent`],
//   [`SourceStats`], [`ReplaySource`], [`SegmentSource`], [`open_replay`],
//   [`open_replay_all`] and the JSONL codec (`event_at_ms` / `event_to_json` /
//   `event_from_json`): the data/replay contract leaf, ONE definition;
// * THIS module — only the live writer side ([`EventArchive`], [`DataSink`],
//   segment naming, disk guards): recording is a live-core concern, reading a
//   stream is the leaf's contract.
//
// The re-exports below keep every `crate::data_source::…` spelling in the
// kernel compiling unchanged; there is no second definition anywhere.
pub use blitzkrieg_data_model::{
    DataSource, ReplaySource, SegmentSource, SourceStats, TimedEvent, open_replay, open_replay_all,
};
pub use blitzkrieg_data_model::{event_at_ms, event_from_json, event_to_json};

/// Push side: where market-data events are recorded (live → archive).
pub trait DataSink {
    fn record(&mut self, ev: &DataEvent);
    fn flush(&mut self);
    /// Human-readable status for logs/diagnostics.
    fn describe(&self) -> String;
}

// ── archive writer (live → disk) ────────────────────────────────────────────

/// Append-only JSONL archive of the events the engine consumed.
///
/// Three bounds:
///
/// * `max_bytes` — session cap. `0` means unlimited. Reached → recording stops
///   and `dropped` counts the rest.
/// * `rotate_bytes` — segment size for 24/7 capture. `0` means never rotate.
///   Reached → the current file is renamed to a UTC-stamped sibling
///   (`events.jsonl` → `events.20260914T210000Z.jsonl`) and a fresh `path` is
///   opened, so a long-running archive stays in replayable chunks instead of
///   either growing unbounded or hitting the session cap and going dark.
/// * `min_free_bytes` — volume floor. `0` means no guard. Once segments have
///   been rotated away, the oldest ones are deleted while the volume holds fewer
///   free bytes than the floor; recording stops only when the floor cannot be
///   restored by deletion. The segment currently being written is never deleted.
pub struct EventArchive {
    path: PathBuf,
    file: BufWriter<File>,
    max_bytes: u64,
    rotate_bytes: u64,
    /// Stop before the filesystem drops below this many free bytes (0 = no guard).
    min_free_bytes: u64,
    /// Session totals (survive rotation).
    bytes: u64,
    events: u64,
    dropped: u64,
    /// Current segment totals (reset by rotation).
    segment_bytes: u64,
    segments: u64,
    /// Rotated segments awaiting reuse, oldest first — candidates for deletion
    /// when the `min_free_bytes` floor is breached. Populated at open from
    /// on-disk siblings (so a restart cleans legacy segments) and by `rotate`.
    /// The segment currently being written is never in this list.
    rotated_segments: Vec<PathBuf>,
    /// How many rotated segments were deleted to restore the disk floor.
    segments_deleted: u64,
    /// Venue time of the last recorded event, used to name rotated segments.
    last_at_ms: i64,
    stopped: bool,
    /// Why recording stopped (`"cap"`/`"disk"`/`"io"`), for diagnostics.
    stopped_reason: Option<String>,
    /// Caller clock (ms) of the last periodic flush, for `flush_if_due`.
    last_flush_ms: i64,
    /// Last measured free bytes on the archive volume. `status()` (panel
    /// `stats.archive`) reads only this cache — it must never call `statvfs`
    /// itself, because `Core::tick` at `--tick-ms 10` and `engine.stats` both
    /// sat on that path and a 10s `sample` of a long-running dry kernel showed
    /// `EventArchive::status` -> `free_bytes_at` -> `statvfs` as the hottest
    /// user stack (~20% CPU on an external volume).
    cached_free_bytes: AtomicU64,
    /// Caller clock of the last `statvfs`, for the <=1s refresh cadence.
    last_free_bytes_ms: AtomicI64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveStatus {
    pub path: String,
    pub events: u64,
    pub bytes: u64,
    pub dropped: u64,
    pub recording: bool,
    /// Size bound of one segment in bytes (`0` = rotation disabled).
    pub rotate_bytes: u64,
    /// Bytes in the segment currently being written.
    pub segment_bytes: u64,
    /// How many segments were completed by rotation (0 = still the first).
    pub segments: u64,
    /// How many rotated segments were deleted to restore the disk floor
    /// (`0` when `min_free_bytes` is 0 or never breached).
    pub segments_deleted: u64,
    /// Free bytes on the archive's filesystem. Cached: refreshed on open,
    /// rotation, disk-guard checks, and at most once a second from the tick
    /// flush cadence. `0` = not yet measured (or a non-unix / stat failure).
    pub free_bytes: u64,
    /// Why recording stopped, if it did: `"cap"` | `"disk"` | `"io"`.
    pub stopped_reason: Option<String>,
}

impl EventArchive {
    /// Open (append/create) an archive at `path` that never rotates. Prefer
    /// [`EventArchive::open_with_rotation`] for a long-running capture.
    pub fn open(path: &Path, max_bytes: u64) -> std::io::Result<Self> {
        Self::open_with_rotation(path, max_bytes, 0)
    }

    /// Open (append/create) an archive with `rotate_bytes` per segment.
    pub fn open_with_rotation(
        path: &Path,
        max_bytes: u64,
        rotate_bytes: u64,
    ) -> std::io::Result<Self> {
        Self::open_full(path, max_bytes, rotate_bytes, 0)
    }

    /// Full form: also refuse to spend the last `min_free_bytes` of the volume.
    ///
    /// A 24/7 capture writes tens of GB/day, so "cap the file" is not enough — a
    /// rotating archive with no session cap would happily fill the disk. Once a
    /// rotation has happened, the guard deletes the oldest rotated segments while
    /// the volume holds fewer free bytes than the floor, and stops recording only
    /// when the floor cannot be restored by deletion. The check runs once per
    /// rotation (cheap: one `statvfs`), never on the hot path.
    pub fn open_full(
        path: &Path,
        max_bytes: u64,
        rotate_bytes: u64,
        min_free_bytes: u64,
    ) -> std::io::Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        let owned = claim(&file);
        let mut bytes = file.metadata()?.len();
        // An interrupted write must not join the next session's first event.
        // Keep the tail intact so replay can count a truncated record.
        if owned && bytes > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
                bytes += 1;
            }
        }
        let free_bytes = free_bytes_at(path).unwrap_or(0);
        if min_free_bytes > 0 && free_bytes > 0 && free_bytes <= min_free_bytes {
            tracing::warn!(
                path = %path.display(),
                free_mb = free_bytes / (1024 * 1024),
                min_free_mb = min_free_bytes / (1024 * 1024),
                "event archive: volume already below the free-space floor — not recording"
            );
        }
        let mut archive = Self {
            path: path.to_path_buf(),
            file: BufWriter::new(file),
            max_bytes,
            rotate_bytes,
            min_free_bytes,
            bytes,
            events: 0,
            dropped: 0,
            segment_bytes: bytes,
            segments: 0,
            last_at_ms: 0,
            stopped: false,
            stopped_reason: None,
            last_flush_ms: i64::MIN / 2,
            rotated_segments: Self::rotated_siblings(path),
            segments_deleted: 0,
            cached_free_bytes: AtomicU64::new(0),
            last_free_bytes_ms: AtomicI64::new(i64::MIN / 2),
        };
        archive.measure_free_bytes();
        if !owned {
            archive.stop(
                "locked",
                "another process is already recording this archive",
            );
        }
        // A restart inherits every old segment left on disk. If the volume is
        // already below the floor, delete the oldest ones before recording a
        // single new byte of the new session.
        if !archive.stopped {
            archive.enforce_min_free();
        }
        Ok(archive)
    }

    /// Whether this archive is still accepting events. Cheap: no `statvfs`,
    /// no allocation. `Core::tick` uses this for the #669 stop-edge alert.
    pub fn recording(&self) -> bool {
        !self.stopped
    }

    pub fn status(&self) -> ArchiveStatus {
        ArchiveStatus {
            path: self.path.display().to_string(),
            events: self.events,
            bytes: self.bytes,
            dropped: self.dropped,
            recording: self.recording(),
            rotate_bytes: self.rotate_bytes,
            segment_bytes: self.segment_bytes,
            segments: self.segments,
            segments_deleted: self.segments_deleted,
            free_bytes: self.cached_free_bytes.load(Ordering::Relaxed),
            stopped_reason: self.stopped_reason.clone(),
        }
    }

    /// One `statvfs` of the archive volume; stores the result for `status()`.
    fn measure_free_bytes(&self) -> Option<u64> {
        let free = free_bytes_at(&self.path)?;
        self.cached_free_bytes.store(free, Ordering::Relaxed);
        Some(free)
    }

    /// Refresh the cached free-space reading at most once per `interval_ms`
    /// of the caller's clock. Safe to call from the 10ms tick path.
    pub fn refresh_free_bytes_if_due(&self, now_ms: i64, interval_ms: i64) {
        if now_ms.saturating_sub(self.last_free_bytes_ms.load(Ordering::Relaxed))
            < interval_ms.max(0)
        {
            return;
        }
        self.last_free_bytes_ms.store(now_ms, Ordering::Relaxed);
        let _ = self.measure_free_bytes();
    }

    /// Stop recording and remember why (surfaced in `engine.stats.archive`).
    fn stop(&mut self, reason: &str, detail: &str) {
        if !self.stopped {
            self.stopped = true;
            self.stopped_reason = Some(reason.to_string());
            tracing::warn!(path = %self.path.display(), reason, detail, "event archive stopped recording");
        }
    }

    /// Close the current segment under a UTC-stamped name and start a fresh one
    /// at the configured path. Rename-only: the rotated file is never altered.
    fn rotate(&mut self) {
        let rotated = next_segment_path(&self.path, self.last_at_ms);
        let wrote = self.segment_bytes;
        // 1. Close the current segment (fd must be released before the rename).
        let old = std::mem::replace(&mut self.file, BufWriter::new(sink_file()));
        let _ = old.into_inner().map(|mut f| f.flush());
        // 2. Move it aside.
        if let Err(e) = std::fs::rename(&self.path, &rotated) {
            tracing::warn!(
                path = %self.path.display(),
                target = %rotated.display(),
                error = %e,
                "event archive: rotate failed; keeping the current segment open"
            );
            return;
        }
        // Remember the closed segment so the disk floor can delete it later.
        self.rotated_segments.push(rotated.clone());
        // 3. Reopen the configured path for the next segment.
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(f) => {
                if !claim(&f) {
                    // Someone else grabbed the path between the rename and here.
                    // Appending anyway would interleave two writers' lines.
                    self.stop("locked", "another process took the archive during rotate");
                    return;
                }
                self.file = BufWriter::new(f);
                self.segment_bytes = 0;
                self.segments += 1;
                tracing::info!(
                    path = %self.path.display(),
                    rotated = %rotated.display(),
                    bytes = wrote,
                    segment = self.segments,
                    "event archive rotated"
                );
            }
            Err(e) => {
                // Nothing can be written any more; stop loudly rather than
                // silently dropping the rest of the stream.
                self.stop("io", &format!("cannot reopen after rotate: {e}"));
            }
        }
    }

    /// Whether the volume still has room for another segment, judged once per
    /// rotation. A guard that cannot read the filesystem never blocks recording.
    fn disk_ok(&self) -> bool {
        if self.min_free_bytes == 0 {
            return true;
        }
        match self.measure_free_bytes() {
            Some(free) => free > self.min_free_bytes,
            None => true,
        }
    }

    /// Delete the oldest rotated segments while the volume holds fewer free
    /// bytes than `min_free_bytes`. Only closed, rotated siblings are
    /// candidates — the segment currently being written is never deleted.
    /// Returns how many segments were removed; a guard that cannot read the
    /// filesystem deletes nothing.
    fn enforce_min_free(&mut self) -> u64 {
        if self.min_free_bytes == 0 || self.stopped || self.rotated_segments.is_empty() {
            return 0;
        }
        let mut removed = 0u64;
        while !self.rotated_segments.is_empty() {
            let free = match self.measure_free_bytes() {
                Some(free) => free,
                None => return removed,
            };
            if free >= self.min_free_bytes {
                return removed;
            }
            let oldest = self.rotated_segments.remove(0);
            match std::fs::remove_file(&oldest) {
                Ok(()) => {
                    removed += 1;
                    self.segments_deleted += 1;
                    tracing::info!(
                        path = %oldest.display(),
                        free_mb = free / (1024 * 1024),
                        min_free_mb = self.min_free_bytes / (1024 * 1024),
                        "event archive: deleted old segment for the disk floor"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        path = %oldest.display(),
                        error = %e,
                        "event archive: cannot delete old segment for the disk floor"
                    );
                    return removed;
                }
            }
        }
        removed
    }

    /// This archive's already-rotated siblings in the same directory, oldest
    /// first (name sort is write order because the UTC stamps are
    /// zero-padded). The live path itself is never included; a restart inherits
    /// whatever old segments were left on disk.
    fn rotated_siblings(path: &Path) -> Vec<PathBuf> {
        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Vec::new();
        };
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            return Vec::new();
        };
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let ext_suffix = if ext.is_empty() {
            String::new()
        } else {
            format!(".{ext}")
        };
        let live = path.file_name().unwrap().to_string_lossy();
        let mut out: Vec<PathBuf> = std::fs::read_dir(parent)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name().and_then(|s| s.to_str()).is_some_and(|name| {
                        name != live
                            && name.starts_with(&format!("{stem}."))
                            && name.ends_with(&ext_suffix)
                    })
            })
            .collect();
        out.sort();
        out
    }

    /// Record `ev` at an explicit replay timestamp (`at`), overriding the event's
    /// own `now_ms`. The live core stamps this with the event's venue time (the
    /// clock the engine decided on); `now_ms` is only a fallback for a source
    /// that left the event timestamp unset.
    pub fn record_at(&mut self, at: i64, ev: &DataEvent) {
        if at == event_at_ms(ev) {
            self.record(ev);
        } else {
            self.record(&stamped_event(at, ev));
        }
    }

    /// Flush at most once per `interval_ms` of the caller's clock, so a reader of
    /// the live file (or an operator tailing it) sees events without waiting for
    /// the BufWriter to fill. Returns whether a flush happened.
    pub fn flush_if_due(&mut self, now_ms: i64, interval_ms: i64) -> bool {
        if self.stopped || self.events == 0 {
            return false;
        }
        if now_ms.saturating_sub(self.last_flush_ms) < interval_ms.max(0) {
            return false;
        }
        self.last_flush_ms = now_ms;
        if let Err(e) = self.file.flush() {
            tracing::warn!(error = %e, path = %self.path.display(), "event archive: flush failed");
        }
        true
    }
}

/// A copy of `ev` carrying `at` as its `now_ms`.
fn stamped_event(at: i64, ev: &DataEvent) -> DataEvent {
    let mut out = ev.clone();
    match &mut out {
        DataEvent::Book { now_ms, .. }
        | DataEvent::Books { now_ms, .. }
        | DataEvent::TopOfBook { now_ms, .. }
        | DataEvent::Spot { now_ms, .. }
        | DataEvent::RoundMarkets { now_ms, .. }
        | DataEvent::Trade { now_ms, .. }
        | DataEvent::Resolution { now_ms, .. }
        | DataEvent::Cashflow { now_ms, .. }
        | DataEvent::UnifiedMapping { now_ms, .. }
        | DataEvent::RoundEnd { now_ms } => *now_ms = at,
    }
    out
}

/// A writable sink used to park the file handle while a segment is renamed. It
/// is never written to (only swapped out again on the next open), so a temp path
/// is fine and keeps the rename off any shared state.
fn sink_file() -> File {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join(format!("bk-archive-sink-{}", std::process::id())))
        .unwrap_or_else(|_| {
            File::create(std::env::temp_dir().join("bk-archive-sink")).expect("temp sink")
        })
}

/// Take an exclusive advisory lock on the archive file. Two cores pointed at one
/// archive would interleave lines and (worse) rotate the file out from under each
/// other, so capture is single-writer by construction.
///
/// Returns false only when another process holds the lock. A platform or
/// filesystem without the lock API counts as "not held" — losing the guard is
/// better than silently recording nothing.
fn claim(file: &File) -> bool {
    match file.try_lock() {
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => false,
        Err(std::fs::TryLockError::Error(_)) => true,
    }
}

/// Free bytes on the filesystem holding `path` (None when unknowable, e.g. a
/// non-unix target or a stat failure). Used to keep a 24/7 capture from filling
/// the volume.
fn free_bytes_at(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is a valid NUL-terminated path and `st` is only read after
        // statvfs reports success.
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut st) != 0 {
                return None;
            }
            Some(st.f_bavail as u64 * st.f_frsize as u64)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// `events.jsonl` + venue time 1757851200123 → `events.20250914T140000Z.jsonl`
/// (UTC). Falls back to a numeric stamp when the time cannot be decoded.
///
/// `pub(crate)` so the intent-audit sink can name its rotated segments with
/// the same disambiguation discipline (`arbitration/audit.rs`).
pub(crate) fn next_segment_path(path: &Path, at_ms: i64) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "events".into());
    let ext = path.extension().map(|s| s.to_string_lossy().to_string());
    let name = match utc_stamp(at_ms) {
        Some(stamp) => format!("{stem}.{stamp}"),
        None => format!("{stem}.{at_ms}"),
    };
    let file = match ext {
        Some(e) if !e.is_empty() => format!("{name}.{e}"),
        _ => name,
    };
    let candidate = path.with_file_name(file);
    // Two rotations can land in the same second (a small threshold, or a burst),
    // and the second rename would silently clobber the first segment. Disambiguate
    // until the name is free — a rename target must never exist. The suffix is
    // zero-padded so a lexicographic sort of segment names still matches write
    // order (`-0010` must not sort before `-0002`).
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..10_000u32 {
        let alt = match (
            utc_stamp(at_ms),
            path.extension().map(|s| s.to_string_lossy().to_string()),
        ) {
            (Some(stamp), Some(e)) if !e.is_empty() => format!("{stem}.{stamp}-{n:04}.{e}"),
            (Some(stamp), _) => format!("{stem}.{stamp}-{n:04}"),
            (None, Some(e)) if !e.is_empty() => format!("{stem}.{at_ms}-{n:04}.{e}"),
            (None, _) => format!("{stem}.{at_ms}-{n:04}"),
        };
        let alt = path.with_file_name(alt);
        if !alt.exists() {
            return alt;
        }
    }
    candidate
}

/// `YYYYMMDDTHHMMSSZ` for a unix-ms instant. Hand-rolled UTC conversion so the
/// core keeps no date-library dependency for one filename.
///
/// `pub(crate)` since #199: the data-directory lock file records a human-readable
/// `started_at` for whoever reads it during an incident, and that is the same
/// one-spelling rule as the archive's segment names — one UTC formatter in the
/// crate, not two that can drift apart.
pub(crate) fn utc_stamp(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    let secs = ms / 1000;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Howard Hinnant's civil_from_days, shifted to the 1970 epoch.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    Some(format!("{y:04}{m:02}{d:02}T{h:02}{mi:02}{s:02}Z"))
}

impl DataSink for EventArchive {
    fn record(&mut self, ev: &DataEvent) {
        if self.stopped {
            self.dropped += 1;
            return;
        }
        let mut line = match serde_json::to_string(&event_to_json(ev)) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "event archive: encode failed; event dropped");
                self.dropped += 1;
                return;
            }
        };
        // Large books bypass BufWriter. Never buffer the newline separately.
        line.push('\n');
        let n = line.len() as u64;
        if let Err(e) = self.file.write_all(line.as_bytes()) {
            let msg = format!("write failed: {e}");
            self.dropped += 1;
            self.stop("io", &msg);
            return;
        }
        self.events += 1;
        self.bytes += n;
        self.segment_bytes += n;
        self.last_at_ms = event_at_ms(ev);

        // Rotation first: a long capture must stay in replayable chunks instead of
        // growing until the session cap silences it.
        if self.rotate_bytes > 0 && self.segment_bytes >= self.rotate_bytes {
            self.rotate();
            // Floor first: a breached volume deletes the oldest rotated
            // segments (never the live one) before recording continues.
            self.enforce_min_free();
            // The free-space guard is evaluated at the one cheap boundary we have.
            if !self.disk_ok() {
                let free = free_bytes_at(&self.path).unwrap_or(0);
                self.stop("disk", &format!("free space {free} bytes below the floor"));
            }
        }
        if self.stopped {
            return;
        }
        if self.max_bytes > 0 && self.bytes >= self.max_bytes {
            // Circular overwrite when rotation is active: evict oldest rotated
            // segments to reclaim space and keep recording instead of stopping.
            if self.rotate_bytes > 0 && !self.rotated_segments.is_empty() {
                while self.bytes >= self.max_bytes && !self.rotated_segments.is_empty() {
                    let oldest = self.rotated_segments.remove(0);
                    let sz = std::fs::metadata(&oldest).map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(&oldest).is_ok() {
                        self.bytes = self.bytes.saturating_sub(sz);
                        self.segments_deleted += 1;
                        tracing::info!(
                            path = %oldest.display(),
                            freed_bytes = sz,
                            remaining_bytes = self.bytes,
                            cap_bytes = self.max_bytes,
                            "event archive: circular overwrite evicted oldest segment"
                        );
                    } else {
                        break;
                    }
                }
            }
            if self.bytes >= self.max_bytes {
                let _ = self.file.flush();
                let bytes = self.bytes;
                self.stop("cap", &format!("session cap {bytes} bytes reached"));
            }
        }
    }

    fn flush(&mut self) {
        if let Err(e) = self.file.flush() {
            tracing::warn!(error = %e, path = %self.path.display(), "event archive: flush failed");
        }
        self.last_flush_ms = i64::MIN / 2;
    }

    fn describe(&self) -> String {
        let s = self.status();
        format!(
            "archive {} ({} events, {} bytes{})",
            s.path,
            s.events,
            s.bytes,
            if s.recording {
                ""
            } else {
                ", recording stopped"
            }
        )
    }
}

#[cfg(test)]
mod tests;
