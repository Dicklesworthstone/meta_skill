//! Subprocess output capture with a deadline covering the process and its pipes.

use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::error::{MsError, Result};

/// Capture a noninteractive command until an absolute deadline.
///
/// Both streams are drained concurrently. Retain at most `max_output_bytes + 1`
/// bytes from each stream so callers can detect truncation without blocking a
/// noisy child. Protocol callers must reject truncated output before parsing it.
/// Descendants that keep an inherited pipe open cannot extend the deadline.
pub(crate) fn output_until(
    command: &mut Command,
    deadline: Instant,
    max_output_bytes: usize,
) -> Result<Output> {
    let timed_out = || MsError::Timeout("command deadline exceeded".to_string());
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        MsError::Config(format!(
            "failed to execute command '{}': {error}",
            command.get_program().to_string_lossy()
        ))
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (stdout_tx, stdout_rx) = std::sync::mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = stdout_tx.send(capture_bounded(stdout, max_output_bytes));
    });
    std::thread::spawn(move || {
        let _ = stderr_tx.send(capture_bounded(stderr, max_output_bytes));
    });

    loop {
        if Instant::now() >= deadline {
            terminate_child(&mut child);
            return Err(timed_out());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // A background descendant can keep either pipe open after its
                // shell exits. Reading output must obey the same deadline.
                let capture = || -> Result<Output> {
                    let stdout = stdout_rx
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .map_err(|_| timed_out())??;
                    let stderr = stderr_rx
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .map_err(|_| timed_out())??;
                    Ok(Output {
                        status,
                        stdout,
                        stderr,
                    })
                };
                let output = capture();
                // A descendant may close both pipes and keep running after
                // the shell exits. Clean up its group even after success.
                terminate_child(&mut child);
                return output;
            }
            Ok(None) => {}
            Err(error) => {
                terminate_child(&mut child);
                return Err(MsError::Config(format!("failed to poll command: {error}")));
            }
        }
        std::thread::sleep(
            Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Drain the pipe completely while retaining only the requested prefix and a
/// truncation sentinel. This also supports callers that need the complete output.
pub(crate) fn capture_bounded(mut reader: impl Read, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let limit = max_bytes.saturating_add(1);
    let mut retained = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0u8; 8192];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let keep = count.min(limit.saturating_sub(retained.len()));
        retained.extend_from_slice(&buffer[..keep]);
    }
    Ok(retained)
}

/// Stop the process group and reap the direct child without waiting for readers.
fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = format!("-{}", child.id());
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_expired_deadline_never_starts_the_command() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command
            .args(["-c", "printf started > marker"])
            .current_dir(directory.path());
        let error = output_until(&mut command, Instant::now(), 1024).unwrap_err();
        assert!(matches!(error, MsError::Timeout(_)));
        assert!(!directory.path().join("marker").exists());
    }

    #[test]
    fn inherited_pipes_share_the_process_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & exit 0"]);
        let start = Instant::now();
        let error =
            output_until(&mut command, start + Duration::from_millis(80), 1024).unwrap_err();
        assert!(matches!(error, MsError::Timeout(_)), "{error}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
