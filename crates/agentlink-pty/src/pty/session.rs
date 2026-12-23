//! Session state shared by the ConPTY backend and the in-memory echo backend.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use thiserror::Error;

use crate::protocol_shim::{runtime_state, HubToPhone, PhoneToHub};
use crate::replay::{ReplayBuffer, DEFAULT_MAX_BYTES, DEFAULT_MAX_FRAMES};
use crate::zcode::ensure_cwd;

use super::native;

pub const DETACHED_IDLE_TTL_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("cwd is outside the allowed project roots")]
    CwdNotAllowed,
    #[error("pty has exited")]
    Closed,
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("base64: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("{0}")]
    Message(String),
}

pub trait MonoClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonoClock for SystemClock {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

pub struct ManualClock {
    ms: AtomicU64,
}

impl ManualClock {
    pub fn new(ms: u64) -> Arc<Self> {
        Arc::new(Self {
            ms: AtomicU64::new(ms),
        })
    }

    pub fn advance(&self, by: u64) {
        self.ms.fetch_add(by, Ordering::SeqCst);
    }
}

impl MonoClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.ms.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
pub struct PtySpec {
    pub id: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub env: Vec<(String, String)>,
    pub allowed_roots: Vec<PathBuf>,
    pub max_frames: usize,
    pub max_bytes: usize,
}

impl PtySpec {
    pub fn new(
        program: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        allowed_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            id: "rt_pty".into(),
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            cols: 80,
            rows: 24,
            env: Vec::new(),
            allowed_roots,
            max_frames: DEFAULT_MAX_FRAMES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// The command the Windows acceptance test runs. Not launched on Linux.
pub fn windows_cmd_spec(cwd: PathBuf, allowed_roots: Vec<PathBuf>) -> PtySpec {
    let mut spec = PtySpec::new("cmd.exe", cwd, allowed_roots);
    spec.id = "rt_cmd".into();
    spec
}

pub fn native_backend_name() -> &'static str {
    if cfg!(windows) {
        "conpty"
    } else {
        "posix"
    }
}

pub(crate) struct Shared {
    buffer: Mutex<ReplayBuffer>,
    seq: AtomicU64,
    state: Mutex<String>,
    detached_at: Mutex<Option<u64>>,
    exit_code: Mutex<Option<i32>>,
    clock: Arc<dyn MonoClock>,
    pid: Mutex<Option<u32>>,
    size: Mutex<(u16, u16)>,
    finished: AtomicBool,
}

impl Shared {
    fn push(&self, frame: HubToPhone) {
        self.buffer.lock().expect("replay").push(frame);
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn push_state(&self, state: &str) {
        *self.state.lock().expect("state") = state.to_string();
        let seq = self.next_seq();
        self.push(HubToPhone::State {
            seq,
            state: state.to_string(),
        });
    }

    pub(crate) fn push_pty(&self, bytes: &[u8]) {
        if bytes.is_empty() || self.finished.load(Ordering::SeqCst) {
            return;
        }
        let seq = self.next_seq();
        self.push(HubToPhone::Pty {
            seq,
            data: STANDARD.encode(bytes),
        });
    }

    pub(crate) fn push_exit(&self, code: i32) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.exit_code.lock().expect("exit") = Some(code);
        self.push_state(runtime_state::EXITED);
        let seq = self.next_seq();
        self.push(HubToPhone::Exit { seq, code });
    }
}

pub(crate) trait PtyControl: Send {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), PtyError>;
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), PtyError>;
    fn kill(&mut self) -> Result<(), PtyError>;
}

pub struct PtySession {
    shared: Arc<Shared>,
    control: Mutex<Box<dyn PtyControl>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl PtySession {
    pub fn open_native(spec: PtySpec) -> Result<Self, PtyError> {
        native::open(spec, Arc::new(SystemClock::new()))
    }

    /// Echo backend with a controllable clock. Used to prove a 60s detach
    /// does not reap the runtime without sleeping for a minute.
    pub fn open_echo(spec: PtySpec, clock: Arc<dyn MonoClock>) -> Result<Self, PtyError> {
        check_cwd(&spec)?;
        let shared = Arc::new(Shared {
            buffer: Mutex::new(ReplayBuffer::new(spec.max_frames, spec.max_bytes)),
            seq: AtomicU64::new(0),
            state: Mutex::new(runtime_state::STARTING.into()),
            detached_at: Mutex::new(None),
            exit_code: Mutex::new(None),
            clock,
            pid: Mutex::new(Some(0)),
            size: Mutex::new((spec.cols, spec.rows)),
            finished: AtomicBool::new(false),
        });
        shared.push_state(runtime_state::STARTING);
        shared.push_state(runtime_state::READY);
        let control = EchoControl {
            shared: Arc::clone(&shared),
        };
        Ok(Self {
            shared,
            control: Mutex::new(Box::new(control)),
            threads: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn from_parts(
        shared: Arc<Shared>,
        control: Box<dyn PtyControl>,
        threads: Vec<JoinHandle<()>>,
    ) -> Self {
        Self {
            shared,
            control: Mutex::new(control),
            threads: Mutex::new(threads),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        *self.shared.pid.lock().expect("pid")
    }

    pub fn state(&self) -> String {
        self.shared.state.lock().expect("state").clone()
    }

    pub fn is_running(&self) -> bool {
        !self.shared.finished.load(Ordering::SeqCst)
    }

    pub fn size(&self) -> (u16, u16) {
        *self.shared.size.lock().expect("size")
    }

    pub fn last_seq(&self) -> u64 {
        self.shared.seq.load(Ordering::SeqCst)
    }

    pub fn detach(&self) {
        if self.shared.finished.load(Ordering::SeqCst) {
            return;
        }
        *self.shared.detached_at.lock().expect("detach") = Some(self.shared.clock.now_ms());
        self.shared.push_state(runtime_state::DETACHED);
    }

    pub fn replay(&self, after_seq: u64) -> Vec<HubToPhone> {
        self.shared.buffer.lock().expect("replay").after(after_seq)
    }

    /// Phone reattached. The process was never stopped. Returns frames the
    /// phone missed (`seq > after_seq`), including output produced while detached.
    pub fn attach(&self, after_seq: u64) -> Vec<HubToPhone> {
        let was_detached = self
            .shared
            .detached_at
            .lock()
            .expect("detach")
            .take()
            .is_some();
        if was_detached && !self.shared.finished.load(Ordering::SeqCst) {
            self.shared.push_state(runtime_state::READY);
        }
        self.replay(after_seq)
    }

    /// The hub calls this on its idle sweep. A detached PTY is kept for
    /// [`DETACHED_IDLE_TTL_MS`] (60 minutes). One minute is inside that window.
    pub fn reap_if_idle(&self) -> bool {
        if self.shared.finished.load(Ordering::SeqCst) {
            return false;
        }
        let state = self.state();
        if state == runtime_state::BUSY {
            return false;
        }
        let Some(since) = *self.shared.detached_at.lock().expect("detach") else {
            return false;
        };
        if self.shared.clock.now_ms().saturating_sub(since) < DETACHED_IDLE_TTL_MS {
            return false;
        }
        let _ = self.kill();
        true
    }

    pub fn handle_phone(&self, frame: &PhoneToHub) -> Result<(), PtyError> {
        match frame {
            PhoneToHub::Pty { data } => {
                let bytes = STANDARD.decode(data)?;
                self.write(&bytes)
            }
            PhoneToHub::Resize { cols, rows } => self.resize(*cols, *rows),
            PhoneToHub::Ack { seq } => {
                self.shared.buffer.lock().expect("replay").ack(*seq);
                Ok(())
            }
            PhoneToHub::Ping | PhoneToHub::Auth { .. } => Ok(()),
            PhoneToHub::Acp { .. } => Err(PtyError::Message(
                "ACP frames are for ACP runtimes; this runtime is a PTY".into(),
            )),
        }
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        if self.shared.finished.load(Ordering::SeqCst) {
            return Err(PtyError::Closed);
        }
        self.control.lock().expect("pty").write_all(bytes)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.control.lock().expect("pty").resize(cols, rows)?;
        *self.shared.size.lock().expect("size") = (cols, rows);
        Ok(())
    }

    pub fn kill(&self) -> Result<(), PtyError> {
        self.control.lock().expect("pty").kill()?;
        self.shared.push_exit(-1);
        Ok(())
    }

    pub fn text_after(&self, after_seq: u64) -> Result<String, PtyError> {
        let mut raw = Vec::new();
        for frame in self.replay(after_seq) {
            if let HubToPhone::Pty { data, .. } = frame {
                raw.extend(STANDARD.decode(data)?);
            }
        }
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if !self.shared.finished.load(Ordering::SeqCst) {
            let _ = self.control.lock().expect("pty").kill();
            self.shared.push_exit(-1);
        }
        // Detach reader threads so a blocked read cannot hang process teardown.
        let _ = self.threads.lock().expect("threads").drain(..);
    }
}

struct EchoControl {
    shared: Arc<Shared>,
}

impl PtyControl for EchoControl {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), PtyError> {
        self.shared.push_pty(bytes);
        Ok(())
    }

    fn resize(&mut self, _cols: u16, _rows: u16) -> Result<(), PtyError> {
        Ok(())
    }

    fn kill(&mut self) -> Result<(), PtyError> {
        Ok(())
    }
}

pub(crate) fn new_shared(
    spec: &PtySpec,
    clock: Arc<dyn MonoClock>,
    pid: Option<u32>,
) -> Arc<Shared> {
    let shared = Arc::new(Shared {
        buffer: Mutex::new(ReplayBuffer::new(spec.max_frames, spec.max_bytes)),
        seq: AtomicU64::new(0),
        state: Mutex::new(runtime_state::STARTING.into()),
        detached_at: Mutex::new(None),
        exit_code: Mutex::new(None),
        clock,
        pid: Mutex::new(pid),
        size: Mutex::new((spec.cols, spec.rows)),
        finished: AtomicBool::new(false),
    });
    shared.push_state(runtime_state::STARTING);
    shared
}

pub(crate) fn mark_ready(shared: &Shared) {
    shared.push_state(runtime_state::READY);
}

pub(crate) fn check_cwd(spec: &PtySpec) -> Result<(), PtyError> {
    ensure_cwd(&spec.cwd, &spec.allowed_roots).map_err(|_| PtyError::CwdNotAllowed)
}

pub trait PtyFallback: Send + Sync {
    fn open(&self, spec: PtySpec) -> Result<PtySession, PtyError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_shim::runtime_state;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> (PathBuf, PtySpec) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = agentlink_scratch::private_scratch_root().join(format!("agentlink-pty-{nanos}"));
        let cwd = root.join("work");
        fs::create_dir_all(&cwd).unwrap();
        let spec = PtySpec::new("echo", cwd, vec![root]);
        (spec.cwd.clone(), spec)
    }

    #[test]
    fn echoes_keystrokes_and_survives_a_one_minute_disconnect() {
        let (cwd, spec) = scratch();
        let clock = ManualClock::new(0);
        let session = PtySession::open_echo(spec, clock.clone() as Arc<dyn MonoClock>).unwrap();
        session
            .handle_phone(&PhoneToHub::Pty {
                data: STANDARD.encode(b"hello"),
            })
            .unwrap();
        assert!(session.text_after(0).unwrap().contains("hello"));
        let seq = session.last_seq();
        session.detach();
        assert_eq!(session.state(), runtime_state::DETACHED);
        clock.advance(60_000);
        assert!(
            !session.reap_if_idle(),
            "a 60s disconnect is inside the 60 minute idle TTL"
        );
        assert!(session.is_running());
        session
            .handle_phone(&PhoneToHub::Pty {
                data: STANDARD.encode(b"more"),
            })
            .unwrap();
        let missed = session.attach(seq);
        let text = session.text_after(seq).unwrap();
        assert!(
            text.contains("more"),
            "replay must include bytes typed while detached, got {text}"
        );
        assert!(missed.iter().any(|f| matches!(f, HubToPhone::Pty { .. })));
        assert_eq!(session.state(), runtime_state::READY);

        session
            .handle_phone(&PhoneToHub::Resize {
                cols: 100,
                rows: 40,
            })
            .unwrap();
        assert_eq!(session.size(), (100, 40));

        session.detach();
        clock.advance(DETACHED_IDLE_TTL_MS);
        assert!(session.reap_if_idle());
        assert!(!session.is_running());
        let _ = fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn ack_trims_and_refuses_cwd_outside_roots() {
        let (cwd, mut spec) = scratch();
        spec.max_frames = 50;
        let session = PtySession::open_echo(spec, ManualClock::new(0)).unwrap();
        session.write(b"abc").unwrap();
        let seq = session.last_seq();
        session.handle_phone(&PhoneToHub::Ack { seq }).unwrap();
        assert!(session.replay(0).iter().all(|f| f.seq() > seq));
        let outside = PtySpec::new(
            "echo",
            agentlink_scratch::private_scratch_root(),
            vec![cwd.clone()],
        );
        // The private scratch root is the parent of this work directory.
        // Using that root as cwd, with the work directory as the only allowed
        // root, must fail.
        match PtySession::open_echo(outside, ManualClock::new(0)) {
            Err(PtyError::CwdNotAllowed) => {}
            Err(err) => panic!("unexpected error: {err}"),
            Ok(_) => panic!("cwd outside allowed roots was accepted"),
        }
        let _ = fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn windows_probe_is_cmd_exe() {
        let spec = windows_cmd_spec(PathBuf::from("."), vec![PathBuf::from(".")]);
        assert_eq!(spec.program, PathBuf::from("cmd.exe"));
        assert_eq!(
            native_backend_name(),
            if cfg!(windows) { "conpty" } else { "posix" }
        );
    }
}
