//! Background session integration — real detached runner via the library
//! (UNIRUN_BIN points at the actual binary) and the `unirun bg` CLI.

use std::process::{Command, Stdio};
use std::time::Duration;

fn tmp_home(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("unirun-sess-it-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

static SESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serialized env-scoped session test; returns the session id.
fn with_home(tag: &str, f: impl FnOnce(&std::path::Path)) {
    let _guard = SESS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tmp_home(tag);
    std::env::set_var("UNIRUN_HOME", &home);
    std::env::set_var("UNIRUN_BIN", env!("CARGO_BIN_EXE_unirun"));
    f(&home);
    std::env::remove_var("UNIRUN_HOME");
    std::env::remove_var("UNIRUN_BIN");
    let _ = std::fs::remove_dir_all(&home);
}

/// A command emitting output on both streams, valid in the platform's
/// default shell (bash on POSIX, PowerShell on Windows).
fn output_cmd() -> &'static str {
    if cfg!(windows) {
        "Write-Output 'one'; Write-Output 'two'; Write-Error 'warn'; exit 0"
    } else {
        "printf 'one\\n'; printf 'two' ; echo warn >&2"
    }
}

/// A long-running command valid in the platform's default shell.
fn long_cmd() -> &'static str {
    if cfg!(windows) {
        "Start-Sleep -Seconds 60"
    } else {
        "sleep 60"
    }
}

#[test]
fn library_start_wait_output_roundtrip() {
    with_home("lib", |_| {
        let spec = unirun::spec::ExecSpec {
            command: output_cmd().into(),
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "lib-test").expect("start");
        assert_eq!(st.status, "running");
        let id = st.id.clone();
        let done = unirun::session::wait(&id, 15_000).expect("wait");
        assert_eq!(done.status, "completed", "state: {:?}", done);
        assert_eq!(done.exit_code, Some(0), "state: {:?}", done);
        assert!(done.duration_ms > 0);
        let (so, se, _) = unirun::session::output(&id, 4096).expect("output");
        assert!(so.contains("one") && so.contains("two"), "stdout: {:?}", so);
        assert!(se.to_lowercase().contains("warn"), "stderr: {:?}", se);
    });
}

#[test]
fn library_kill_terminates_long_run() {
    with_home("kill", |_| {
        // A background runner is not this process's child (the session outlives
        // whoever started it), so `kill` verifies the stored identity through
        // the platform probe before signalling and refuses with
        // IDENTITY_UNVERIFIABLE when the probe cannot answer (a sandbox that
        // blocks `ps`, a Windows host where CIM is unavailable). Skipping here
        // keeps that fail-closed behaviour from looking like a broken test.
        if unirun::process_identity::read_start_epoch_ms(std::process::id()).is_none() {
            eprintln!("skipping: this environment cannot report process identities");
            return;
        }
        let spec = unirun::spec::ExecSpec {
            command: long_cmd().into(),
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "kill-test").expect("start");
        let id = st.id.clone();
        std::thread::sleep(Duration::from_millis(400));
        // The session must still be running when we kill it (guards against
        // trivially passing on an instantly-failed command).
        let pre = unirun::session::status(&id).expect("status");
        assert_eq!(pre.status, "running", "state: {:?}", pre);
        let killed = unirun::session::kill(&id).expect("kill");
        assert!(killed.is_terminal(), "state: {:?}", killed);
        let after = unirun::session::status(&id).expect("status");
        assert!(after.is_terminal());
    });
}

#[test]
fn library_timeout_marks_session_timed_out() {
    with_home("to", |_| {
        let spec = unirun::spec::ExecSpec {
            command: long_cmd().into(),
            timeout_ms: 500,
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "to-test").expect("start");
        let id = st.id.clone();
        let done = unirun::session::wait(&id, 15_000).expect("wait");
        assert_eq!(done.status, "timed_out", "state: {:?}", done);
    });
}

#[test]
fn cli_bg_start_status_list() {
    with_home("cli", |home| {
        let child = Command::new(env!("CARGO_BIN_EXE_unirun"))
            .args(["bg", "start", "echo cli-bg", "--label", "cli-test"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bg start");
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("session ") && text.contains("cli-test"),
            "{}",
            text
        );
        // Extract the id (first hex token after "session ").
        let id = text
            .split_whitespace()
            .nth(1)
            .expect("session id")
            .to_string();

        // Wait for completion via the CLI.
        let mut ok = false;
        for _ in 0..100 {
            let st = Command::new(env!("CARGO_BIN_EXE_unirun"))
                .args(["bg", "wait", &id, "--timeout", "2", "--json"])
                .output()
                .unwrap();
            let v: serde_json::Value =
                serde_json::from_slice(&st.stdout).unwrap_or_else(|_| serde_json::json!({}));
            if v["status"] == "completed" {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(ok, "session never completed");

        let list = Command::new(env!("CARGO_BIN_EXE_unirun"))
            .args(["bg", "list", "--json"])
            .output()
            .unwrap();
        let arr: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
        assert!(
            arr.as_array().unwrap().iter().any(|s| s["id"] == id),
            "{}",
            arr
        );

        let out = Command::new(env!("CARGO_BIN_EXE_unirun"))
            .args(["bg", "output", &id])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("cli-bg"), "{}", text);

        let _ = home.join("sessions");
    });
}

#[test]
fn cli_bg_missing_id_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_unirun"))
        .args(["bg", "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// Cursors turn "read the tail again" into "read what is new": the first page
/// carries the whole log and a `next_cursor`, the second page read from that
/// cursor carries nothing (no repeats), and a later read carries only the
/// appended bytes.
#[test]
fn library_output_since_is_incremental() {
    with_home("cursor", |_| {
        let spec = unirun::spec::ExecSpec {
            command: output_cmd().into(),
            ..Default::default()
        };
        let id = unirun::session::start(&spec, "cursor-test")
            .expect("start")
            .id;
        let done = unirun::session::wait(&id, 15_000).expect("wait");
        assert_eq!(done.status, "completed", "state: {:?}", done);

        let first = unirun::session::output_since(&id, 0).expect("first page");
        assert!(first.stdout.contains("one") && first.stdout.contains("two"));
        assert!(first.stderr.to_lowercase().contains("warn"));
        assert!(first.next_cursor > 0);
        assert!(!first.reset);

        // Nothing new since the cursor: empty, same cursor.
        let second = unirun::session::output_since(&id, first.next_cursor).expect("second page");
        assert_eq!(second.stdout, "", "no repeats allowed: {:?}", second);
        assert_eq!(second.stderr, "");
        assert_eq!(second.next_cursor, first.next_cursor);

        // A stale cursor reports a reset instead of silently returning junk.
        let stale = unirun::session::output_since(&id, first.next_cursor + 1_000).expect("stale");
        assert!(
            stale.reset,
            "a cursor past the end must resync: {:?}",
            stale
        );
        assert_eq!(stale.stdout, "");
        assert_eq!(stale.next_cursor, first.next_cursor);
    });
}

/// `next_cursor` is a byte offset, and a cursor that lands mid-codepoint (only
/// reachable if a caller invents one) must not produce invalid text.
#[test]
fn library_output_since_respects_char_boundaries() {
    with_home("cursor-boundary", |_| {
        let spec = unirun::spec::ExecSpec {
            command: "printf '中文'\\n".into(),
            ..Default::default()
        };
        let id = unirun::session::start(&spec, "boundary").expect("start").id;
        unirun::session::wait(&id, 15_000).expect("wait");
        let page = unirun::session::output_since(&id, 1).expect("mid-codepoint start");
        assert!(
            page.stdout.contains('文'),
            "must advance to the next boundary, not emit U+FFFD: {:?}",
            page.stdout
        );
        assert!(!page.stdout.contains('\u{FFFD}'));
    });
}

/// A background session's exit fact is on disk while the bounded drain is
/// still running: the status is `draining` (never completed) with the exit
/// code readable. After the grandchild releases the pipe both facts exist and
/// the session becomes completed.
#[cfg(unix)]
#[test]
fn background_exit_fact_is_durable_before_the_drain_finishes() {
    with_home("facts-live", |home| {
        let marker = home.join("release-pipe");
        let command = format!(
            "(while [ ! -f '{}' ]; do sleep 0.02; done) & echo child-done",
            marker.display()
        );
        let spec = unirun::spec::ExecSpec {
            command,
            drain_ms: 10_000,
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "facts-live").expect("start");
        let id = st.id.clone();
        let dir = unirun::session::sessions_dir().join(&id);
        let exit_path = dir.join("exit.json");
        let mut appeared = false;
        for _ in 0..250 {
            if exit_path.exists() {
                appeared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            appeared,
            "exit.json must be written at exit, before the drain ends"
        );
        let mid = unirun::session::status(&id).expect("status mid-drain");
        assert_eq!(mid.status, "draining", "state mid-drain: {:?}", mid);
        assert!(!mid.is_terminal(), "draining must not be terminal");
        assert_eq!(mid.exit_code, Some(0), "exit code readable mid-drain");
        assert_eq!(mid.drain_pending, Some(true));
        assert_eq!(mid.drained, Some(false));
        assert!(
            !dir.join(".drained").exists(),
            ".drained must not exist mid-drain"
        );
        std::fs::write(&marker, b"go").unwrap();
        let done = unirun::session::wait(&id, 10_000).expect("wait");
        assert_eq!(done.status, "completed", "state: {:?}", done);
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.drained, Some(true));
        assert_eq!(done.drain_pending, Some(false));
        assert_eq!(
            done.drain_timeout,
            Some(false),
            "pipe released before the deadline: {:?}",
            done
        );
        let exit: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&exit_path).unwrap()).unwrap();
        let drained: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".drained")).unwrap()).unwrap();
        assert_eq!(exit["exit_code"], 0);
        assert!(exit["ended_at"].as_u64().unwrap() > 0);
        assert_eq!(exit["timed_out"], false);
        assert_eq!(exit["aborted"], false);
        assert_eq!(drained["drain_timeout"], false);
        assert_eq!(drained["truncated"], false);
        assert_eq!(drained["truncated_log"], false);
        assert_eq!(drained["log_write_failed"], false);
        assert!(
            drained["drained_at"].as_u64().unwrap() >= exit["ended_at"].as_u64().unwrap(),
            "drained_at must not precede ended_at: {drained} vs {exit}"
        );
    });
}

/// The bounded drain still bounds the session even when a grandchild keeps
/// holding the pipe: a small `drain_ms` finishes the session, sets
/// `drain_timeout`/`truncated_log`, and writes both fact files.
#[cfg(unix)]
#[test]
fn background_drain_timeout_is_still_bounded() {
    with_home("facts-timeout", |_| {
        let spec = unirun::spec::ExecSpec {
            command: "sleep 2 & echo started".into(),
            drain_ms: 300,
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "facts-timeout").expect("start");
        let id = st.id.clone();
        let dir = unirun::session::sessions_dir().join(&id);
        let started = std::time::Instant::now();
        let done = unirun::session::wait(&id, 10_000).expect("wait");
        let elapsed = started.elapsed();
        assert_eq!(done.status, "completed", "state: {:?}", done);
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.drain_timeout, Some(true), "state: {:?}", done);
        assert_eq!(done.drained, Some(true));
        assert_eq!(done.drain_pending, Some(false));
        assert_eq!(done.truncated_log, false);
        assert!(
            elapsed < Duration::from_millis(1_500),
            "the session must not wait for the grandchild: {elapsed:?}"
        );
        let exit: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("exit.json")).expect("exit.json"),
        )
        .unwrap();
        let drained: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".drained")).expect(".drained"))
                .unwrap();
        assert_eq!(exit["exit_code"], 0);
        assert_eq!(exit["timed_out"], false);
        assert_eq!(drained["drain_timeout"], true);
        assert_eq!(drained["truncated"], false);
        assert_eq!(drained["truncated_log"], false);
        assert_eq!(drained["log_write_failed"], false);
        assert!(drained["drained_at"].as_u64().unwrap() >= exit["ended_at"].as_u64().unwrap());
    });
}

/// Existing truncation flags still hold with the fact files: >1 MiB of output
/// hits the capture cap (`truncated`) and the per-log file cap
/// (`truncated_log`), both recorded in `.drained` and state.json.
#[cfg(unix)]
#[test]
fn background_large_output_still_flags_truncation() {
    with_home("facts-trunc", |_| {
        let spec = unirun::spec::ExecSpec {
            command: "yes x | head -c 1100000".into(),
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "facts-trunc").expect("start");
        let id = st.id.clone();
        let dir = unirun::session::sessions_dir().join(&id);
        let done = unirun::session::wait(&id, 15_000).expect("wait");
        assert_eq!(done.status, "completed", "state: {:?}", done);
        assert_eq!(done.exit_code, Some(0));
        assert!(done.truncated, "capture cap flag: {:?}", done);
        assert!(done.truncated_log, "log cap flag: {:?}", done);
        assert_eq!(done.drain_timeout, Some(false), "state: {:?}", done);
        let drained: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".drained")).expect(".drained"))
                .unwrap();
        assert_eq!(drained["truncated"], true);
        assert_eq!(drained["truncated_log"], true);
        assert_eq!(drained["drain_timeout"], false);
        assert!(dir.join("exit.json").exists());
    });
}

/// A descendant that keeps writing must not turn the bounded drain into an
/// unbounded wait: the runner's log thread stops on its stop flag even while
/// chunks keep arriving, so `.drained`/state are published within the drain
/// budget (far sooner than an endless writer would ever finish).
#[cfg(unix)]
#[test]
fn background_continuous_output_cannot_unbound_the_drain() {
    with_home("facts-stream", |home| {
        let pid_file = home.join("writer.pid");
        let command = format!(
            "(while :; do printf 'xxxxxxxxxxxxxxxx\\n'; done) & echo $! > '{}'; echo started",
            pid_file.display()
        );
        let spec = unirun::spec::ExecSpec {
            command,
            drain_ms: 250,
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "facts-stream").expect("start");
        let id = st.id.clone();
        let dir = unirun::session::sessions_dir().join(&id);
        let started = std::time::Instant::now();
        let done = unirun::session::wait(&id, 8_000).expect("wait");
        let elapsed = started.elapsed();
        // Stop the endless writer no matter how the assertions below go.
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        assert_eq!(done.status, "completed", "state: {:?}", done);
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(
            done.drain_timeout,
            Some(true),
            "the continuous writer must hit the drain deadline: {:?}",
            done
        );
        assert_eq!(done.drained, Some(true), "state: {:?}", done);
        assert_eq!(done.drain_pending, Some(false));
        assert!(
            elapsed < Duration::from_millis(5_000),
            "the session must not wait for the endless writer: {elapsed:?}"
        );
        let exit: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("exit.json")).expect("exit.json"),
        )
        .unwrap();
        let drained: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".drained")).expect(".drained"))
                .unwrap();
        assert_eq!(exit["exit_code"], 0);
        assert!(exit["ended_at"].as_u64().unwrap() > 0);
        assert_eq!(exit["timed_out"], false);
        assert_eq!(exit["aborted"], false);
        assert_eq!(drained["drain_timeout"], true);
        assert_eq!(
            drained["truncated_log"], done.truncated_log,
            "state.json and .drained must agree on the log flag: {drained}"
        );
        assert!(
            drained["drained_at"].as_u64().unwrap() >= exit["ended_at"].as_u64().unwrap(),
            "drained_at must not precede ended_at: {drained} vs {exit}"
        );
    });
}

/// Real fault window: kill the runner while it is draining (exit.json exists,
/// `.drained` does not). The synthesized status must not be `completed` even
/// for a zero exit, must keep the exit code, and must flag the unfinished
/// drain.
#[cfg(unix)]
#[test]
fn killing_the_runner_mid_drain_never_completes_the_session() {
    with_home("facts-kill-runner", |home| {
        let marker = home.join("release-pipe");
        let command = format!(
            "(while [ ! -f '{}' ]; do sleep 0.02; done) & echo started",
            marker.display()
        );
        let spec = unirun::spec::ExecSpec {
            command,
            drain_ms: 10_000,
            ..Default::default()
        };
        let st = unirun::session::start(&spec, "facts-kill-runner").expect("start");
        let id = st.id.clone();
        let dir = unirun::session::sessions_dir().join(&id);
        let exit_path = dir.join("exit.json");
        let mut appeared = false;
        for _ in 0..250 {
            if exit_path.exists() {
                appeared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(appeared, "exit.json must exist before the kill");
        let mid = unirun::session::status(&id).expect("status mid-drain");
        assert_eq!(mid.status, "draining", "state mid-drain: {:?}", mid);
        assert_eq!(mid.exit_code, Some(0));
        assert!(
            !dir.join(".drained").exists(),
            ".drained must not exist yet"
        );
        let pid = mid.pid.expect("runner pid");
        let rc = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert_eq!(rc, 0, "the runner kill must be delivered");

        let deadline = std::time::Instant::now() + Duration::from_millis(6_000);
        let got = loop {
            let cur = unirun::session::status(&id).expect("status after kill");
            if cur.is_terminal() {
                break cur;
            }
            if std::time::Instant::now() >= deadline {
                panic!("killed runner was not reconciled: {:?}", cur);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // Let the pipe-holding grandchild exit so the test cleans up.
        let _ = std::fs::write(&marker, b"release");

        assert_ne!(got.status, "completed", "state: {:?}", got);
        assert_eq!(got.status, "interrupted", "state: {:?}", got);
        assert_eq!(got.exit_code, Some(0), "the exit code must be preserved");
        assert_eq!(got.drained, Some(false));
        assert_eq!(got.drain_pending, Some(true));
        assert!(
            !dir.join(".drained").exists(),
            "the killed runner must not leave a drain fact behind"
        );
        let hint = got.hint.clone().unwrap_or_default();
        assert!(
            hint.contains("incomplete") && hint.contains("drain"),
            "hint must flag the unfinished drain: {hint:?}"
        );
    });
}
