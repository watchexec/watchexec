//! Waiting for a whole process group, not only for the process that we started.

use std::time::Duration;

use nix::{sys::signal::killpg, unistd::Pid};
use tokio::time::sleep;

const FIRST_INTERVAL: Duration = Duration::from_millis(5);
const LAST_INTERVAL: Duration = Duration::from_millis(50);

/// Wait until nothing in the process group is running.
///
/// Processes in the group which aren't our own children can't be waited on, so this has to poll.
pub async fn wait_until_empty(group: u32) {
	let Ok(group) = i32::try_from(group).map(Pid::from_raw) else {
		return;
	};
	let mut interval = FIRST_INTERVAL;
	while is_running(group) {
		sleep(interval).await;
		interval = LAST_INTERVAL.min(interval * 2);
	}
}

fn is_running(group: Pid) -> bool {
	// This also fails if we may not signal anything in the group. There's no point in waiting then,
	// as we couldn't have stopped it, and can't kill it later.
	killpg(group, None).is_ok() && !has_only_zombies(group)
}

/// Whether all that's left of the group has exited, but wasn't reaped by its parent.
///
/// That's up to the init process here, and in containers it may never do that.
#[cfg(target_os = "linux")]
fn has_only_zombies(group: Pid) -> bool {
	let Ok(processes) = std::fs::read_dir("/proc") else {
		return false;
	};

	let mut zombies = false;
	for process in processes.flatten() {
		if !process.file_name().as_encoded_bytes()[0].is_ascii_digit() {
			continue;
		}
		let Ok(stat) = std::fs::read(process.path().join("stat")) else {
			continue;
		};
		match state_in_group(&stat, group) {
			None => {}
			Some(b'Z' | b'X') => zombies = true,
			Some(_) => return false,
		}
	}

	// If there's nothing at all, /proc might not show everything.
	zombies
}

#[cfg(not(target_os = "linux"))]
const fn has_only_zombies(_group: Pid) -> bool {
	false
}

/// Read the state of a process from its `/proc/PID/stat`, if it's in the group.
#[cfg(target_os = "linux")]
fn state_in_group(stat: &[u8], group: Pid) -> Option<u8> {
	// PID (NAME) STATE PARENT GROUP ..., where the name can have spaces and parentheses.
	let name_end = stat.iter().rposition(|byte| *byte == b')')?;
	let mut fields = std::str::from_utf8(&stat[name_end + 1..])
		.ok()?
		.split_ascii_whitespace();
	let state = fields.next()?.bytes().next()?;
	let process_group: i32 = fields.nth(1)?.parse().ok()?;
	(process_group == group.as_raw()).then_some(state)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use super::*;

	#[test]
	fn reads_the_state_of_processes_in_the_group() {
		let group = Pid::from_raw(12);
		let state = |stat: &str| state_in_group(stat.as_bytes(), group);
		assert_eq!(state("34 (sh) S 1 12 12 0 -1"), Some(b'S'));
		assert_eq!(state("34 (a) R 1 2) Z 1 12 12 0 -1"), Some(b'Z'));
		assert_eq!(state("12 (sh) S 1 34 12 0 -1"), None);
		assert_eq!(state("12 (sh"), None);
	}

	#[test]
	fn a_group_of_zombies_is_not_running() {
		use std::os::unix::process::CommandExt;

		let mut child = std::process::Command::new("true")
			.process_group(0)
			.spawn()
			.expect("spawn true");
		let group = Pid::from_raw(i32::try_from(child.id()).expect("PID is valid"));
		// It stays a zombie until we wait on it.
		for _ in 0..500 {
			if !is_running(group) {
				break;
			}
			std::thread::sleep(Duration::from_millis(10));
		}
		assert!(killpg(group, None).is_ok());
		assert!(!is_running(group));
		child.wait().expect("reap true");
		assert!(killpg(group, None).is_err());
	}
}
