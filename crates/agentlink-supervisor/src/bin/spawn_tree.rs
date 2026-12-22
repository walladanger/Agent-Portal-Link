//! Fixture used by supervisor tests.
//!
//! `--tree <dir>` spawns a child that spawns a grandchild. Each writes its pid.
//! `--exit <code> --marker <file>` appends a timestamp and exits with that code.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--grandchild") => grandchild(&args[1]),
        Some("--child") => child(&args[1]),
        Some("--tree") => tree(&args[1]),
        Some("--exit") => exit_mode(&args),
        Some("--stderr") => stderr_mode(&args),
        Some("--env") => env_mode(&args),
        _ => {
            eprintln!(
                "usage: spawn-tree --tree DIR | --exit CODE --marker FILE | --stderr TEXT | --env NAME --out FILE"
            );
            process::exit(2);
        }
    }
}

fn own_exe() -> PathBuf {
    // The parent passes this path. `current_exe` is not used: its result can be
    // changed by whoever launches the process.
    env::var_os("AGENTLINK_SPAWN_TREE_EXE")
        .map(PathBuf::from)
        .expect("AGENTLINK_SPAWN_TREE_EXE")
}

fn tree(dir: &str) {
    fs::create_dir_all(dir).ok();
    let exe = own_exe();
    pause();
    let mut child = Command::new(exe)
        .arg("--child")
        .arg(dir)
        .spawn()
        .expect("spawn child");
    let _ = fs::write(format!("{dir}/parent.pid"), process::id().to_string());
    let _ = child.wait();
    park();
}

fn child(dir: &str) {
    let exe = own_exe();
    pause();
    let mut grandchild = Command::new(exe)
        .arg("--grandchild")
        .arg(dir)
        .spawn()
        .expect("spawn grandchild");
    let _ = fs::write(format!("{dir}/child.pid"), process::id().to_string());
    let _ = grandchild.wait();
    park();
}

fn grandchild(dir: &str) {
    let _ = fs::write(format!("{dir}/grandchild.pid"), process::id().to_string());
    park();
}

fn exit_mode(args: &[String]) {
    let code: i32 = args
        .get(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let marker = args
        .iter()
        .position(|arg| arg == "--marker")
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
        .unwrap_or("marker.txt");
    if let Some(parent) = std::path::Path::new(marker).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(marker)
        .expect("marker");
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let _ = writeln!(file, "{millis}");
    process::exit(code);
}

fn stderr_mode(args: &[String]) {
    let text = args.get(1).map(String::as_str).unwrap_or("");
    eprintln!("{text}");
}

fn env_mode(args: &[String]) {
    let name = args.get(1).map(String::as_str).unwrap_or("");
    let out = args
        .iter()
        .position(|arg| arg == "--out")
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
        .unwrap_or("env-out.txt");
    let value = env::var(name).unwrap_or_default();
    if let Some(parent) = std::path::Path::new(out).parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(out, value).expect("env out");
}

fn pause() {
    if let Ok(value) = env::var("AGENTLINK_TREE_DELAY_MS") {
        if let Ok(ms) = value.parse::<u64>() {
            thread::sleep(Duration::from_millis(ms));
        }
    }
}

fn park() {
    loop {
        thread::sleep(Duration::from_secs(30));
    }
}
