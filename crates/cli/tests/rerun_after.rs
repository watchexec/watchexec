#![cfg(unix)]

use std::{path::Path, time::Duration};

use tokio::{
	process::{Child, Command},
	time::{sleep, timeout},
};

/// Start watchexec on an empty directory, with a command which can append to `log`.
fn watchexec(dir: &Path, options: &[&str], command: &str) -> Child {
	let watched = dir.join("watched");
	std::fs::create_dir(&watched).unwrap();
	Command::new(env!("CARGO_BIN_EXE_watchexec"))
		.current_dir(dir)
		.arg("--quiet")
		.arg("--watch")
		.arg(watched)
		.args(options)
		.args(["-n", "--", "sh", "-c", command])
		.kill_on_drop(true)
		.spawn()
		.unwrap()
}

fn log(dir: &Path) -> Vec<String> {
	std::fs::read_to_string(dir.join("log"))
		.unwrap_or_default()
		.lines()
		.map(Into::into)
		.collect()
}

async fn wait_for_lines(dir: &Path, count: usize) -> Vec<String> {
	timeout(Duration::from_secs(20), async {
		loop {
			let lines = log(dir);
			if lines.len() >= count {
				return lines;
			}
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("expected {count} lines, got {:?}", log(dir)))
}

#[tokio::test]
async fn reruns_without_changes_even_when_filtering() {
	let dir = tempfile::tempdir().unwrap();
	let _child = watchexec(
		dir.path(),
		&["--rerun-after=100ms", "--exts=rs"],
		"echo run >> log",
	);
	wait_for_lines(dir.path(), 4).await;
}

#[tokio::test]
async fn never_interrupts_a_running_command() {
	let dir = tempfile::tempdir().unwrap();
	let _child = watchexec(
		dir.path(),
		&["--rerun-after=50ms", "--restart"],
		"echo start >> log; sleep 0.5; echo end >> log",
	);
	let lines = wait_for_lines(dir.path(), 6).await;
	assert_eq!(lines[..6], ["start", "end", "start", "end", "start", "end"]);
}

#[tokio::test]
async fn waits_for_the_first_run_when_postponed() {
	let dir = tempfile::tempdir().unwrap();
	let _child = watchexec(
		dir.path(),
		&["--rerun-after=50ms", "--postpone"],
		"echo run >> log",
	);
	sleep(Duration::from_secs(1)).await;
	assert_eq!(log(dir.path()), Vec::<String>::new());

	// Keep writing, in case the watcher wasn't ready.
	timeout(Duration::from_secs(20), async {
		while log(dir.path()).is_empty() {
			std::fs::write(dir.path().join("watched/file"), "change").unwrap();
			sleep(Duration::from_millis(200)).await;
		}
	})
	.await
	.unwrap();
	wait_for_lines(dir.path(), 3).await;
}

#[tokio::test]
async fn a_run_starts_the_time_over() {
	let dir = tempfile::tempdir().unwrap();
	let _child = watchexec(dir.path(), &["--rerun-after=4s"], "echo run >> log");
	wait_for_lines(dir.path(), 1).await;
	sleep(Duration::from_secs(2)).await;
	std::fs::write(dir.path().join("watched/file"), "change").unwrap();
	wait_for_lines(dir.path(), 2).await;
	// One write can cause several runs.
	sleep(Duration::from_secs(1)).await;
	let changed = log(dir.path()).len();

	// The first run's timer would have elapsed by the end of this.
	sleep(Duration::from_secs(2)).await;
	assert_eq!(log(dir.path()).len(), changed);
	wait_for_lines(dir.path(), changed + 1).await;
}
