//! Process supervisor: runs a command in its own process group with a
//! wall-clock timeout and per-stream output caps, then reports the outcome.

use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub struct RunOutcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Run `command` in `cwd` with the given environment.
///
/// The child runs in its own process group (Unix); on timeout the whole
/// group is SIGKILLed. Output is captured up to `max_output_bytes` per
/// stream (excess is drained and discarded, and flagged as truncated).
pub fn run_command(
    command: &[String],
    cwd: &Path,
    env: Vec<(String, String)>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<RunOutcome> {
    if command.is_empty() {
        anyhow::bail!("empty command");
    }

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {:?}", command))?;

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let pgid = child.id() as i32;

    let out_handle = std::thread::spawn(move || read_capped(stdout, max_output_bytes));
    let err_handle = std::thread::spawn(move || read_capped(stderr, max_output_bytes));

    let (tx, rx) = mpsc::channel();
    let wait_handle = std::thread::spawn(move || {
        let status = child.wait();
        let _ = tx.send(status);
    });

    let (timed_out, status) = match rx.recv_timeout(timeout) {
        Ok(Ok(status)) => {
            let _ = wait_handle.join();
            (false, Some(status))
        }
        Ok(Err(e)) => {
            let _ = wait_handle.join();
            return Err(e).context("waiting for child");
        }
        Err(RecvTimeoutError::Timeout) => {
            kill_process_group(pgid);
            // Reap the killed child so it does not become a zombie.
            let status = rx.recv().ok().and_then(|r| r.ok());
            let _ = wait_handle.join();
            (true, status)
        }
        Err(RecvTimeoutError::Disconnected) => {
            anyhow::bail!("child wait channel disconnected unexpectedly");
        }
    };

    let (stdout, stdout_truncated) = out_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked"))?;
    let (stderr, stderr_truncated) = err_handle
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader thread panicked"))?;

    let exit_code = if timed_out {
        -1
    } else {
        exit_code_of(status.as_ref())
    };
    let duration_ms = start.elapsed().as_millis() as u64;

    Ok(RunOutcome {
        exit_code,
        timed_out,
        duration_ms,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

fn exit_code_of(status: Option<&ExitStatus>) -> i32 {
    match status {
        None => -1,
        Some(s) => match s.code() {
            Some(c) => c,
            None => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    128 + s.signal().unwrap_or(0)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            }
        },
    }
}

/// SIGKILL a process group (negative pid).
#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    // Kill the group; ESRCH (already gone) is fine.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: i32) {}

/// Read all of `reader`, keeping at most `max_bytes`, and report truncation.
fn read_capped(mut reader: impl Read, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut total = 0usize;
    loop {
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                let space = max_bytes.saturating_sub(buf.len());
                if space > 0 {
                    buf.extend_from_slice(&tmp[..n.min(space)]);
                }
            }
            Err(_) => break,
        }
    }
    (buf, total > max_bytes)
}
