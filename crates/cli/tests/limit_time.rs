use std::time::{Duration, Instant};

use tokio::{process::Command, time::timeout};

#[tokio::test]
async fn limit_time_expires_without_events() {
	let dir = tempfile::tempdir().unwrap();
	let start = Instant::now();
	let output = timeout(
		Duration::from_secs(10),
		Command::new(env!("CARGO_BIN_EXE_watchexec"))
			.current_dir(dir.path())
			.args(["--postpone", "--only-emit-events", "--limit-time=100ms"])
			.kill_on_drop(true)
			.output(),
	)
	.await
	.expect("idle watcher did not exit")
	.unwrap();

	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(start.elapsed() >= Duration::from_millis(100));
	assert!(output.stdout.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn limit_time_stops_the_running_command() {
	let dir = tempfile::tempdir().unwrap();
	let output = timeout(
		Duration::from_secs(10),
		Command::new(env!("CARGO_BIN_EXE_watchexec"))
			.current_dir(dir.path())
			.args([
				"--limit-time=1s",
				"--stop-timeout=500ms",
				"-n",
				"--",
				"sh",
				"-c",
				"echo started; sleep 5; echo finished",
			])
			.kill_on_drop(true)
			.output(),
	)
	.await
	.expect("watcher did not stop its command")
	.unwrap();

	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(output.stdout, b"started\n");
}
