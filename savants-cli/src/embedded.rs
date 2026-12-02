//! Embedded graph engine manager — starts the Savants memory backend as a subprocess.
//!
//! Eliminates the need for any external graph database. The user runs
//! `savants up` and the graph "just works."

use std::env;
use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use colored::*;

const DEFAULT_PORT: u16 = 6379;

pub struct EmbeddedEngine {
    pub port: u16,
}

impl EmbeddedEngine {
    pub fn new() -> Self {
        let port = env::var("SAVANTS_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        Self { port }
    }

    /// Ensure memory engine is running. Starts it if not already up.
    /// Returns true if we started it, false if it was already running.
    pub fn ensure_running(&self) -> Result<bool, String> {
        // Already running?
        if self.is_running() {
            return Ok(false);
        }

        // Find binaries
        let redis_bin = find_redis_binary()
            .ok_or("Could not find redis-server. Install Redis or run the savants installer.")?;
        let engine_module = find_engine_module();

        // Ensure data directory
        let data_dir = savants_home().join("data");
        fs::create_dir_all(&data_dir).map_err(|e| format!("mkdir failed: {}", e))?;

        // Build command
        let mut cmd = Command::new(&redis_bin);
        cmd.arg("--port").arg(self.port.to_string())
            .arg("--daemonize").arg("no")
            .arg("--dir").arg(data_dir.to_str().unwrap())
            .arg("--dbfilename").arg("savants.rdb")
            .arg("--save").arg("60").arg("1")
            .arg("--loglevel").arg("warning");

        if let Some(ref module) = engine_module {
            cmd.arg("--loadmodule").arg(module);
        }

        // Set LD_LIBRARY_PATH for libgomp (needed by memory engine on NixOS)
        let mut env_vars = env::vars().collect::<Vec<_>>();
        if let Some(gomp_dir) = find_libgomp() {
            let existing = env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let new_path = if existing.is_empty() {
                gomp_dir
            } else {
                format!("{}:{}", gomp_dir, existing)
            };
            env_vars.retain(|(k, _)| k != "LD_LIBRARY_PATH");
            env_vars.push(("LD_LIBRARY_PATH".to_string(), new_path));
        }

        let log_file = savants_home().join("savants-engine.log");
        let log = fs::File::create(&log_file).map_err(|e| format!("log create: {}", e))?;

        // Outlive the shell that started us: see crate::daemonize.
        #[cfg(unix)]
        crate::daemonize::detach_into_new_session(&mut cmd);

        let child = cmd
            .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to start redis-server: {}", e))?;

        // Write PID and port so other commands can find the running instance
        let pid_file = savants_home().join("savants.pid");
        let _ = fs::write(&pid_file, child.id().to_string());
        let port_file = savants_home().join("savants.port");
        let _ = fs::write(&port_file, self.port.to_string());

        // Wait for it to be ready
        let start = Instant::now();
        let timeout = Duration::from_secs(10);
        while start.elapsed() < timeout {
            if self.is_running() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(100));
        }

        Err(format!(
            "Savants memory did not start within 10s. Check {}",
            log_file.display()
        ))
    }

    pub fn is_running(&self) -> bool {
        TcpStream::connect(format!("127.0.0.1:{}", self.port)).is_ok()
    }

    /// Stop the engine that `up` started, but only after proving the pid in
    /// our pidfile is actually ours.
    ///
    /// `is_running()` is just a TCP connect, so on a host with an unrelated
    /// redis on 6379 it can be true while we own no process. The pidfile is
    /// written only when `ensure_running` spawned the engine, and the argv
    /// check keeps a recycled pid from turning `down` into a stranger's
    /// SIGTERM. A pid that cannot be verified is left alone and reported.
    pub fn stop(&self) -> Result<bool, String> {
        let home = savants_home();
        let pid_path = home.join("savants.pid");
        let port_path = home.join("savants.port");

        let Ok(raw) = fs::read_to_string(&pid_path) else {
            return Ok(false);
        };
        let Ok(pid) = raw.trim().parse::<u32>() else {
            let _ = fs::remove_file(&pid_path);
            let _ = fs::remove_file(&port_path);
            return Ok(false);
        };

        if !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = fs::remove_file(&pid_path);
            let _ = fs::remove_file(&port_path);
            return Ok(false);
        }

        #[cfg(target_os = "linux")]
        {
            let raw_cmdline = fs::read(format!("/proc/{pid}/cmdline"))
                .map_err(|e| format!("cannot read /proc/{pid}/cmdline: {e}"))?;
            if !cmdline_is_savants_engine(&raw_cmdline) {
                return Err(format!(
                    "pid {pid} could not be confirmed as a Savants engine; left running"
                ));
            }
            unsafe { libc::kill(pid as i32, libc::SIGTERM); }
            for _ in 0..30 {
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            return Err("cannot verify the Savants engine process on this OS".to_string());
        }

        let _ = fs::remove_file(&pid_path);
        let _ = fs::remove_file(&port_path);
        Ok(true)
    }
}

/// Does this `/proc/<pid>/cmdline` belong to the engine `up` starts?
///
/// Whole tokens, not substrings: the engine is started with
/// `--dir <home>/.savants/data` / `--dbfilename savants.rdb` and optionally
/// `--loadmodule ...savants-engine...`. An arbitrary `redis-server` does not
/// match, and a shell command that merely mentions the words does not either.
pub fn cmdline_is_savants_engine(raw: &[u8]) -> bool {
    let args: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).to_string())
        .collect();
    if args.is_empty() {
        return false;
    }
    let argv0_is_redis = Path::new(&args[0])
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with("redis-server"))
        .unwrap_or(false);
    if !argv0_is_redis {
        return false;
    }
    let has_data_dir = args
        .iter()
        .any(|a| a.contains(".savants/data") || a.contains("savants.rdb"));
    let has_engine = args.iter().any(|a| a.contains("savants-engine"));
    has_data_dir || has_engine
}

fn savants_home() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".savants")
}

fn find_redis_binary() -> Option<String> {
    // 1. Env override
    if let Ok(p) = env::var("REDIS_SERVER") {
        if Path::new(&p).exists() {
            return Some(p);
        }
    }

    // 2. Bundled binary (skip on NixOS — dynamic linking issues)
    if !is_nixos() {
        if let Some(bundled) = find_bundled("redis-server-bundled") {
            return Some(bundled);
        }
    }

    // 3. System PATH
    crate::find_in_path("redis-server").map(|p| p.to_string_lossy().to_string())
}

fn find_engine_module() -> Option<String> {
    // 1. Env override
    if let Ok(p) = env::var("SAVANTS_ENGINE") {
        if Path::new(&p).exists() {
            return Some(p);
        }
    }

    // 2. Bundled
    if let Some(bundled) = find_bundled("savants-engine.so") {
        return Some(bundled);
    }

    // 3. System paths
    for p in &[
        "/usr/lib/savants/engine.so",
        "/usr/local/lib/savants/engine.so",
    ] {
        if Path::new(p).exists() {
            return Some(p.to_string());
        }
    }

    None
}

fn find_bundled(filename: &str) -> Option<String> {
    // Check relative to executable
    if let Ok(exe) = env::current_exe() {
        let dir = exe.parent()?;
        // Same directory as binary
        let candidate = dir.join(filename);
        if candidate.exists() {
            return Some(candidate.to_string_lossy().to_string());
        }
        // ../binaries/ (development layout)
        let candidate = dir.join("../binaries").join(filename);
        if candidate.exists() {
            return Some(candidate.canonicalize().ok()?.to_string_lossy().to_string());
        }
    }

    // Check in savants home
    let candidate = savants_home().join("bin").join(filename);
    if candidate.exists() {
        return Some(candidate.to_string_lossy().to_string());
    }

    // Walk up from cwd looking for desktop/src-tauri/binaries (dev checkout)
    if let Ok(cwd) = env::current_dir() {
        let mut dir = cwd.as_path();
        loop {
            let candidate = dir.join("desktop/src-tauri/binaries").join(filename);
            if candidate.exists() {
                return Some(candidate.to_string_lossy().to_string());
            }
            match dir.parent() {
                Some(parent) if parent != dir => dir = parent,
                _ => break,
            }
        }
    }

    None
}

fn find_libgomp() -> Option<String> {
    // NixOS-specific: find libgomp.so.1 in the nix store
    let output = Command::new("find")
        .args(["/nix/store", "-maxdepth", "4", "-name", "libgomp.so.1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_path = stdout.lines().next()?;
    Path::new(first_path).parent().map(|p| p.to_string_lossy().to_string())
}

fn is_nixos() -> bool {
    Path::new("/etc/NIXOS").exists() || Path::new("/run/current-system/sw").exists()
}

#[cfg(test)]
mod engine_identity {
    use super::cmdline_is_savants_engine;

    fn line(parts: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for p in parts {
            v.extend_from_slice(p.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn only_our_redis_is_a_savants_engine() {
        assert!(cmdline_is_savants_engine(&line(&[
            "redis-server",
            "--port",
            "6379",
            "--dir",
            "/home/u/.savants/data",
            "--dbfilename",
            "savants.rdb"
        ])));
        assert!(!cmdline_is_savants_engine(&line(&[
            "redis-server",
            "--port",
            "6379",
            "--dir",
            "/var/lib/redis"
        ])));
        // Substring in an unrelated argument is not ownership.
        assert!(!cmdline_is_savants_engine(&line(&[
            "python3",
            "notify.py",
            "savants.rdb"
        ])));
    }
}
