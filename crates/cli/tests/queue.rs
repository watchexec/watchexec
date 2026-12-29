#![cfg(unix)]

use std::{collections::BTreeSet, fs, path::Path, time::Duration};

use tokio::{
	process::Command,
	time::{sleep, timeout},
};

async fn wait_for(log: &Path, text: &str, count: usize) -> String {
	timeout(Duration::from_secs(20), async {
		loop {
			let log = fs::read_to_string(log).unwrap_or_default();
			if log.matches(text).count() >= count {
				return log;
			}
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("expected {count} of {text:?}"))
}

#[tokio::test]
async fn a_queued_run_is_told_about_every_change_since_the_last() {
	let dir = tempfile::tempdir().unwrap();
	let watched = dir.path().join("watched");
	let log = dir.path().join("log");
	fs::create_dir(&watched).unwrap();
	let _child = Command::new(env!("CARGO_BIN_EXE_watchexec"))
		.current_dir(dir.path())
		.args(["--quiet", "--on-busy-update=queue", "--emit-events-to=file"])
		.args(["--watch", "watched", "-n", "--", "sh", "-c"])
		.arg("echo start >>log; cat $WATCHEXEC_EVENTS_FILE >>log; sleep 1; echo end >>log")
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	wait_for(&log, "start", 1).await;

	// While the first run is busy, and far enough apart to be separate actions.
	for name in ["one", "two", "three"] {
		fs::write(watched.join(name), "").unwrap();
		sleep(Duration::from_millis(150)).await;
	}

	let log = wait_for(&log, "end", 2).await;
	let queued = log.split("start\n").nth(2).expect("a second run");
	let told: BTreeSet<_> = queued
		.lines()
		.filter_map(|line| line.rsplit_once("/watched/"))
		.map(|(_, name)| name)
		.collect();
	assert_eq!(told, BTreeSet::from(["one", "two", "three"]));
}

#[tokio::test]
async fn changes_during_a_slow_restart_lead_to_one_run() {
	let dir = tempfile::tempdir().unwrap();
	let watched = dir.path().join("watched");
	let log = dir.path().join("log");
	fs::create_dir(&watched).unwrap();
	let _child = Command::new(env!("CARGO_BIN_EXE_watchexec"))
		.current_dir(dir.path())
		.args(["--restart", "--emit-events-to=file"])
		.args(["--watch", "watched", "-n", "--", "sh", "-c"])
		.arg(
			"trap 'sleep 1; exit' TERM; echo start >>log; cat $WATCHEXEC_EVENTS_FILE >>log; \
			for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do sleep 0.1; done; echo end >>log",
		)
		.stderr(fs::File::create(dir.path().join("stderr")).unwrap())
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	wait_for(&log, "start", 1).await;

	// While the first run is stopping, and far enough apart to be separate actions.
	for name in ["one", "two", "three"] {
		fs::write(watched.join(name), "").unwrap();
		sleep(Duration::from_millis(150)).await;
	}

	let log = wait_for(&log, "end", 1).await;
	let told: BTreeSet<_> = log
		.lines()
		.filter_map(|line| line.rsplit_once("/watched/"))
		.map(|(_, name)| name)
		.collect();
	assert_eq!(told, BTreeSet::from(["one", "two", "three"]));
	// Including runs that are stopped before they write anything.
	let stderr = fs::read_to_string(dir.path().join("stderr")).unwrap();
	assert_eq!(stderr.matches("[Running: ").count(), 2, "{stderr}");
}
