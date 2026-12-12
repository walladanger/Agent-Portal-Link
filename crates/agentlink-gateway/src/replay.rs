use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

/// One hub -> phone envelope. `seq` is also embedded in `body`.
#[derive(Debug, Clone, PartialEq)]
pub struct SequencedFrame {
    pub seq: u64,
    pub body: Value,
}

#[derive(Debug)]
enum OutKind {
    Acp(Value),
    State(Value),
    Pty(String),
    Exit(i32),
}

pub struct ReplayBuffer {
    mem: VecDeque<Stored>,
    mem_bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    next_seq: u64,
    acked: u64,
    spill_path: PathBuf,
    spill: Option<File>,
    spill_index: Vec<SpillRec>,
    spill_start: usize,
    /// Total bytes currently held in the spill file (from `spill_start` on).
    spill_bytes: usize,
    /// Bytes of dropped records still sitting before `spill_start`; they are
    /// reclaimed by compaction once they exceed the cap, which bounds the
    /// physical file at roughly twice `max_spill_bytes` plus one frame.
    dead_bytes: usize,
    max_spill_bytes: usize,
}

struct Stored {
    seq: u64,
    body: Value,
    bytes: usize,
}

struct SpillRec {
    seq: u64,
    offset: u64,
    len: u32,
}

impl ReplayBuffer {
    pub fn open(
        path: PathBuf,
        max_frames: usize,
        max_bytes: usize,
        max_spill_bytes: usize,
    ) -> Self {
        Self {
            mem: VecDeque::new(),
            mem_bytes: 0,
            max_frames: max_frames.max(1),
            max_bytes: max_bytes.max(1),
            next_seq: 1,
            acked: 0,
            spill_path: path,
            spill: None,
            spill_index: Vec::new(),
            spill_start: 0,
            spill_bytes: 0,
            dead_bytes: 0,
            max_spill_bytes: max_spill_bytes.max(1),
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    #[allow(dead_code)]
    pub fn spilled_len(&self) -> usize {
        self.spill_index.len().saturating_sub(self.spill_start)
    }

    pub fn push_acp(&mut self, msg: Value) -> SequencedFrame {
        self.append(OutKind::Acp(msg))
    }

    pub fn push_state(&mut self, state: impl Into<Value>) -> SequencedFrame {
        self.append(OutKind::State(state.into()))
    }

    /// Phone PTY bytes (WP-07) use the same sequenced buffer as ACP frames.
    #[allow(dead_code)]
    pub fn push_pty(&mut self, data: String) -> SequencedFrame {
        self.append(OutKind::Pty(data))
    }

    pub fn push_exit(&mut self, code: i32) -> SequencedFrame {
        self.append(OutKind::Exit(code))
    }

    pub fn ack(&mut self, seq: u64) {
        if seq <= self.acked {
            return;
        }
        let seq = seq.min(self.last_seq());
        self.acked = seq;
        while self.mem.front().is_some_and(|f| f.seq <= seq) {
            if let Some(frame) = self.mem.pop_front() {
                self.mem_bytes = self.mem_bytes.saturating_sub(frame.bytes);
            }
        }
        while let Some(rec) = self
            .spill_index
            .get(self.spill_start)
            .filter(|rec| rec.seq <= seq)
        {
            self.spill_bytes = self.spill_bytes.saturating_sub(rec.len as usize);
            self.dead_bytes += rec.len as usize;
            self.spill_start += 1;
        }
        self.maybe_compact();
    }

    pub fn after(&mut self, after_seq: u64) -> Vec<SequencedFrame> {
        let mut out = Vec::new();
        let spilled: Vec<(u64, u64, u32)> = self.spill_index[self.spill_start..]
            .iter()
            .filter(|rec| rec.seq > after_seq)
            .map(|rec| (rec.seq, rec.offset, rec.len))
            .collect();
        for (seq, offset, len) in spilled {
            if let Some(body) = self.read_at(offset, len) {
                out.push(SequencedFrame { seq, body });
            }
        }
        for frame in &self.mem {
            if frame.seq > after_seq {
                out.push(SequencedFrame {
                    seq: frame.seq,
                    body: frame.body.clone(),
                });
            }
        }
        out
    }

    fn append(&mut self, kind: OutKind) -> SequencedFrame {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let body = match kind {
            OutKind::Acp(msg) => json!({"t": "acp", "seq": seq, "msg": msg}),
            OutKind::State(state) => json!({"t": "state", "seq": seq, "state": state}),
            OutKind::Pty(data) => json!({"t": "pty", "seq": seq, "data": data}),
            OutKind::Exit(code) => json!({"t": "exit", "seq": seq, "code": code}),
        };
        let bytes = serde_json::to_vec(&body).map(|v| v.len()).unwrap_or(0);
        self.mem.push_back(Stored {
            seq,
            body: body.clone(),
            bytes,
        });
        self.mem_bytes = self.mem_bytes.saturating_add(bytes);
        self.spill_overflow();
        SequencedFrame { seq, body }
    }

    fn spill_overflow(&mut self) {
        while self.mem.len() > self.max_frames || self.mem_bytes > self.max_bytes {
            let Some(front) = self.mem.pop_front() else {
                break;
            };
            self.mem_bytes = self.mem_bytes.saturating_sub(front.bytes);
            if !self.write_spill(front) {
                break;
            }
        }
        // Dropped spill records accumulate a dead file prefix; reclaim it
        // here (not only on ack) so the physical file stays bounded while a
        // phone keeps receiving without acknowledging.
        self.maybe_compact();
    }

    /// Drop the oldest spilled records until `frame` fits under the spill
    /// byte cap. Returns false when even a single frame exceeds the cap; the
    /// caller then keeps it in memory (which is itself bounded by
    /// `max_frames`/`max_bytes`).
    fn make_spill_room(&mut self, bytes: usize) -> bool {
        while self.spill_bytes + bytes > self.max_spill_bytes
            && self.spill_start < self.spill_index.len()
        {
            let rec = &self.spill_index[self.spill_start];
            self.spill_bytes = self.spill_bytes.saturating_sub(rec.len as usize);
            self.dead_bytes += rec.len as usize;
            self.spill_start += 1;
        }
        self.spill_bytes + bytes <= self.max_spill_bytes
    }

    fn write_spill(&mut self, frame: Stored) -> bool {
        let len = serde_json::to_vec(&frame.body)
            .map(|v| v.len())
            .unwrap_or(0);
        if !self.make_spill_room(len + 1) {
            // The frame exceeds the whole spill cap on its own, so there is no
            // bounded home for it: drop it (oldest-first overflow). Pushing it
            // back into `mem` would leave `mem` over `max_frames`/`max_bytes`
            // and let it grow without bound on every later push.
            return true;
        }
        if self.ensure_file().is_err() {
            self.mem_bytes = self.mem_bytes.saturating_add(frame.bytes);
            self.mem.push_front(frame);
            return false;
        }
        let Some(file) = self.spill.as_mut() else {
            self.mem_bytes = self.mem_bytes.saturating_add(frame.bytes);
            self.mem.push_front(frame);
            return false;
        };
        let bytes = serde_json::to_vec(&frame.body).unwrap_or_default();
        if file.seek(SeekFrom::End(0)).is_err() {
            self.mem_bytes = self.mem_bytes.saturating_add(frame.bytes);
            self.mem.push_front(frame);
            return false;
        }
        let offset = file.stream_position().unwrap_or(0);
        if file.write_all(&bytes).is_err()
            || file.write_all(b"\n").is_err()
            || file.flush().is_err()
        {
            self.mem_bytes = self.mem_bytes.saturating_add(frame.bytes);
            self.mem.push_front(frame);
            return false;
        }
        let len = bytes.len() as u32 + 1; // the trailing newline
        self.spill_index.push(SpillRec {
            seq: frame.seq,
            offset,
            len,
        });
        self.spill_bytes += len as usize;
        true
    }

    fn ensure_file(&mut self) -> std::io::Result<()> {
        if self.spill.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.spill_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.spill_path)?;
        self.spill = Some(file);
        Ok(())
    }

    fn read_at(&mut self, offset: u64, len: u32) -> Option<Value> {
        let file = self.spill.as_mut()?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0_u8; len as usize];
        file.read_exact(&mut buf).ok()?;
        serde_json::from_slice(&buf).ok()
    }

    /// Rewrites the spill file with only the live records. Runs when enough
    /// records have been dropped (by count or by bytes) that the dead prefix
    /// would otherwise let the physical file grow past ~2x the cap.
    fn maybe_compact(&mut self) {
        if self.spill_start < 64 && self.dead_bytes <= self.max_spill_bytes {
            return;
        }
        let recs: Vec<(u64, u64, u32)> = self.spill_index[self.spill_start..]
            .iter()
            .map(|rec| (rec.seq, rec.offset, rec.len))
            .collect();
        let live: Vec<Stored> = recs
            .into_iter()
            .filter_map(|(seq, offset, len)| {
                let body = self.read_at(offset, len)?;
                Some(Stored {
                    seq,
                    bytes: len as usize,
                    body,
                })
            })
            .collect();
        {
            let Some(file) = self.spill.as_mut() else {
                return;
            };
            if file.set_len(0).is_err() || file.seek(SeekFrom::Start(0)).is_err() {
                return;
            }
        }
        self.spill_index.clear();
        self.spill_start = 0;
        self.spill_bytes = 0;
        self.dead_bytes = 0;
        for frame in live {
            let _ = self.write_spill(frame);
        }
    }
}

impl Drop for ReplayBuffer {
    fn drop(&mut self) {
        // Close the spill handle, then remove the file. Drop runs only when the
        // last holder of the buffer goes away — the session task and every
        // attached socket — so the spill file is deleted exactly once, after all
        // readers have finished. This avoids both orphaned files (a delete that
        // raced a slow socket and gave up) and a premature unlink on POSIX (which
        // removes an open file, so a draining socket could lose spilled history).
        //
        // The handle is closed first, so removal is deterministic; no retry loop
        // is needed (Drop cannot await, and the per-runtime path is unique). A
        // non-NotFound failure is logged rather than silently discarded.
        self.spill = None;
        if let Err(err) = std::fs::remove_file(&self.spill_path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    error = %err,
                    path = %self.spill_path.display(),
                    "failed to remove replay spill file"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReplayBuffer;
    use serde_json::json;

    #[test]
    fn replays_in_order_and_ack_trims() {
        let dir = tempfile::tempdir().unwrap();
        let mut buf = ReplayBuffer::open(
            dir.path().join("r.jsonl"),
            100,
            1024 * 1024,
            64 * 1024 * 1024,
        );
        let a = buf.push_acp(json!({"n": 1}));
        let b = buf.push_acp(json!({"n": 2}));
        let c = buf.push_state(json!("ready"));
        assert_eq!(a.seq, 1);
        assert_eq!(b.seq, 2);
        assert_eq!(c.seq, 3);
        let all = buf.after(0);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].body["msg"]["n"], 1);
        assert_eq!(all[2].body["state"], "ready");
        buf.ack(2);
        let rest = buf.after(0);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].seq, 3);
        assert!(buf.after(3).is_empty());
    }

    #[test]
    fn spills_to_disk_and_replays_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spill.jsonl");
        let mut buf = ReplayBuffer::open(path.clone(), 3, 20 * 1024 * 1024, 64 * 1024 * 1024);
        for i in 0..10 {
            buf.push_acp(json!({"n": i}));
        }
        assert!(buf.spilled_len() >= 7);
        assert!(path.exists());
        let frames = buf.after(0);
        assert_eq!(frames.len(), 10);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.seq, (i as u64) + 1);
            assert_eq!(frame.body["msg"]["n"], i);
        }
        buf.ack(4);
        let frames = buf.after(0);
        assert!(frames.iter().all(|f| f.seq > 4));
        assert_eq!(frames.len(), 6);
    }

    #[test]
    fn byte_cap_spills() {
        let dir = tempfile::tempdir().unwrap();
        let mut buf = ReplayBuffer::open(dir.path().join("b.jsonl"), 10_000, 80, 64 * 1024 * 1024);
        for i in 0..6 {
            buf.push_acp(json!({"n": i, "pad": "xxxxxxxxxxxxxxxx"}));
        }
        assert!(buf.spilled_len() > 0);
        assert_eq!(buf.after(0).len(), 6);
    }

    #[test]
    fn spill_file_stays_under_the_byte_cap_and_drops_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        // A small memory byte cap forces frames into the spill file; a 120-byte
        // spill cap then holds only a few of them.
        let mut buf = ReplayBuffer::open(dir.path().join("cap.jsonl"), 10_000, 80, 120);
        for i in 0..8 {
            buf.push_acp(json!({"n": i}));
        }
        let frames = buf.after(0);
        // The newest frames survive; the oldest spilled ones were dropped.
        assert!(frames.len() >= 3, "newest frames must survive: {frames:?}");
        assert!(
            frames.len() < 8,
            "the cap must drop old spill records: {frames:?}"
        );
        let seqs: Vec<u64> = frames.iter().map(|f| f.seq).collect();
        let mut ordered = seqs.clone();
        ordered.sort_unstable();
        assert_eq!(seqs, ordered);
        assert_eq!(frames.last().unwrap().body["msg"]["n"], 7);

        // Keep pushing without any ack: the dead file prefix must be compacted
        // away, so the physical file stays bounded at ~2x the cap plus a frame.
        for i in 8..40 {
            buf.push_acp(json!({"n": i}));
        }
        let frames = buf.after(0);
        assert_eq!(frames.last().unwrap().body["msg"]["n"], 39);
        let file_len = std::fs::metadata(dir.path().join("cap.jsonl"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(
            file_len <= 120 * 2 + 64,
            "spill file grew to {file_len} bytes"
        );
    }

    #[test]
    fn ack_keeps_the_spill_byte_accounting_honest() {
        let dir = tempfile::tempdir().unwrap();
        let mut buf = ReplayBuffer::open(dir.path().join("acc.jsonl"), 3, 64 * 1024 * 1024, 512);
        for i in 0..8 {
            buf.push_acp(json!({"n": i}));
        }
        let before = buf.spill_bytes;
        assert!(before > 0);
        // Ack everything: the live spill window empties and so does its byte count.
        buf.ack(buf.last_seq());
        assert_eq!(buf.spill_bytes, 0);
        assert!(buf.after(0).is_empty());
    }

    #[test]
    fn oversize_frames_are_dropped_so_memory_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        // Spill cap smaller than any single frame, so frames cannot spill:
        // they must be dropped, not pushed back into `mem` (which would grow
        // without bound). `max_frames = 4` keeps the bound tight.
        let mut buf = ReplayBuffer::open(dir.path().join("big.jsonl"), 4, 64 * 1024 * 1024, 60);
        for i in 0..200 {
            buf.push_acp(json!({"n": i, "pad": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}));
        }
        assert_eq!(buf.mem.len(), 4, "memory must stay bounded at max_frames");
        let frames = buf.after(0);
        assert_eq!(frames.len(), 4);
        assert_eq!(frames.first().unwrap().seq, 197);
        assert_eq!(frames.last().unwrap().body["msg"]["n"], 199);
    }

    #[test]
    fn dropping_the_buffer_deletes_the_spill_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.jsonl");
        {
            let mut buf = ReplayBuffer::open(path.clone(), 2, 64 * 1024 * 1024, 64 * 1024 * 1024);
            for i in 0..5 {
                buf.push_acp(json!({"n": i}));
            }
            assert!(
                path.exists(),
                "spill file must exist while the buffer is alive"
            );
        }
        assert!(
            !path.exists(),
            "spill file must be deleted when the buffer drops"
        );
    }
}
