#![cfg(unix)]

use std::{process::Stdio, time::Duration};

use miette::{miette, IntoDiagnostic, Result};
use tokio::{
	io::{AsyncBufReadExt, BufReader},
	process::Command,
	time::timeout,
};

/// Watchexec must exit on a stop signal when program filters are in use.
///
/// The program filter worker outlives the main loop, so the async runtime must not wait on it as
/// it shuts down.
#[tokio::test]
async fn exits_on_sigterm_with_filter_prog() -> Result<()> {
	let dir = tempfile::tempdir().into_diagnostic()?;
	let mut child = Command::new(env!("CARGO_BIN_EXE_watchexec"))
		.args(["--filter-prog", "true", "--", "sleep", "1000"])
		.current_dir(dir.path())
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.into_diagnostic()?;

	let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
	timeout(Duration::from_secs(30), async {
		while let Some(line) = stderr.next_line().await.into_diagnostic()? {
			if line.contains("[Running") {
				return Ok(());
			}
		}
		Err(miette!(
			"watchexec stderr closed before the command started"
		))
	})
	.await
	.map_err(|_| miette!("watchexec did not start the command within 30s"))??;

	let pid = child.id().unwrap();
	// SAFETY: kill(2) has no memory-safety preconditions.
	assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);

	let status = timeout(Duration::from_secs(10), child.wait())
		.await
		.map_err(|_| miette!("watchexec did not exit within 10s of SIGTERM"))?
		.into_diagnostic()?;
	assert!(status.code().is_some(), "exited abnormally: {status:?}");
	Ok(())
}
