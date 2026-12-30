#![cfg(unix)]

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use tokio::time::{sleep, timeout, Instant};
use watchexec_signals::Signal;
use watchexec_supervisor::{
	command::{Command, Program, Shell, SpawnOptions},
	job::{start_job, Job},
};

const GRACE: Duration = Duration::from_secs(5);

/// A directory for the scripts to write in, which is removed at the end.
struct Dir(PathBuf);

impl Dir {
	fn new(name: &str) -> Self {
		let path = std::env::temp_dir().join(format!("wx-stopping-{name}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&path);
		std::fs::create_dir(&path).unwrap();
		Self(path)
	}

	fn log(&self) -> String {
		std::fs::read_to_string(self.0.join("log")).unwrap_or_default()
	}

	async fn wait_for(&self, text: &str) {
		timeout(Duration::from_secs(10), async {
			while !self.log().contains(text) {
				sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("no {text:?} in {:?}", self.log()));
	}
}

impl Drop for Dir {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

fn job(dir: &Path, script: &str) -> Job {
	let (job, _task) = start_job(Arc::new(Command {
		program: Program::Shell {
			shell: Shell::new("sh"),
			command: format!("cd '{}'; {script}", dir.display()),
			args: Vec::new(),
		},
		options: SpawnOptions {
			grouped: true,
			..Default::default()
		},
	}));
	job
}

/// The shell in front dies of the signal at once, but its child takes a moment to stop.
///
/// Every script here ends by itself after a while, to leave nothing behind if a test fails.
const SLOW_CHILD: &str = "sh -c 'trap \"sleep 0.5; echo stopped >> log; exit\" TERM; \
	echo started >> log; for i in $(seq 200); do sleep 0.05; done'; true";

#[tokio::test]
async fn graceful_stop_waits_for_the_whole_group() {
	let dir = Dir::new("stop");
	let job = job(&dir.0, SLOW_CHILD);
	job.start().await;
	dir.wait_for("started").await;

	job.stop_with_signal(Signal::Terminate, GRACE).await;
	assert_eq!(dir.log(), "started\nstopped\n");
}

#[tokio::test]
async fn graceful_restart_waits_for_the_whole_group() {
	let dir = Dir::new("restart");
	let job = job(&dir.0, SLOW_CHILD);
	job.start().await;
	dir.wait_for("started").await;

	job.restart_with_signal(Signal::Terminate, GRACE).await;
	dir.wait_for("started\nstopped\nstarted\n").await;

	job.try_restart_with_signal(Signal::Terminate, GRACE).await;
	dir.wait_for("started\nstopped\nstarted\nstopped\nstarted\n")
		.await;
	job.stop().await;
}

#[tokio::test]
async fn graceful_stop_kills_the_rest_of_the_group_after_the_grace_period() {
	let dir = Dir::new("grace");
	let job = job(
		&dir.0,
		"sh -c 'trap \"\" TERM; echo started >> log; for i in $(seq 200); do sleep 0.05; echo alive >> log; done'; true",
	);
	job.start().await;
	dir.wait_for("alive").await;

	let start = Instant::now();
	job.stop_with_signal(Signal::Terminate, Duration::from_millis(500))
		.await;
	assert!(start.elapsed() >= Duration::from_millis(500));
	assert!(start.elapsed() < Duration::from_secs(4));

	sleep(Duration::from_millis(200)).await;
	let log = dir.log();
	sleep(Duration::from_millis(300)).await;
	assert_eq!(dir.log(), log, "something in the group is still running");
}

#[tokio::test]
async fn a_command_that_ends_does_not_wait_for_what_it_left_running() {
	let dir = Dir::new("background");
	let job = job(&dir.0, "sleep 3 & echo started >> log");
	let start = Instant::now();
	job.start().await;
	job.to_wait().await;
	assert!(start.elapsed() < Duration::from_secs(2));
	job.stop().await;
}

#[tokio::test]
async fn a_restart_beyond_the_grace_period_only_restarts_once() {
	let dir = Dir::new("once");
	let job = job(
		&dir.0,
		"if [ -e again ]; then echo second >> log; else touch again; trap '' TERM; \
		echo first >> log; for i in $(seq 200); do sleep 0.05; done; fi",
	);
	job.start().await;
	dir.wait_for("first").await;

	job.try_restart_with_signal(Signal::Terminate, Duration::from_millis(200))
		.await;
	dir.wait_for("second").await;
	sleep(Duration::from_millis(500)).await;
	assert_eq!(dir.log(), "first\nsecond\n");
}
