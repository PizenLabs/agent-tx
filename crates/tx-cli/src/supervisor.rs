//! Process supervisor: runs a command in its own process group with a
//! wall-clock timeout and per-stream output caps, then reports the outcome.
//!
//! Hardening invariants:
//! - The child is placed in its own process group both from the child
//!   (`setpgid(0, 0)`) and from the parent (`setpgid(pid, pid)`), closing the
//!   fork/exec race in which a timeout could fire before the child had joined
//!   its own group.
//! - On timeout the whole group is SIGKILLed (and the leader directly as a
//!   fallback), then the direct child is reaped. Grandchildren sharing the
//!   group die with it.
//! - stdout/stderr are drained continuously on dedicated threads, storing at
//!   most `max_output_bytes` per stream and discarding the rest. A noisy child
//!   therefore never blocks on a full pipe before the timeout fires, and a
//!   truncated stream is still reported as truncated.
//! - Reader threads are awaited only for a bounded grace period. If a
//!   surviving grandchild keeps a pipe open after the main child exits (or
//!   escapes cleanup), the supervisor kills the group and finally abandons the
//!   reader instead of hanging forever; bytes captured so far are preserved.

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// How often the direct child is polled while waiting for exit/timeout.
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// Upper bound for reaping the direct child after SIGKILL.
const REAP_GRACE: Duration = Duration::from_secs(5);
/// Bound on waiting for stdin/stdout readers to observe EOF.
const DRAIN_GRACE: Duration = Duration::from_millis(750);

pub struct RunOutcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl RunOutcome {
    pub fn truncated(&self) -> bool {
        self.stdout_truncated || self.stderr_truncated
    }
}

struct Capture {
    buf: Vec<u8>,
    total: u64,
    truncated: bool,
    done: bool,
}

impl Capture {
    fn new(cap: usize) -> Self {
        Capture {
            buf: Vec::with_capacity(cap.min(64 * 1024)),
            total: 0,
            truncated: false,
            done: false,
        }
    }
}

type SharedCapture = Arc<Mutex<Capture>>;

/// Run `command` in `cwd` with the given environment.
///
/// The child runs in its own process group (Unix); on timeout the whole
/// group is SIGKILLed. Output is captured up to `max_output_bytes` per
/// stream; excess is drained and discarded and flagged as truncated.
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
        // Executed inside the child after fork, before exec: setpgid(0, 0).
        cmd.process_group(0);
    }

    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {:?}", command))?;
    let pid = child.id() as i32;

    // Parent-side setpgid closes the race where a timeout fires before the
    // child's pre-exec setpgid(0, 0) has run. EACCES means the child already
    // exec'd (its own setpgid ran first); ESRCH means it already exited.
    #[cfg(unix)]
    unsafe {
        libc::setpgid(pid, pid);
    }

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let out_cap: SharedCapture = Arc::new(Mutex::new(Capture::new(max_output_bytes)));
    let err_cap: SharedCapture = Arc::new(Mutex::new(Capture::new(max_output_bytes)));

    let out_thread = spawn_pump(stdout, max_output_bytes, Arc::clone(&out_cap));
    let err_thread = spawn_pump(stderr, max_output_bytes, Arc::clone(&err_cap));

    // Wait for the direct child, enforcing the wall-clock timeout.
    let timeout_at = start + timeout;
    let mut timed_out = false;
    let mut status: Option<ExitStatus> = None;
    loop {
        match child.try_wait().context("waiting for child")? {
            Some(s) => {
                status = Some(s);
                break;
            }
            None => {
                if Instant::now() >= timeout_at {
                    timed_out = true;
                    kill_process_group(pid);
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }

    if timed_out {
        // Reap the killed direct child (bounded) and keep signalling the group
        // so grandchildren that forked concurrently cannot leak.
        let reap_deadline = Instant::now() + REAP_GRACE;
        loop {
            match child.try_wait().context("reaping timed-out child")? {
                Some(s) => {
                    status = Some(s);
                    break;
                }
                None => {
                    if Instant::now() >= reap_deadline {
                        break;
                    }
                    kill_process_group(pid);
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
        }
        // Final sweep after reap: catches group members still alive after the
        // leader was reaped.
        kill_process_group(pid);
    }

    let duration_ms = start.elapsed().as_millis() as u64;

    // Drain readers with a bounded grace period. If pipes stay open after the
    // main child is gone (a grandchild inherited them), kill the group to
    // close the pipes; if that still does not unblock the reader (e.g. an
    // `setsid` escapee), abandon it rather than hanging `tx` forever.
    let drain_deadline = Instant::now() + DRAIN_GRACE;
    loop {
        if is_done(&out_cap) && is_done(&err_cap) {
            break;
        }
        if Instant::now() >= drain_deadline {
            if !timed_out {
                kill_process_group(pid);
                let extra = Instant::now() + DRAIN_GRACE;
                while Instant::now() < extra && !(is_done(&out_cap) && is_done(&err_cap)) {
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    // Join only readers that finished; leave a blocked reader detached so a
    // pathological descendant cannot stall the transaction.
    if is_done(&out_cap) {
        let _ = out_thread.join();
    }
    if is_done(&err_cap) {
        let _ = err_thread.join();
    }

    let (stdout, stdout_truncated) = snapshot(&out_cap);
    let (stderr, stderr_truncated) = snapshot(&err_cap);

    let exit_code = if timed_out {
        -1
    } else {
        exit_code_of(status.as_ref())
    };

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

fn snapshot(state: &SharedCapture) -> (Vec<u8>, bool) {
    let s = state.lock().unwrap_or_else(|p| p.into_inner());
    (s.buf.clone(), s.truncated)
}

fn is_done(state: &SharedCapture) -> bool {
    state.lock().unwrap_or_else(|p| p.into_inner()).done
}

fn spawn_pump(
    mut reader: impl Read + Send + 'static,
    cap: usize,
    state: SharedCapture,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut tmp = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    // Always drain the pipe; keep only up to `cap` bytes.
                    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                    s.total = s.total.saturating_add(n as u64);
                    let space = cap.saturating_sub(s.buf.len());
                    if space > 0 {
                        s.buf.extend_from_slice(&tmp[..n.min(space)]);
                    }
                    if s.total > cap as u64 {
                        s.truncated = true;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        state.lock().unwrap_or_else(|p| p.into_inner()).done = true;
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

/// SIGKILL the entire process group (negative pid) plus the leader directly
/// as a fallback in case the group was never established. ESRCH (already
/// gone) is ignored.
#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
        libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: i32) {}
