use std::{
	fs,
	process::{Command, Stdio},
};

#[test]
fn invalid_watch_list_stops_startup() {
	let dir = tempfile::tempdir().unwrap();
	let list = dir.path().join("paths");
	fs::write(&list, b".\n\xff\n.\n").unwrap();

	let bin = env!("CARGO_BIN_EXE_watchexec");
	for (source, stdin) in [
		("paths", Stdio::null()),
		("-", Stdio::from(fs::File::open(&list).unwrap())),
	] {
		let output = Command::new(bin)
			.current_dir(dir.path())
			.args([
				"-1",
				"--watch-file",
				source,
				"--shell=none",
				"--",
				bin,
				"--version",
			])
			.stdin(stdin)
			.output()
			.unwrap();

		assert!(
			!output.status.success(),
			"accepted invalid input from {source}"
		);
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert!(stderr.contains("failed to read --watch-file"), "{stderr}");
	}
}
