//! Native PTY. Windows uses ConPTY through `portable-pty`. Other targets use
//! the POSIX pty from the same crate so tests can spawn a real process.

use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;

use portable_pty::{CommandBuilder, PtySize};

use super::session::{
    check_cwd, mark_ready, new_shared, MonoClock, PtyControl, PtyError, PtyFallback, PtySession,
    PtySpec,
};

pub struct ConPtyFallback;

impl PtyFallback for ConPtyFallback {
    fn open(&self, spec: PtySpec) -> Result<PtySession, PtyError> {
        open(spec, Arc::new(super::session::SystemClock::new()))
    }
}

pub(crate) fn open(spec: PtySpec, clock: Arc<dyn MonoClock>) -> Result<PtySession, PtyError> {
    check_cwd(&spec)?;
    let system = portable_pty::native_pty_system();
    let pair = system
        .openpty(PtySize {
            rows: spec.rows,
            cols: spec.cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| PtyError::Message(err.to_string()))?;

    let mut command = CommandBuilder::new(spec.program.clone());
    command.args(spec.args.clone());
    command.cwd(spec.cwd.clone());
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| PtyError::Message(err.to_string()))?;
    let pid = child.process_id();
    let killer = child.clone_killer();
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| PtyError::Message(err.to_string()))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|err| PtyError::Message(err.to_string()))?;

    let shared = new_shared(&spec, clock, pid);
    mark_ready(&shared);

    let shared_read = Arc::clone(&shared);
    let reader_thread = thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => shared_read.push_pty(&buf[..n]),
            }
        }
    });

    let shared_wait = Arc::clone(&shared);
    let wait_thread = thread::spawn(move || {
        let mut child = child;
        let code = match child.wait() {
            Ok(status) => exit_code(&status),
            Err(_) => -1,
        };
        shared_wait.push_exit(code);
    });

    let control = NativeControl {
        writer,
        master: pair.master,
        killer,
    };
    Ok(PtySession::from_parts(
        shared,
        Box::new(control),
        vec![reader_thread, wait_thread],
    ))
}

fn exit_code(status: &portable_pty::ExitStatus) -> i32 {
    status.exit_code() as i32
}

struct NativeControl {
    writer: Box<dyn Write + Send>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl PtyControl for NativeControl {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), PtyError> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| PtyError::Message(err.to_string()))
    }

    fn kill(&mut self) -> Result<(), PtyError> {
        self.killer
            .kill()
            .map_err(|err| PtyError::Message(err.to_string()))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn real_pty_echoes_and_stays_alive_across_detach() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-pty-real-{nanos}"));
        let cwd = root.join("work");
        fs::create_dir_all(&cwd).unwrap();
        let mut spec = PtySpec::new("/bin/sh", cwd.clone(), vec![root.clone()]);
        spec.args = vec![
            "-c".into(),
            "printf 'READY\\n'; while IFS= read -r line; do printf 'ECHO:%s\\n' \"$line\"; done"
                .into(),
        ];
        let session = match open(spec, Arc::new(super::super::session::SystemClock::new())) {
            Ok(session) => session,
            Err(err) => {
                let _ = fs::remove_dir_all(&root);
                panic!("posix pty failed to open: {err}");
            }
        };
        wait_for(&session, "READY");
        session.write(b"hello\n").unwrap();
        wait_for(&session, "ECHO:hello");
        let seq = session.last_seq();
        let pid = session.pid().expect("pid");
        session.detach();
        assert!(session.is_running());
        session.write(b"side\n").unwrap();
        thread::sleep(Duration::from_millis(250));
        assert!(process_alive(pid), "pty process must survive detach");
        let text = session.text_after(seq).unwrap();
        assert!(
            text.contains("ECHO:side"),
            "output during detach must be replayed, got {text:?}"
        );
        let _ = session.attach(seq);
        drop(session);
        let _ = fs::remove_dir_all(&root);
    }

    fn wait_for(session: &PtySession, needle: &str) {
        let start = Instant::now();
        loop {
            let text = session.text_after(0).unwrap();
            if text.contains(needle) {
                return;
            }
            if start.elapsed() > Duration::from_secs(3) {
                panic!("timed out waiting for {needle:?} in {text:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn process_alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    #[ignore = "ConPTY echo requires an interactive console; runs in CI"]
    fn cmd_exe_echoes_keystrokes() {
        let cwd = agentlink_scratch::private_scratch_root();
        let spec = super::super::windows_cmd_spec(cwd.clone(), vec![cwd]);
        let session = open(
            spec,
            std::sync::Arc::new(super::super::session::SystemClock::new()),
        )
        .expect("conpty");
        session.write(b"echo AGENTLINK_OK\r\n").unwrap();
        let start = std::time::Instant::now();
        loop {
            let text = session.text_after(0).unwrap();
            if text.contains("AGENTLINK_OK") {
                break;
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("cmd.exe did not echo, got {text:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let seq = session.last_seq();
        session.detach();
        thread::sleep(Duration::from_millis(250));
        assert!(session.is_running());
        session.write(b"echo STILL_THERE\r\n").unwrap();
        thread::sleep(Duration::from_millis(300));
        let missed = session.text_after(seq).unwrap();
        assert!(missed.contains("STILL_THERE"), "{missed:?}");
        assert_eq!(super::super::native_backend_name(), "conpty");
    }
}
