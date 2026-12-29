//! Background sessions — detached command execution with a durable session
//! record agents can poll and inspect.
//!
//! Lifecycle:
//!   `session::start` writes `<sessions>/<id>/` (spec.json + empty logs +
//!   state.json "running"), then re-execs this same binary as a detached
//!   `__bg-runner` child (new session on POSIX via `setsid`, detached process
//!   group on Windows). The CLI parent exits immediately; the runner streams
//!   decoded output into `stdout.log`/`stderr.log` and writes a terminal
//!   `state.json` when done (completed / aborted / timed_out).
//!
//!   Exit and drain are two independent durable facts. The exec layer calls
//!   the runner's exit hook the moment it observes the child exit (or the
//!   tree-kill finishing), and the hook writes `exit.json` atomically right
//!   there — before any post-exit drain. After the bounded drain finishes the
//!   runner writes `.drained` and only then publishes the terminal
//!   `state.json`. A session whose `exit.json` exists but whose `.drained`
//!   does not is never reported as completed: while the runner is alive it is
//!   `draining`; once the runner is gone the status is synthesized from the
//!   exit fact with `drain_pending: true` and a hint that output may be
//!   incomplete. Legacy sessions with only `state.json` keep working.
//!
//!   `bg kill` sends SIGTERM to the runner (POSIX), which treats it as an
//!   abort (exec's tree-kill runs); Windows force-kills via `taskkill /T /F`.
//!   A stale "running" state whose runner pid is gone is reported as
//!   `interrupted` (host crash / reboot).
//!
//! Storage root: `$UNIRUN_HOME/sessions` (default `~/.unirun/sessions`).

use crate::process_identity::{self, ExpectedIdentity, IdentityVerdict};
use crate::recipe::unirun_home;
use crate::spec::{ExecResult, ExecSpec, Shell};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Hard cap on each log file: beyond this the runner stops appending and
/// flags `truncated_log` (disk-bounded; the terminal `ExecResult` in
/// state.json still carries the tail-kept output).
const LOG_CAP: u64 = 1024 * 1024;
/// How long `kill` waits for the runner to write a terminal state itself.
const KILL_WAIT: Duration = Duration::from_millis(3000);
/// Flush budgets for the log thread once the runner sets its stop flag.
/// A normal completion has no live writers, so the exec readers are done and
/// the queued chunks are finite; a drain-timeout run may still have a
/// descendant writing continuously, so the flush must be hard-bounded or
/// `.drained` would wait for an endless stream.
const LOG_STOP_GRACE_BUDGET: Duration = Duration::from_millis(250);
const LOG_STOP_HARD_BUDGET: Duration = Duration::from_millis(50);
const LOG_STOP_MAX_CHUNKS: usize = 4096;

/// Current session record. Written atomically (tmp + rename) by the runner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub id: String,
    pub label: String,
    /// running | draining | completed | aborted | timed_out | failed | killed | interrupted
    pub status: String,
    /// Runner process id (the process supervising the command tree).
    pub pid: Option<u32>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub exit_code: Option<i32>,
    pub error_class: Option<String>,
    pub hint: Option<String>,
    pub truncated: bool,
    pub truncated_log: bool,
    pub duration_ms: u64,
    pub encoding: String,
    pub shell_used: String,
    /// Set when this session is a **detached remote run** (`unirun ssh
    /// --detach`): the remote side owns the process, the log and the exit
    /// status, and the local record only remembers where to look.
    #[serde(default)]
    pub remote: Option<RemoteSession>,
    /// Whether the `.drained` fact (the bounded post-exit drain finished) has
    /// been recorded. `None` on legacy records that predate the fact files.
    #[serde(default)]
    pub drained: Option<bool>,
    /// `true` when the exit was observed but the drain has not finished yet.
    #[serde(default)]
    pub drain_pending: Option<bool>,
    /// The drain deadline expired before EOF, so output may be incomplete.
    /// Mirrors `ExecResult.drain_timeout`; `None` when no drain fact exists.
    #[serde(default)]
    pub drain_timeout: Option<bool>,
}

/// The `.drained` fact: written after the bounded post-exit drain finished.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrainedFact {
    /// The post-exit drain deadline expired before EOF.
    pub drain_timeout: bool,
    /// The exec layer hit `max_output_bytes` (tail-kept output).
    pub truncated: bool,
    /// Session logs are incomplete: the on-disk log cap was reached or the
    /// post-drain flush budget dropped queued output.
    pub truncated_log: bool,
    /// A log file could not be opened or written.
    #[serde(default)]
    pub log_write_failed: bool,
    /// Milliseconds since the Unix epoch.
    pub drained_at: u64,
}

/// The runner's append-only log sink (stdout.log / stderr.log, capped).
struct LogDrain {
    stdout: Option<std::fs::File>,
    stderr: Option<std::fs::File>,
    stdout_bytes: u64,
    stderr_bytes: u64,
    truncated_log: bool,
    log_write_failed: bool,
}

impl LogDrain {
    fn new(dir: &Path) -> Self {
        let stdout = open_append(dir.join("stdout.log"));
        let stderr = open_append(dir.join("stderr.log"));
        let log_write_failed = stdout.is_none() || stderr.is_none();
        LogDrain {
            stdout,
            stderr,
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated_log: false,
            log_write_failed,
        }
    }

    fn write_chunk(&mut self, chunk: crate::exec::StreamChunk) {
        let (f, bytes) = match chunk.stream {
            crate::exec::StreamKind::Stdout => (&mut self.stdout, &mut self.stdout_bytes),
            crate::exec::StreamKind::Stderr => (&mut self.stderr, &mut self.stderr_bytes),
        };
        if *bytes < LOG_CAP {
            let room = LOG_CAP - *bytes;
            let text: String = chunk.text.chars().take(room as usize).collect();
            if let Some(f) = f {
                if f.write_all(text.as_bytes()).is_err() {
                    self.log_write_failed = true;
                }
            }
            *bytes += text.len() as u64;
            if *bytes >= LOG_CAP {
                self.truncated_log = true;
            }
        } else {
            self.truncated_log = true;
        }
    }
}

/// What the log consumer observed when it stopped.
struct LogDrainOutcome {
    /// The 1 MiB per-log cap was reached.
    truncated_log: bool,
    /// A log file could not be opened or written.
    log_write_failed: bool,
    /// The stop budget ran out (or the thread stopped) while a queued chunk
    /// was still there to be discarded. Kept separate from the cap flag so
    /// the runner can surface budget loss as `truncated_log` too instead of
    /// dropping output silently.
    budget_truncated: bool,
}

impl LogDrainOutcome {
    fn failed() -> Self {
        LogDrainOutcome {
            truncated_log: true,
            log_write_failed: true,
            budget_truncated: false,
        }
    }

    fn effective_truncated_log(&self) -> bool {
        self.truncated_log || self.budget_truncated
    }

    fn budget_hint(&self) -> Option<&'static str> {
        if self.budget_truncated {
            Some("session log capture hit its post-drain flush budget; logs may be incomplete")
        } else {
            None
        }
    }
}

/// Consume streamed chunks until the channel ends or the stop budget runs
/// out. `stop` is checked at the top of every iteration (continuous output
/// must not starve it); after it is set, only a fixed time/chunk budget is
/// flushed, and any output still queued/live at exhaustion is reported via
/// `budget_truncated`.
fn drain_log_until_stopped(
    rx: &std::sync::mpsc::Receiver<crate::exec::StreamChunk>,
    sink: &mut LogDrain,
    stop: &std::sync::atomic::AtomicBool,
    hard_stop: &std::sync::atomic::AtomicBool,
    grace_budget: Duration,
    hard_budget: Duration,
    max_chunks: usize,
) -> LogDrainOutcome {
    let mut stop_deadline: Option<Instant> = None;
    let mut stop_chunks: usize = 0;
    let mut budget_truncated = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            let budget = if hard_stop.load(Ordering::SeqCst) {
                hard_budget
            } else {
                grace_budget
            };
            let deadline = *stop_deadline.get_or_insert_with(|| Instant::now() + budget);
            if stop_chunks >= max_chunks || Instant::now() >= deadline {
                // Only call it truncation when a queued chunk is actually
                // being abandoned. An empty queue (whether senders are gone
                // or merely quiet) has lost nothing here; for a hard stop a
                // still-running producer is already covered by
                // `drain_timeout`.
                budget_truncated = matches!(rx.try_recv(), Ok(_));
                break;
            }
        }
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(chunk) => {
                sink.write_chunk(chunk);
                if stop_deadline.is_some() {
                    stop_chunks += 1;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) {
                    // The drain window is over; no new work is required. If
                    // a chunk raced into the queue, it is being abandoned.
                    budget_truncated = matches!(rx.try_recv(), Ok(_));
                    break;
                }
            }
        }
    }
    LogDrainOutcome {
        truncated_log: sink.truncated_log,
        log_write_failed: sink.log_write_failed,
        budget_truncated,
    }
}

/// Build the `.drained` fact from the exec result and the log outcome.
/// Budget-truncated logs count as `truncated_log` even when the exec drain
/// completed normally (`drain_timeout = false`).
fn drained_fact_from(
    result: &ExecResult,
    outcome: &LogDrainOutcome,
    drained_at: u64,
) -> DrainedFact {
    DrainedFact {
        drain_timeout: result.drain_timeout,
        truncated: result.truncated,
        truncated_log: outcome.effective_truncated_log(),
        log_write_failed: outcome.log_write_failed,
        drained_at,
    }
}

/// The handles a detached remote run needs to be polled later.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSession {
    pub host: String,
    pub shell: String,
    /// Remote process-group leader (the script's own pid).
    pub pid: u32,
    /// Remote log file; stdout and stderr are merged into it.
    pub log: String,
    /// Remote file holding the exit status once the script finishes.
    pub rc_file: String,
    pub script_file: String,
    /// SSH identity, so a later `bg status/output/kill` can reconnect exactly.
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub connect_timeout: u64,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    pub output_encoding: Option<String>,
}

impl RemoteSession {
    /// Rebuild the ssh target for polling this run.
    pub fn target(&self) -> crate::transport::SshTarget {
        crate::transport::SshTarget {
            host: self.host.clone(),
            shell: crate::spec::Shell::from_name(&self.shell).unwrap_or(crate::spec::Shell::Sh),
            timeout_ms: self.timeout_ms,
            connect_timeout: self.connect_timeout,
            user: self.user.clone(),
            port: self.port,
            identity_file: self.identity_file.clone().map(std::path::PathBuf::from),
            workdir: None,
            env: Vec::new(),
            max_output_bytes: self.max_output_bytes,
            output_encoding: self.output_encoding.clone(),
            drain_ms: 0,
        }
    }

    /// Has the remote run finished, and with what status?
    ///
    /// One ssh round-trip answers both questions: the rc file wins when it
    /// exists, otherwise `kill -0` says whether the process is still there.
    pub fn probe(&self) -> RemoteProbe {
        let script = format!(
            "if [ -s {rc} ]; then cat {rc}; elif kill -0 {pid} 2>/dev/null; then echo {running}; else echo {no_rc}; fi",
            rc = posix_quote(&self.rc_file),
            pid = self.pid,
            running = REMOTE_RUNNING,
            no_rc = REMOTE_NO_RC,
        );
        let r = crate::transport::ssh_run(&self.target(), &script);
        classify_remote_probe(&r.stdout)
    }
}

/// What one remote probe established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteProbe {
    Running,
    /// Finished, with the script's own exit status.
    Exited(i32),
    /// Gone, but no exit status was recorded: it was killed, or the host
    /// rebooted. Reported as `interrupted` rather than guessed.
    Vanished,
    /// The probe itself failed (transport error).
    Unreachable,
}

const REMOTE_RUNNING: &str = "__UNIRUN_RUNNING__";
const REMOTE_NO_RC: &str = "__UNIRUN_NO_RC__";

/// Parse the probe's stdout. Unknown text (e.g. an ssh error) is `Unreachable`
/// — never "still running", which would keep a dead session alive forever.
fn classify_remote_probe(stdout: &str) -> RemoteProbe {
    let text = stdout.trim();
    if text.ends_with(REMOTE_RUNNING) {
        return RemoteProbe::Running;
    }
    if text.ends_with(REMOTE_NO_RC) {
        return RemoteProbe::Vanished;
    }
    text.lines()
        .rev()
        .find_map(|l| l.trim().parse::<i32>().ok())
        .map(RemoteProbe::Exited)
        .unwrap_or(RemoteProbe::Unreachable)
}

fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Snapshot of the executed spec (for inspection; not an execution resume).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSpec {
    pub command: String,
    pub shell: Option<String>,
    pub workdir: Option<String>,
    pub timeout_ms: u64,
    /// Bounded post-exit drain budget in ms; `0` = the exec default. Persisted
    /// so a background session keeps the caller's `drain_ms`.
    #[serde(default)]
    pub drain_ms: u64,
}

/// The runner's process identity at spawn (sidecar `identity.json`), used by
/// `kill` to refuse killing a recycled pid.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionIdentity {
    pub pid: u32,
    pub generation_token: String,
    pub start_epoch_ms: Option<u64>,
    pub token_observable: bool,
}

impl SessionState {
    pub fn is_terminal(&self) -> bool {
        self.status != "running" && self.status != "draining"
    }
}

/// Sessions storage directory.
pub fn sessions_dir() -> PathBuf {
    unirun_home().join("sessions")
}

/// Start a command in the background. Returns the initial (running) state.
pub fn start(spec: &ExecSpec, label: &str) -> Result<SessionState, String> {
    let id = new_id();
    let dir = session_dir(&id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create session dir: {}", e))?;

    let spec_rec = SessionSpec {
        command: spec.command.clone(),
        shell: spec.shell.map(|s| s.as_str().to_string()),
        workdir: spec
            .workdir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        timeout_ms: spec.effective_timeout_ms(),
        drain_ms: spec.drain_ms,
    };
    let spec_path = dir.join("spec.json");
    write_json(&spec_path, &spec_rec)?;
    write_json(
        &dir.join("state.json"),
        &SessionState {
            id: id.clone(),
            label: label.to_string(),
            status: "running".into(),
            pid: None,
            started_at: now_millis(),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        },
    )?;

    // The runner is this same binary re-exec'd. `UNIRUN_BIN` overrides the
    // executable path for embedding hosts and tests (where current_exe() is
    // the test binary, not unirun).
    let exe = std::env::var_os("UNIRUN_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
    // Generation token for the runner's own identity: `bg kill` verifies the
    // stored pid still carries it before signalling (anti pid-reuse).
    let generation_token = process_identity::generate_generation_token();
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("__bg-runner")
        .arg(&dir)
        .env(process_identity::GENERATION_TOKEN_ENV, &generation_token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid(); // new session: survive parent exit, own process group
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("cannot spawn background runner: {}", e))?;

    let mut st = load_state(&id).unwrap_or_else(|_| SessionState {
        id: id.clone(),
        label: label.to_string(),
        status: "running".into(),
        pid: None,
        started_at: now_millis(),
        finished_at: None,
        exit_code: None,
        error_class: None,
        hint: None,
        truncated: false,
        truncated_log: false,
        duration_ms: 0,
        encoding: String::new(),
        shell_used: String::new(),
        remote: None,
        drained: None,
        drain_pending: None,
        drain_timeout: None,
    });
    st.pid = Some(child.id());
    write_json(&dir.join("state.json"), &st).map_err(|e| format!("cannot write state: {}", e))?;

    // Record the runner's identity at spawn so `kill` can refuse a recycled
    // pid. The runner's argv is `unirun __bg-runner <dir>` — the token lives
    // in its env, which unix exposes (`/proc`/`ps eww`) but Windows does not.
    let identity = SessionIdentity {
        pid: child.id(),
        generation_token: generation_token.clone(),
        start_epoch_ms: process_identity::read_start_epoch_ms(child.id()),
        token_observable: cfg!(not(windows)),
    };
    write_json(&dir.join("identity.json"), &identity)
        .map_err(|e| format!("cannot write identity: {}", e))?;
    Ok(st)
}

/// The detached runner entry point: load the spec, run with streaming output
/// into the log files, write the terminal state.
pub fn run_runner(session_dir: &Path) -> i32 {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, on_sigterm as *const () as libc::sighandler_t);
    }
    let id = session_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_string();
    let spec_path = session_dir.join("spec.json");
    let spec_rec: SessionSpec = match std::fs::read_to_string(&spec_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
    {
        Some(s) => s,
        None => {
            eprintln!("unirun __bg-runner: cannot read {}", spec_path.display());
            return 1;
        }
    };
    let spec = ExecSpec {
        command: spec_rec.command.clone(),
        kind: crate::spec::ExecKind::Run,
        shell: spec_rec.shell.as_deref().and_then(Shell::from_name),
        workdir: spec_rec.workdir.as_ref().map(PathBuf::from),
        timeout_ms: spec_rec.timeout_ms,
        drain_ms: spec_rec.drain_ms,
        ..Default::default()
    };

    // The log thread stops once the exec call has returned. It flushes already
    // queued chunks under a fixed time/chunk budget: a grandchild holding the
    // pipe can keep the exec readers alive after the drain deadline — and may
    // keep writing continuously — so waiting for EOF or an empty queue would
    // turn the bounded drain into an unbounded wait before `.drained`.
    let log_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let log_hard_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<crate::exec::StreamChunk>();
    let log_dir = session_dir.to_path_buf();
    let log_stop_thread = log_stop.clone();
    let log_hard_stop_thread = log_hard_stop.clone();
    let drain = std::thread::spawn(move || {
        let mut sink = LogDrain::new(&log_dir);
        drain_log_until_stopped(
            &rx,
            &mut sink,
            &log_stop_thread,
            &log_hard_stop_thread,
            LOG_STOP_GRACE_BUDGET,
            LOG_STOP_HARD_BUDGET,
            LOG_STOP_MAX_CHUNKS,
        )
    });

    // Persist the exit fact at the moment exec observes it — before the
    // post-exit drain starts, so a crash mid-drain cannot lose it.
    let exit_recorded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let exit_dir = session_dir.to_path_buf();
    let exit_recorded_hook = exit_recorded.clone();
    let result = crate::exec::run_streaming_with_exit_hook(&spec, tx, move |fact| {
        if write_json(&exit_dir.join("exit.json"), &fact).is_ok() {
            exit_recorded_hook.store(true, Ordering::SeqCst);
        }
    });
    if result.drain_timeout {
        log_hard_stop.store(true, Ordering::SeqCst);
    }
    log_stop.store(true, Ordering::SeqCst);
    let outcome = drain.join().unwrap_or_else(|_| LogDrainOutcome::failed());
    let truncated_log = outcome.effective_truncated_log();
    let log_write_failed = outcome.log_write_failed;
    let drained = drained_fact_from(&result, &outcome, now_millis());
    let drained_ok = write_json_atomic(&session_dir.join(".drained"), &drained).is_ok();

    // Terminal state needs both durable facts. The one exception is a spawn
    // failure: no process ever ran, so there is no exit fact to record and
    // the failure classification is the whole story.
    let exit_recorded = exit_recorded.load(Ordering::SeqCst);
    let spawn_failed = !result.dispatched && !exit_recorded;
    if (!exit_recorded && !spawn_failed) || !drained_ok {
        // Facts are incomplete; leave state.json "running" so status
        // synthesis reports `draining` / `interrupted` instead of inventing
        // a terminal verdict.
        return 0;
    }

    let mut st = SessionState {
        id,
        label: String::new(),
        status: status_of(&result),
        pid: Some(std::process::id()),
        started_at: now_millis().saturating_sub(result.duration_ms),
        finished_at: Some(now_millis()),
        exit_code: result.exit_code,
        error_class: result.error_class.clone(),
        hint: result.hint.clone(),
        truncated: result.truncated,
        truncated_log,
        duration_ms: result.duration_ms,
        encoding: result.encoding.clone(),
        shell_used: result.shell_used.clone(),
        remote: None,
        drained: Some(true),
        drain_pending: Some(false),
        drain_timeout: Some(result.drain_timeout),
    };
    if log_write_failed {
        let note = "log file write failed; session logs may be incomplete";
        st.hint = Some(match st.hint.take() {
            Some(existing) => format!("{}; {}", existing, note),
            None => note.to_string(),
        });
    }
    if let Some(note) = outcome.budget_hint() {
        append_hint(&mut st, note);
    }
    if let Some(prev) = std::fs::read_to_string(session_dir.join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<SessionState>(&t).ok())
    {
        st.label = prev.label;
        st.started_at = prev.started_at;
        if st.pid.is_none() {
            st.pid = prev.pid;
        }
    }
    let _ = write_json(&session_dir.join("state.json"), &st);
    0
}

fn status_of(r: &ExecResult) -> String {
    if r.timed_out {
        "timed_out".into()
    } else if r.aborted {
        "aborted".into()
    } else if r.exit_code == Some(0) {
        "completed".into()
    } else if r.error_class.is_some() {
        "failed".into()
    } else {
        "completed".into()
    }
}

#[cfg(unix)]
extern "C" fn on_sigterm(_: libc::c_int) {
    crate::exec::signal_abort();
}

/// Grace period for a runner's terminal state to become visible after its pid
/// is gone, and the poll step used while waiting for it.
///
/// The runner publishes `state.json` itself before exiting, so a dead pid with
/// a still-`running` state is either (a) that write in flight or (b) a hard
/// crash. The window is not academic: the liveness probe shells out to `ps` on
/// macOS, which is wide enough for a fast command to finish and publish while
/// `status()` is still deciding — that race reported a successful background
/// command as `interrupted` (caught on macOS CI by
/// `tests/mcp.rs::mcp_session_start_wait_output`).
const RUNNER_SETTLE_GRACE: Duration = Duration::from_millis(1_000);
const RUNNER_SETTLE_POLL: Duration = Duration::from_millis(20);

/// Record a **detached remote run** as a session, so `bg status` / `bg output`
/// / `bg kill` can drive it later. No local runner exists: the remote side owns
/// the process.
pub fn attach_remote(
    run: &crate::transport::DetachedRun,
    label: &str,
    spec: &SessionSpec,
    ssh: &crate::transport::SshTarget,
) -> Result<SessionState, String> {
    let id = new_id();
    let dir = session_dir(&id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create session dir: {}", e))?;
    write_json(&dir.join("spec.json"), spec)?;
    let st = SessionState {
        id: id.clone(),
        label: label.to_string(),
        status: "running".into(),
        pid: Some(run.pid),
        started_at: now_millis(),
        finished_at: None,
        exit_code: None,
        error_class: None,
        hint: None,
        truncated: false,
        truncated_log: false,
        duration_ms: 0,
        encoding: "utf-8".into(),
        shell_used: ssh.shell.as_str().to_string(),
        remote: Some(RemoteSession {
            host: run.host.clone(),
            shell: ssh.shell.as_str().to_string(),
            pid: run.pid,
            log: run.log.clone(),
            rc_file: run.rc_file.clone(),
            script_file: run.script_file.clone(),
            user: ssh.user.clone(),
            port: ssh.port,
            identity_file: ssh
                .identity_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            connect_timeout: ssh.connect_timeout,
            timeout_ms: ssh.timeout_ms,
            max_output_bytes: ssh.max_output_bytes,
            output_encoding: ssh.output_encoding.clone(),
        }),
        drained: None,
        drain_pending: None,
        drain_timeout: None,
    };
    write_json(&dir.join("state.json"), &st)?;
    Ok(st)
}

/// Refresh a detached remote session's state from one probe.
fn refresh_remote(id: &str, st: &mut SessionState, settle: bool) -> Result<(), String> {
    let Some(remote) = st.remote.clone() else {
        return Ok(());
    };
    if st.is_terminal() {
        return Ok(());
    }
    match remote.probe() {
        RemoteProbe::Running => Ok(()),
        RemoteProbe::Exited(rc) => {
            st.status = if rc == 0 { "completed" } else { "failed" }.into();
            st.exit_code = Some(rc);
            st.finished_at = Some(now_millis());
            st.duration_ms = st.finished_at.unwrap_or(0).saturating_sub(st.started_at);
            write_json(&session_dir(id).join("state.json"), st)
        }
        RemoteProbe::Vanished => {
            // Killed, rebooted, or the host went away: the run is over but its
            // status was never observed. Say that instead of inventing one.
            st.status = "interrupted".into();
            st.hint = Some("the remote process disappeared without writing an exit status".into());
            st.finished_at = Some(now_millis());
            st.duration_ms = st.finished_at.unwrap_or(0).saturating_sub(st.started_at);
            write_json(&session_dir(id).join("state.json"), st)
        }
        RemoteProbe::Unreachable => {
            if settle {
                // A transport hiccup must not mark a live run dead: leave it
                // running and let the caller retry.
                st.hint = Some("remote probe failed; session state is unchanged".into());
            }
            Ok(())
        }
    }
}

/// Read the current state of a session (with stale-detection).
pub fn status(id: &str) -> Result<SessionState, String> {
    status_with_settle(id, true)
}

/// `settle = false` is the cheap path used by `list()`: it still re-reads
/// before writing (so it can never clobber a terminal state) but never sleeps,
/// keeping `bg list` fast no matter how many interrupted sessions exist.
fn status_with_settle(id: &str, settle: bool) -> Result<SessionState, String> {
    let mut st = load_state(id)?;
    if st.remote.is_some() {
        refresh_remote(id, &mut st, settle)?;
        return Ok(st);
    }
    if st.status == "running" {
        if let Some(pid) = st.pid {
            if pid_alive(pid) {
                // The runner is alive. If the exit fact is already on disk
                // but the drain fact is not, the child has exited and the
                // bounded drain is still running: report `draining` (never
                // completed) with the exit code readable.
                if let Some(exit) = load_exit_fact(id)? {
                    if load_drained_fact(id)?.is_none() {
                        return Ok(draining_state(st, &exit));
                    }
                }
                return Ok(st);
            }
            let deadline = Instant::now() + RUNNER_SETTLE_GRACE;
            loop {
                let fresh = load_state(id)?;
                if fresh.is_terminal() {
                    // The runner won the race: its verdict is authoritative.
                    return Ok(fresh);
                }
                if !settle || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(RUNNER_SETTLE_POLL);
            }
            // The runner is gone and never published a terminal state.
            // Reconcile the durable facts, keeping any recorded exit code.
            let fresh = load_state(id)?;
            if fresh.is_terminal() {
                return Ok(fresh);
            }
            let exit = load_exit_fact(id)?;
            let drained = load_drained_fact(id)?;
            let final_st = synthesize_from_facts(fresh, exit.as_ref(), drained.as_ref());
            let _ = write_json(&session_dir(id).join("state.json"), &final_st);
            return Ok(final_st);
        }
    }
    Ok(st)
}

/// Status derived from an exit fact alone: timeout/abort first, then the
/// exit code. Used when the runner is gone before publishing `state.json`.
fn status_from_exit_fact(e: &crate::exec::ExitFact) -> String {
    if e.timed_out {
        "timed_out".into()
    } else if e.aborted {
        "aborted".into()
    } else if e.exit_code == Some(0) {
        "completed".into()
    } else {
        "failed".into()
    }
}

fn append_hint(st: &mut SessionState, note: &str) {
    st.hint = Some(match st.hint.take() {
        Some(existing) if !existing.is_empty() => format!("{}; {}", existing, note),
        _ => note.to_string(),
    });
}

/// The exit was observed but the drain has not finished yet.
fn draining_state(mut st: SessionState, exit: &crate::exec::ExitFact) -> SessionState {
    st.status = "draining".into();
    st.exit_code = exit.exit_code;
    st.drained = Some(false);
    st.drain_pending = Some(true);
    append_hint(&mut st, "process exited; draining remaining output");
    st
}

/// Rebuild a terminal state from the two durable facts when the runner is
/// gone without having written one. Every combination is honest about what is
/// missing: no exit fact never claims completed, and the exit code survives
/// a missing drain fact while `drain_pending`/`drained` say so.
fn synthesize_from_facts(
    mut st: SessionState,
    exit: Option<&crate::exec::ExitFact>,
    drained: Option<&DrainedFact>,
) -> SessionState {
    match (exit, drained) {
        (Some(e), Some(d)) => {
            st.status = status_from_exit_fact(e);
            st.exit_code = e.exit_code;
            st.drained = Some(true);
            st.drain_pending = Some(false);
            st.drain_timeout = Some(d.drain_timeout);
            st.truncated = d.truncated;
            st.truncated_log = d.truncated_log;
            st.finished_at = Some(e.ended_at);
            st.duration_ms = e.ended_at.saturating_sub(st.started_at);
            if d.log_write_failed {
                append_hint(
                    &mut st,
                    "log file write failed; session logs may be incomplete",
                );
            }
            if d.drain_timeout {
                append_hint(
                    &mut st,
                    "the post-exit drain timed out; output may be incomplete",
                );
            }
            st
        }
        (Some(e), None) => {
            // Exit observed, drain never finished, runner gone: never call this
            // "completed". A consumer that only checks `status == completed`
            // would otherwise silently accept a session whose output was cut
            // off. Non-zero outcomes stay failed/timed_out/aborted; a zero
            // exit becomes `interrupted` (exit code preserved below) with the
            // unfinished drain flagged in hint/drain_pending.
            let derived = status_from_exit_fact(e);
            st.status = if derived == "completed" {
                "interrupted".into()
            } else {
                derived
            };
            st.exit_code = e.exit_code;
            st.drained = Some(false);
            st.drain_pending = Some(true);
            st.drain_timeout = None;
            st.finished_at = Some(e.ended_at);
            st.duration_ms = e.ended_at.saturating_sub(st.started_at);
            append_hint(
                &mut st,
                "output may be incomplete: the runner stopped before the drain finished (the exit fact was preserved; session was not finalized)",
            );
            st
        }
        (None, Some(d)) => {
            st.status = "interrupted".into();
            st.exit_code = None;
            st.drained = Some(true);
            st.drain_pending = Some(false);
            st.drain_timeout = Some(d.drain_timeout);
            st.truncated = d.truncated;
            st.truncated_log = d.truncated_log;
            let finished_at = now_millis();
            st.finished_at = Some(finished_at);
            st.duration_ms = finished_at.saturating_sub(st.started_at);
            append_hint(
                &mut st,
                "the drain finished but the exit status was never recorded",
            );
            st
        }
        (None, None) => {
            st.status = "interrupted".into();
            let finished_at = now_millis();
            st.finished_at = Some(finished_at);
            st.duration_ms = finished_at.saturating_sub(st.started_at);
            st
        }
    }
}

/// stdout/stderr log tails for a session. Returns `(stdout, stderr, truncated_log)`.
pub fn output(id: &str, tail_bytes: usize) -> Result<(String, String, bool), String> {
    let st = status(id)?;
    if let Some(remote) = &st.remote {
        // Detached remote run: stdout and stderr are merged into the remote log
        // (the wrapper redirects both), so the stderr half is empty by design.
        let script = format!(
            "tail -c {} {} 2>/dev/null",
            tail_bytes,
            posix_quote(&remote.log)
        );
        let r = crate::transport::ssh_run(&remote.target(), &script);
        return Ok((r.stdout, String::new(), st.truncated_log));
    }
    let dir = session_dir(id);
    let so = read_tail(&dir.join("stdout.log"), tail_bytes);
    let se = read_tail(&dir.join("stderr.log"), tail_bytes);
    Ok((so, se, st.truncated_log))
}

/// One incremental page of a session's logs.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OutputPage {
    pub id: String,
    pub stdout: String,
    pub stderr: String,
    /// Pass this back as `--since` to get only what was appended afterwards.
    ///
    /// Logs are append-only and stop at [`LOG_CAP`], never rotated, so an offset
    /// stays meaningful for the life of the session — a cursor cannot silently
    /// start pointing at different content.
    pub next_cursor: u64,
    /// The disk cap was hit: the logs are incomplete by design.
    pub truncated_log: bool,
    /// The requested cursor was past the end of the logs (a stale or mistyped
    /// cursor). Nothing is returned and `next_cursor` resyncs to the real end.
    pub reset: bool,
}

/// Stop a detached remote run.
///
/// The local identity layer cannot help here: the pid belongs to another host,
/// so the check is remote and structural instead — the process-group leader pid
/// came from the wrapper's own `echo $$`, and the group is signalled so the
/// descendants of a pipeline go with it. A pid that does not exist is reported
/// as already finished rather than as a failed kill.
fn kill_remote(
    id: &str,
    mut st: SessionState,
    remote: &RemoteSession,
) -> Result<SessionState, String> {
    let pid = remote.pid;
    let script = format!(
        "kill -TERM -{pid} 2>/dev/null || kill -TERM {pid} 2>/dev/null; sleep 0.3; if kill -0 {pid} 2>/dev/null; then kill -KILL -{pid} 2>/dev/null || kill -KILL {pid} 2>/dev/null; fi; if kill -0 {pid} 2>/dev/null; then echo {still}; else echo {gone}; fi",
        pid = pid,
        still = REMOTE_RUNNING,
        gone = REMOTE_NO_RC,
    );
    let r = crate::transport::ssh_run(&remote.target(), &script);
    let probe = classify_remote_probe(&r.stdout);
    let finished_at = now_millis();
    st.finished_at = Some(finished_at);
    st.duration_ms = finished_at.saturating_sub(st.started_at);
    match probe {
        RemoteProbe::Running => {
            st.status = "running".into();
            st.hint = Some("the remote process survived SIGTERM and SIGKILL".into());
        }
        _ => {
            st.status = "killed".into();
            st.exit_code = None;
        }
    }
    write_json(&session_dir(id).join("state.json"), &st)?;
    Ok(st)
}

/// Current end offset of a session's logs, for callers that want to switch from
/// `--tail` to cursor mode without missing or repeating anything.
pub fn log_len(id: &str) -> u64 {
    let dir = session_dir(id);
    [dir.join("stdout.log"), dir.join("stderr.log")]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
}

/// Everything appended to a session's logs at or after `cursor`.
///
/// The agent-facing loop this exists for: `--since 0`, do work, `--since
/// <next_cursor>`, … instead of re-reading (and re-parsing) the same tail.
pub fn output_since(id: &str, cursor: u64) -> Result<OutputPage, String> {
    let st = status(id)?;
    if let Some(remote) = &st.remote {
        // `tail -c +N` is 1-based, so cursor+1 continues exactly where the last
        // page stopped. The remote log is never capped, so no reset is possible
        // beyond a cursor that is simply ahead of it.
        let script = format!(
            "wc -c < {log} 2>/dev/null; tail -c +{from} {log} 2>/dev/null",
            log = posix_quote(&remote.log),
            from = cursor.saturating_add(1)
        );
        let r = crate::transport::ssh_run(&remote.target(), &script);
        let mut lines = r.stdout.splitn(2, '\n');
        let len: u64 = lines.next().unwrap_or("").trim().parse().unwrap_or(0);
        let body = lines.next().unwrap_or("").to_string();
        let reset = cursor > len;
        return Ok(OutputPage {
            id: id.to_string(),
            stdout: if reset { String::new() } else { body },
            stderr: String::new(),
            next_cursor: len.max(cursor),
            truncated_log: false,
            reset,
        });
    }
    let dir = session_dir(id);
    let (stdout, so_next, so_reset) = read_since(&dir.join("stdout.log"), cursor);
    let (stderr, se_next, se_reset) = read_since(&dir.join("stderr.log"), cursor);
    Ok(OutputPage {
        id: id.to_string(),
        stdout,
        stderr,
        // One cursor for both streams: they advance independently, so the
        // caller-facing value is the furthest either of them reached.
        next_cursor: so_next.max(se_next),
        truncated_log: st.truncated_log,
        reset: so_reset || se_reset,
    })
}

/// Read from `cursor` to EOF. Returns `(text, next_cursor, reset)`.
///
/// A cursor that lands mid-character (only possible if a caller invents one) is
/// advanced to the next boundary rather than yielding U+FFFD; a cursor past the
/// end reports `reset` so the caller knows it missed nothing but lost its place.
fn read_since(path: &Path, cursor: u64) -> (String, u64, bool) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return (String::new(), cursor, false),
    };
    let end = bytes.len() as u64;
    if cursor > end {
        return (String::new(), end, true);
    }
    let mut start = cursor as usize;
    // Never split a codepoint.
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    (
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        end,
        false,
    )
}

/// Kill a running session: SIGTERM the runner (POSIX) / taskkill the tree
/// (Windows), wait briefly for the runner to record a terminal state, then
/// force-mark `killed` if it did not.
///
/// Before signalling, the stored runner identity (generation token + start
/// epoch, captured at spawn) is verified: a stale session whose runner pid
/// was recycled must not kill an innocent process — the kill is refused with
/// a `PID_REUSED` classification. Sessions started before identity tracking
/// (no `identity.json`) keep the legacy unverified behavior.
pub fn kill(id: &str) -> Result<SessionState, String> {
    let st = status(id)?;
    if st.is_terminal() {
        return Ok(st);
    }
    if let Some(remote) = st.remote.clone() {
        return kill_remote(id, st, &remote);
    }
    let pid = st.pid.ok_or("session has no runner pid")?;

    if let Some(identity) = load_identity(id)? {
        let expected = ExpectedIdentity {
            pid,
            generation_token: identity.generation_token,
            start_epoch_ms: identity.start_epoch_ms,
            token_observable: identity.token_observable,
        };
        let verdict =
            process_identity::verify(&expected, process_identity::IDENTITY_EPOCH_TOLERANCE_MS);
        match &verdict {
            IdentityVerdict::Matches => {}
            IdentityVerdict::NotRunning => {
                // Runner already gone (exited or zombie): reconcile from the
                // durable facts instead of blindly overwriting with
                // `interrupted` — a recorded exit code must survive.
                return status(id);
            }
            IdentityVerdict::StartEpochMismatch { .. } | IdentityVerdict::TokenMismatch => {
                return Err(format!(
                    "refusing to kill session {}: PID_REUSED — {}",
                    id,
                    verdict.describe()
                ));
            }
            IdentityVerdict::Unverifiable => {
                // Fail closed: the runner pid exists but nothing ties it to the
                // stored identity (no start epoch, token not observable), so
                // signalling it could hit an innocent process.
                return Err(format!(
                    "refusing to kill session {}: IDENTITY_UNVERIFIABLE — {}",
                    id,
                    verdict.describe()
                ));
            }
        }
    }

    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let deadline = Instant::now() + KILL_WAIT;
    loop {
        if let Ok(cur) = load_state(id) {
            if cur.is_terminal() {
                return Ok(cur);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The runner did not write a terminal state in time: mark it ourselves.
    // First reconcile the durable facts once more: if the exit was already
    // observed, keep it (with drain_pending when `.drained` is missing)
    // rather than replacing it with `killed`.
    if let Ok(reconciled) = status_with_settle(id, false) {
        if reconciled.is_terminal() {
            return Ok(reconciled);
        }
    }
    let mut final_st = load_state(id)?;
    final_st.status = "killed".into();
    final_st.finished_at = Some(now_millis());
    write_json(&session_dir(id).join("state.json"), &final_st)?;
    Ok(final_st)
}

/// List all sessions, newest first.
pub fn list() -> Vec<SessionState> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(id) = path.file_name().and_then(|s| s.to_str()) {
                if let Ok(mut st) = status_with_settle(id, false) {
                    // re-check staleness was handled by status()
                    let _ = &mut st;
                    out.push(st);
                }
            }
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.started_at));
    out
}

/// Poll until the session reaches a terminal state (or the timeout elapses).
pub fn wait(id: &str, timeout_ms: u64) -> Result<SessionState, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let st = status(id)?;
        if st.is_terminal() {
            return Ok(st);
        }
        if Instant::now() >= deadline {
            return Ok(st);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// --- internals ---

fn session_dir(id: &str) -> PathBuf {
    sessions_dir().join(id)
}

fn load_state(id: &str) -> Result<SessionState, String> {
    let path = session_dir(id).join("state.json");
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("no such session `{}`: {}", id, e))?;
    serde_json::from_str(&text).map_err(|e| format!("session `{}` state corrupt: {}", id, e))
}

/// The exit fact written by the runner at the moment exec observed the exit.
fn load_exit_fact(id: &str) -> Result<Option<crate::exec::ExitFact>, String> {
    load_fact(&session_dir(id).join("exit.json"), id, "exit")
}

/// The drain fact written after the bounded post-exit drain finished.
fn load_drained_fact(id: &str) -> Result<Option<DrainedFact>, String> {
    load_fact(&session_dir(id).join(".drained"), id, "drained")
}

fn load_fact<T: serde::de::DeserializeOwned>(
    path: &Path,
    id: &str,
    what: &str,
) -> Result<Option<T>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("session `{}` {} fact unreadable: {}", id, what, e)),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("session `{}` {} fact corrupt: {}", id, what, e))
}

/// The runner identity sidecar, if present (sessions started before identity
/// tracking have none and keep the legacy kill behavior).
fn load_identity(id: &str) -> Result<Option<SessionIdentity>, String> {
    let path = session_dir(id).join("identity.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("session `{}` identity corrupt: {}", id, e))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    write_json_atomic(path, value)
}

/// Atomic tmp + rename for any fact file name (including dotfiles such as
/// `.drained`, where `with_extension` would mangle the name).
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid fact path: {}", path.display()))?;
    let tmp = path.with_file_name(format!("{}.tmp", name));
    let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn open_append(path: PathBuf) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

fn read_tail(path: &Path, tail_bytes: usize) -> String {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return String::new(),
    };
    if bytes.len() <= tail_bytes {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    // Trim to a char boundary so the tail never starts mid-codepoint.
    let mut start = bytes.len() - tail_bytes;
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "{:x}{:x}{:x}",
        std::process::id(),
        t,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn pid_alive(pid: u32) -> bool {
    // Zombie-aware: a zombie has already exited and its pid is one step from
    // reuse, so it must not keep a session marked "running".
    process_identity::is_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("unirun-sess-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_tail_keeps_char_boundary() {
        let path = std::env::temp_dir().join(format!("unirun-tail-{}", std::process::id()));
        std::fs::write(&path, "abcdef中文".as_bytes()).unwrap();
        let t = read_tail(&path, 4);
        assert!(t.ends_with("文"), "tail: {:?}", t);
        assert!(!t.contains('\u{FFFD}'));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn status_of_maps_exec_result() {
        let mut r = ExecResult::success(String::new(), String::new(), "bash");
        assert_eq!(status_of(&r), "completed");
        r.exit_code = Some(3);
        r.error_class = Some("NOT_FOUND".into());
        assert_eq!(status_of(&r), "failed");
        r.timed_out = true;
        assert_eq!(status_of(&r), "timed_out");
        r.timed_out = false;
        r.aborted = true;
        assert_eq!(status_of(&r), "aborted");
    }

    #[test]
    fn sessions_dir_uses_unirun_home() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("dir");
        std::env::set_var("UNIRUN_HOME", &home);
        assert_eq!(sessions_dir(), home.join("sessions"));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn kill_refuses_recycled_identity() {
        // Needs the platform probe (ps/CIM) to see our own process; without it
        // the identity reads as `NotRunning` and this test would assert on the
        // wrong arm. Skip instead of failing for a missing capability.
        if !process_identity::platform_probe_available() {
            eprintln!("skipping: this environment cannot report process identities");
            return;
        }
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("killreuse");
        std::env::set_var("UNIRUN_HOME", &home);
        // Fake a "running" session whose identity points at OUR live process
        // with a foreign token: kill must refuse (PID_REUSED) instead of
        // signalling an innocent pid.
        let id = "fakesession".to_string();
        let dir = session_dir(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let state = SessionState {
            id: id.clone(),
            label: "fake".into(),
            status: "running".into(),
            pid: Some(std::process::id()),
            started_at: now_millis(),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        };
        write_json(&dir.join("state.json"), &state).unwrap();
        write_json(
            &dir.join("identity.json"),
            &SessionIdentity {
                pid: std::process::id(),
                generation_token: "ur-not-ours".into(),
                start_epoch_ms: None,
                token_observable: true,
            },
        )
        .unwrap();
        let err = kill(&id).unwrap_err();
        assert!(err.contains("PID_REUSED"), "err: {}", err);
        // The innocent process must still be alive (kill was refused).
        assert!(process_identity::is_alive(std::process::id()));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A runner pid is not our child (the session outlives the process that
    /// started it), so an identity that cannot be checked at all must fail
    /// closed: refusing and naming the reason beats signalling a pid that may
    /// belong to someone else. Windows sessions are exactly this shape
    /// (`token_observable: false`) whenever the spawn-time epoch snapshot
    /// failed.
    #[test]
    fn kill_refuses_unverifiable_identity() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("killunver");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "unverifiablesession".to_string();
        let dir = session_dir(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let state = SessionState {
            id: id.clone(),
            label: "unverifiable".into(),
            status: "running".into(),
            pid: Some(std::process::id()),
            started_at: now_millis(),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        };
        write_json(&dir.join("state.json"), &state).unwrap();
        // No start epoch and no observable token: nothing ties the pid to this
        // session, so the verdict is `Unverifiable` whether or not the probe
        // works — which makes this assertion environment-independent.
        write_json(
            &dir.join("identity.json"),
            &SessionIdentity {
                pid: std::process::id(),
                generation_token: "ur-not-ours".into(),
                start_epoch_ms: None,
                token_observable: false,
            },
        )
        .unwrap();
        let err = kill(&id).unwrap_err();
        assert!(err.contains("IDENTITY_UNVERIFIABLE"), "err: {}", err);
        // Refused means nothing was signalled.
        assert!(process_identity::is_alive(std::process::id()));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn kill_marks_not_running_session_interrupted() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("killgone");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "gonesession".to_string();
        let dir = session_dir(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let state = SessionState {
            id: id.clone(),
            label: "fake".into(),
            status: "running".into(),
            pid: Some(999_999_999), // certainly gone
            started_at: now_millis().saturating_sub(1_000),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        };
        write_json(&dir.join("state.json"), &state).unwrap();
        let st = kill(&id).unwrap();
        assert_eq!(st.status, "interrupted", "state: {:?}", st);
        assert!(st.finished_at.is_some());
        assert!(st.duration_ms > 0);
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Regression: the runner publishes its own terminal state, and
    /// stale-detection used to overwrite it with `interrupted` whenever the
    /// runner finished during the liveness probe (macOS `ps` made that window
    /// wide enough to lose reliably). A terminal write that lands while
    /// `status` is waiting must win, both in the returned value and on disk.
    #[test]
    fn status_keeps_a_terminal_state_that_lands_during_stale_check() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("settle");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "settlesession".to_string();
        let dir = session_dir(&id);
        std::fs::create_dir_all(&dir).unwrap();

        // A "running" session whose runner pid is certainly gone.
        let running = SessionState {
            id: id.clone(),
            label: "fake".into(),
            status: "running".into(),
            pid: Some(999_999_999),
            started_at: now_millis().saturating_sub(1_000),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        };
        write_json(&dir.join("state.json"), &running).unwrap();

        // Stand in for the runner: publish the real verdict shortly after
        // stale-detection has already seen the dead pid.
        let mut completed = running.clone();
        completed.status = "completed".into();
        completed.exit_code = Some(0);
        completed.encoding = "utf-8".into();
        let writer_dir = dir.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            completed.finished_at = Some(now_millis());
            write_json(&writer_dir.join("state.json"), &completed).unwrap();
        });

        let st = status(&id).unwrap();
        writer.join().unwrap();

        assert_eq!(
            st.status, "completed",
            "stale-detection clobbered the runner's verdict: {:?}",
            st
        );
        assert_eq!(st.exit_code, Some(0));
        assert_eq!(
            load_state(&id).unwrap().status,
            "completed",
            "on-disk record must keep the runner's verdict"
        );

        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The probe's three answers, plus the one that matters most: unparseable
    /// output (an ssh error) must never read as "still running", or a dead
    /// session would be reported alive forever.
    #[test]
    fn remote_probe_classification() {
        assert_eq!(
            classify_remote_probe("__UNIRUN_RUNNING__\n"),
            RemoteProbe::Running
        );
        assert_eq!(classify_remote_probe("0\n"), RemoteProbe::Exited(0));
        assert_eq!(classify_remote_probe("42\n"), RemoteProbe::Exited(42));
        assert_eq!(
            classify_remote_probe("__UNIRUN_NO_RC__\n"),
            RemoteProbe::Vanished
        );
        assert_eq!(
            classify_remote_probe("ssh: connect to host x port 22: Connection refused\n"),
            RemoteProbe::Unreachable
        );
        assert_eq!(classify_remote_probe(""), RemoteProbe::Unreachable);
        // The rc file wins when both appear (the process could have exited
        // between the two checks).
        assert_eq!(
            classify_remote_probe("7\n__UNIRUN_RUNNING__"),
            RemoteProbe::Running,
            "last line is the state check"
        );
    }

    /// A detached record must carry everything the later `bg status/output/kill`
    /// needs to reconnect with the same identity, and `target()` must give it
    /// back unchanged.
    #[test]
    fn remote_record_round_trips_through_the_state_file() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("remote-record");
        std::env::set_var("UNIRUN_HOME", &home);

        let ssh = crate::transport::SshTarget {
            host: "nas.example".into(),
            shell: crate::spec::Shell::Bash,
            timeout_ms: 5_000,
            connect_timeout: 7,
            user: Some("admin".into()),
            port: Some(2222),
            identity_file: Some(std::path::PathBuf::from("/tmp/id_ed25519")),
            workdir: None,
            env: Vec::new(),
            max_output_bytes: 4_096,
            output_encoding: Some("gbk".into()),
            drain_ms: 0,
        };
        let run = crate::transport::DetachedRun {
            host: "nas.example".into(),
            pid: 4242,
            log: "/tmp/unirun-x.log".into(),
            rc_file: "/tmp/unirun-x.rc".into(),
            script_file: "/tmp/unirun-x.sh".into(),
        };
        let spec = SessionSpec {
            command: "long-job".into(),
            shell: Some("bash".into()),
            workdir: None,
            timeout_ms: 5_000,
            drain_ms: 0,
        };
        let st = attach_remote(&run, "nightly", &spec, &ssh).unwrap();
        assert_eq!(st.status, "running");
        assert_eq!(st.pid, Some(4242));

        let loaded = load_state(&st.id).unwrap();
        let remote = loaded.remote.expect("remote handles must persist");
        assert_eq!(remote.pid, 4242);
        assert_eq!(remote.host, "nas.example");
        assert_eq!(remote.rc_file, "/tmp/unirun-x.rc");
        let rebuilt = remote.target();
        assert_eq!(rebuilt.user.as_deref(), Some("admin"));
        assert_eq!(rebuilt.port, Some(2222));
        assert_eq!(rebuilt.connect_timeout, 7);
        assert_eq!(rebuilt.max_output_bytes, 4_096);
        assert_eq!(rebuilt.output_encoding.as_deref(), Some("gbk"));
        assert_eq!(rebuilt.shell, crate::spec::Shell::Bash);
        // The spec travels with the session for inspection.
        let spec_text = std::fs::read_to_string(session_dir(&st.id).join("spec.json")).unwrap();
        assert!(spec_text.contains("long-job"));

        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn fake_state(id: &str, status: &str, pid: Option<u32>) -> SessionState {
        SessionState {
            id: id.to_string(),
            label: "fake".into(),
            status: status.to_string(),
            pid,
            started_at: now_millis().saturating_sub(100),
            finished_at: None,
            exit_code: None,
            error_class: None,
            hint: None,
            truncated: false,
            truncated_log: false,
            duration_ms: 0,
            encoding: String::new(),
            shell_used: String::new(),
            remote: None,
            drained: None,
            drain_pending: None,
            drain_timeout: None,
        }
    }

    fn fake_exit(exit_code: Option<i32>) -> crate::exec::ExitFact {
        crate::exec::ExitFact {
            exit_code,
            signal: None,
            ended_at: now_millis(),
            timed_out: false,
            aborted: false,
            exit_code_confidence: crate::spec::ExitCodeConfidence::Observed,
        }
    }

    fn fake_drained(drain_timeout: bool, truncated: bool, truncated_log: bool) -> DrainedFact {
        DrainedFact {
            drain_timeout,
            truncated,
            truncated_log,
            log_write_failed: false,
            drained_at: now_millis(),
        }
    }

    /// Exec's drain can complete normally while the log consumer is still
    /// behind: budget exhaustion must surface as truncated_log (not silent
    /// loss), including in `.drained`, with drain_timeout still false.
    #[test]
    fn log_budget_truncation_is_reported_when_exec_drain_completed() {
        let home = temp_home("log-budget");
        let mut sink = LogDrain::new(&home);
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..5 {
            tx.send(crate::exec::StreamChunk {
                stream: crate::exec::StreamKind::Stdout,
                text: "xxxxxxxxxxxxxxxx\n".into(),
            })
            .unwrap();
        }
        let stop = std::sync::atomic::AtomicBool::new(true);
        let hard_stop = std::sync::atomic::AtomicBool::new(false);
        let outcome = drain_log_until_stopped(
            &rx,
            &mut sink,
            &stop,
            &hard_stop,
            Duration::from_secs(60),
            Duration::from_secs(60),
            1,
        );
        assert!(
            outcome.budget_truncated,
            "queued output exceeded the budget"
        );
        assert!(
            !outcome.truncated_log,
            "the 1 MiB cap was never reached; only the stop budget was"
        );
        assert!(!outcome.log_write_failed);
        assert!(outcome.effective_truncated_log());
        assert!(outcome.budget_hint().is_some());

        // The runner's merge path: exec finished its drain normally
        // (drain_timeout=false), yet lost queued output is visible.
        let result = ExecResult::success(String::new(), String::new(), "bash");
        assert!(!result.drain_timeout);
        let fact = drained_fact_from(&result, &outcome, now_millis());
        assert!(!fact.drain_timeout, "exec drain completed normally");
        assert!(
            fact.truncated_log,
            "budget loss must be visible: {:?}",
            fact
        );
        drop(tx);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Normal small output must not be misreported as budget-truncated.
    #[test]
    fn log_small_output_is_not_marked_budget_truncated() {
        let home = temp_home("log-small");
        let mut sink = LogDrain::new(&home);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::exec::StreamChunk {
            stream: crate::exec::StreamKind::Stdout,
            text: "ok\n".into(),
        })
        .unwrap();
        drop(tx);
        let stop = std::sync::atomic::AtomicBool::new(true);
        let hard_stop = std::sync::atomic::AtomicBool::new(false);
        let outcome = drain_log_until_stopped(
            &rx,
            &mut sink,
            &stop,
            &hard_stop,
            LOG_STOP_GRACE_BUDGET,
            LOG_STOP_HARD_BUDGET,
            LOG_STOP_MAX_CHUNKS,
        );
        assert!(!outcome.budget_truncated);
        assert!(!outcome.truncated_log);
        assert!(!outcome.log_write_failed);
        assert!(!outcome.effective_truncated_log());
        assert!(outcome.budget_hint().is_none());
        let result = ExecResult::success(String::new(), String::new(), "bash");
        let fact = drained_fact_from(&result, &outcome, now_millis());
        assert!(!fact.drain_timeout);
        assert!(!fact.truncated_log);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Only the exit fact on disk, runner still alive mid-drain: the status
    /// must be `draining` (non-terminal), with the exit code readable, and no
    /// `.drained` fact invented by the reader.
    #[test]
    fn exit_fact_without_drain_is_draining_while_runner_lives() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("draining-alive");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "drainingalive";
        let dir = session_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        write_json(
            &dir.join("state.json"),
            &fake_state(id, "running", Some(std::process::id())),
        )
        .unwrap();
        write_json(&dir.join("exit.json"), &fake_exit(Some(7))).unwrap();

        let got = status(id).unwrap();
        assert_eq!(got.status, "draining", "{:?}", got);
        assert!(
            !got.is_terminal(),
            "draining must not read as terminal: {:?}",
            got
        );
        assert_eq!(got.exit_code, Some(7));
        assert_eq!(got.drained, Some(false));
        assert_eq!(got.drain_pending, Some(true));
        assert!(
            !dir.join(".drained").exists(),
            "the reader must not write it"
        );
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Exit fact present, no `.drained`, runner gone: synthesize a terminal
    /// verdict from the exit fact, keep the exit code, and say the drain did
    /// not finish.
    #[test]
    fn exit_fact_without_drain_survives_a_dead_runner() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("draining-dead");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "drainingdead";
        let dir = session_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        write_json(
            &dir.join("state.json"),
            &fake_state(id, "running", Some(999_999_999)),
        )
        .unwrap();
        write_json(&dir.join("exit.json"), &fake_exit(Some(7))).unwrap();

        let got = status_with_settle(id, false).unwrap();
        assert_ne!(got.status, "completed", "{:?}", got);
        assert_eq!(got.status, "failed", "{:?}", got);
        assert_eq!(got.exit_code, Some(7), "the exit code must not be lost");
        assert_eq!(got.drained, Some(false));
        assert_eq!(got.drain_pending, Some(true));
        let hint = got.hint.clone().unwrap_or_default();
        assert!(
            hint.contains("incomplete") && hint.contains("drain"),
            "hint must flag the unfinished drain: {hint:?}"
        );
        let on_disk = load_state(id).unwrap();
        assert_eq!(on_disk.exit_code, Some(7));
        assert_eq!(on_disk.drain_pending, Some(true));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A zero exit with no `.drained` and a dead runner must NOT be reported as
    /// completed: the output may be incomplete, and consumers that check only
    /// `status == "completed"` would miss `drain_pending`.
    #[test]
    fn zero_exit_without_drain_is_not_completed() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("draining-dead-zero");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "drainingdeadzero";
        let dir = session_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        write_json(
            &dir.join("state.json"),
            &fake_state(id, "running", Some(999_999_999)),
        )
        .unwrap();
        write_json(&dir.join("exit.json"), &fake_exit(Some(0))).unwrap();

        let got = status_with_settle(id, false).unwrap();
        assert_ne!(got.status, "completed", "{:?}", got);
        assert_eq!(got.status, "interrupted", "{:?}", got);
        assert_eq!(got.exit_code, Some(0), "the exit code must not be lost");
        assert_eq!(got.drained, Some(false));
        assert_eq!(got.drain_pending, Some(true));
        let hint = got.hint.clone().unwrap_or_default();
        assert!(
            hint.contains("incomplete") && hint.contains("drain"),
            "hint must flag the unfinished drain: {hint:?}"
        );
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Both facts present (runner died before publishing state.json):
    /// completed with exit code and the drain flags carried through.
    #[test]
    fn exit_and_drain_facts_complete_the_session() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("both-facts");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "bothfacts";
        let dir = session_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        write_json(
            &dir.join("state.json"),
            &fake_state(id, "running", Some(999_999_999)),
        )
        .unwrap();
        write_json(&dir.join("exit.json"), &fake_exit(Some(0))).unwrap();
        write_json(&dir.join(".drained"), &fake_drained(true, true, true)).unwrap();

        let got = status_with_settle(id, false).unwrap();
        assert_eq!(got.status, "completed", "{:?}", got);
        assert_eq!(got.exit_code, Some(0));
        assert_eq!(got.drained, Some(true));
        assert_eq!(got.drain_pending, Some(false));
        assert_eq!(got.drain_timeout, Some(true));
        assert!(got.truncated);
        assert!(got.truncated_log);
        let on_disk = load_state(id).unwrap();
        assert_eq!(on_disk.status, "completed");
        assert_eq!(on_disk.drain_timeout, Some(true));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `.drained` without `exit.json` is abnormal and must never claim
    /// completed: it reads as interrupted with no exit code.
    #[test]
    fn drain_fact_without_exit_is_not_completed() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("drain-only");
        std::env::set_var("UNIRUN_HOME", &home);
        let id = "drainsonly";
        let dir = session_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        write_json(
            &dir.join("state.json"),
            &fake_state(id, "running", Some(999_999_999)),
        )
        .unwrap();
        write_json(&dir.join(".drained"), &fake_drained(false, false, false)).unwrap();

        let got = status_with_settle(id, false).unwrap();
        assert_ne!(got.status, "completed", "{:?}", got);
        assert_eq!(got.status, "interrupted", "{:?}", got);
        assert_eq!(got.exit_code, None);
        assert_eq!(got.drained, Some(true));
        assert!(got
            .hint
            .unwrap_or_default()
            .contains("exit status was never recorded"));
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Legacy state.json without the new fields still deserializes and keeps
    /// its old meaning (terminal stays terminal, dead running → interrupted).
    #[test]
    fn legacy_state_without_new_fields_still_reads() {
        let _guard = crate::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = temp_home("legacy");
        std::env::set_var("UNIRUN_HOME", &home);
        let dir = session_dir("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = r#"{"id":"legacy","label":"old","status":"completed","pid":12345,"started_at":1000,"finished_at":2000,"exit_code":0,"error_class":null,"hint":null,"truncated":false,"truncated_log":false,"duration_ms":1000,"encoding":"utf-8","shell_used":"bash"}"#;
        std::fs::write(dir.join("state.json"), legacy).unwrap();
        let got = status("legacy").unwrap();
        assert_eq!(got.status, "completed");
        assert_eq!(got.exit_code, Some(0));
        assert_eq!(got.drained, None);
        assert_eq!(got.drain_pending, None);
        assert_eq!(got.drain_timeout, None);

        let dir_run = session_dir("legacyrun");
        std::fs::create_dir_all(&dir_run).unwrap();
        let legacy_run = legacy
            .replace("\"completed\"", "\"running\"")
            .replace("\"pid\":12345", "\"pid\":999999999")
            .replace("\"exit_code\":0", "\"exit_code\":null");
        std::fs::write(dir_run.join("state.json"), legacy_run).unwrap();
        let got_run = status_with_settle("legacyrun", false).unwrap();
        assert_eq!(got_run.status, "interrupted", "{:?}", got_run);
        assert_eq!(got_run.exit_code, None);
        assert_eq!(got_run.drained, None);
        std::env::remove_var("UNIRUN_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }
}
