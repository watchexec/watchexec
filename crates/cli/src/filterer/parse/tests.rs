use std::path::Path;

use watchexec_events::{Event, FileType, Source, Tag};

use super::FilterProgram;

fn event() -> Event {
	Event {
		tags: vec![
			Tag::Path {
				path: "/watched/file.txt".into(),
				file_type: Some(FileType::File),
			},
			Tag::Source(Source::Filesystem),
			Tag::Process(1234),
		],
		metadata: Default::default(),
	}
}

fn run(prog: &str) -> miette::Result<bool> {
	FilterProgram::new_jaq_from_arg(0, prog.into())?.run(&event())
}

#[track_caller]
fn passes(prog: &str) {
	match run(prog) {
		Ok(true) => {}
		other => panic!("expected {prog:?} to pass, got {other:?}"),
	}
}

#[track_caller]
fn fails(prog: &str) {
	match run(prog) {
		Err(_) => {}
		other => panic!("expected {prog:?} to fail, got {other:?}"),
	}
}

/// Quote a path as a jq string literal.
fn quote(path: &Path) -> String {
	serde_json::to_string(path).unwrap()
}

#[test]
fn verdict_is_the_first_boolean_output() {
	passes("true");
	assert!(!run("false").unwrap());
	passes("true, false");
	assert!(!run("false, true").unwrap());
}

#[test]
fn non_boolean_or_missing_output_is_an_error() {
	fails("1");
	fails("\"true\"");
	fails("null");
	fails("empty");
	fails("error(\"nope\")");
}

#[test]
fn invalid_programs_are_rejected() {
	assert!(FilterProgram::new_jaq_from_arg(0, "(".into()).is_err());
	assert!(FilterProgram::new_jaq_from_arg(0, "not_a_filter".into()).is_err());
}

#[test]
fn event_is_the_input() {
	passes(r#".tags[0] == {"kind": "path", "absolute": "/watched/file.txt", "filetype": "file"}"#);
	passes(r#".tags[1] == {"kind": "source", "source": "filesystem"}"#);
	passes(r#".tags[2] == {"kind": "process", "pid": 1234}"#);
	passes(r#".tags | map(.kind) == ["path", "source", "process"]"#);
	passes(".tags[2].pid + 1 == 1235");
}

#[test]
fn standard_library_is_available() {
	passes("[1, 2, 3] | map(. * 2) | add == 12");
	passes(r#""a,b" | split(",") == ["a", "b"]"#);
	passes(r#"{"a": 1} | tojson == "{\"a\":1}""#);
	passes(r#""[1]" | fromjson == [1]"#);
	passes(r#"any(.tags[]; .kind == "source")"#);
	passes(r#".tags[0].absolute | test("file\\.txt$")"#);
	passes("[inputs] == []");
}

#[test]
fn file_size() {
	let dir = tempfile::tempdir().unwrap();
	let file = dir.path().join("five");
	std::fs::write(&file, "12345").unwrap();

	passes(&format!("{} | file_size == 5", quote(&file)));
	passes(&format!(
		"{} | file_size == null",
		quote(&dir.path().join("missing"))
	));
	fails("1 | file_size");
}

#[test]
fn file_read() {
	let dir = tempfile::tempdir().unwrap();
	let file = dir.path().join("hello");
	std::fs::write(&file, "hello world").unwrap();
	let file = quote(&file);

	passes(&format!(r#"{file} | file_read(5) == "hello""#));
	passes(&format!(r#"{file} | file_read(100) == "hello world""#));
	passes(&format!(r#"{file} | file_read(0) == """#));
	passes(&format!(
		"{} | file_read(5) == null",
		quote(&dir.path().join("missing"))
	));
	fails(&format!("{file} | file_read(-1)"));
	fails(&format!(r#"{file} | file_read("5")"#));
	fails("1 | file_read(5)");
}

#[test]
fn file_meta() {
	let dir = tempfile::tempdir().unwrap();
	let file = dir.path().join("five");
	std::fs::write(&file, "12345").unwrap();
	let file = quote(&file);

	passes(&format!(
		r#"{file} | file_meta | .type == "file" and .size == 5 and .file and (.dir | not) and (.symlink | not) and (.readonly | not)"#
	));
	passes(&format!(
		"{file} | file_meta | .modified > 0 and (.accessed | type) == \"number\""
	));
	passes(&format!(
		r#"{} | file_meta | .type == "dir" and .dir"#,
		quote(dir.path())
	));
	passes(&format!(
		"{} | file_meta == null",
		quote(&dir.path().join("missing"))
	));
	fails("1 | file_meta");

	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let script = dir.path().join("script");
		std::fs::write(&script, "").unwrap();
		std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
		let script = quote(&script);
		passes(&format!(
			r#"{script} | file_meta | .mode == "100750" and .mode_byte == 33256 and .executable"#
		));
		passes(&format!("{file} | file_meta | .executable | not"));
	}
}

#[test]
fn hashes() {
	let dir = tempfile::tempdir().unwrap();
	let file = dir.path().join("abc");
	std::fs::write(&file, "abc").unwrap();
	let expected = blake3::hash(b"abc").to_hex().to_string();

	passes(&format!(r#""abc" | hash == "{expected}""#));
	passes(&format!(r#"{} | file_hash == "{expected}""#, quote(&file)));
	passes(&format!(
		"{} | file_hash == null",
		quote(&dir.path().join("missing"))
	));
	fails("1 | hash");
	fails("1 | file_hash");
}

#[test]
fn kv_store() {
	// the store is global, so all of its checks are in this one test
	passes(r#""value" | kv_store("key") == "value""#);
	passes(r#"kv_fetch("key") == "value""#);
	passes(r#"kv_fetch("absent") == null"#);

	let complex = r#"{"a": [1, -2, 2.5, 100000000000000000000, "x", null, true, {"b": {}}]}"#;
	passes(&format!(
		r#"{complex} | kv_store("complex") | kv_fetch("complex") == {complex}"#
	));

	// keys of different types are distinct
	passes(r#""number" | kv_store(1) | kv_fetch(1) == "number""#);
	passes(r#"kv_fetch("1") == null"#);

	passes(r#""kept" | kv_store("key") | kv_fetch("key") == "kept""#);
	passes(r#""input" | kv_clear == "input""#);
	passes(r#"kv_fetch("key") == null and kv_fetch(1) == null"#);
}

#[test]
fn printing_passes_the_value_through() {
	passes("[1] | printout == [1]");
	passes("[1] | printerr == [1]");
	passes("[1] | printout | .[] == 1");
}

#[test]
fn log_passes_the_value_through() {
	passes(r#"[1] | log("debug") | .[] == 1"#);
	for level in ["trace", "debug", "info", "warn", "error", "INFO"] {
		passes(&format!(r#"{{"a": 1}} | log("{level}") == {{"a": 1}}"#));
	}
	fails(r#"log("loud")"#);
	fails("log(1)");
}

#[test]
fn updates_go_through_printing_and_logging() {
	passes(r#"(1 | log("debug") |= . + 1) == 2"#);
	passes("(1 | printout |= . + 1) == 2");
	passes("(1 | printerr |= . + 1) == 2");
	passes(r#"({"a": 1} | .a |= (log("info") | . + 1)) == {"a": 2}"#);
}

#[test]
fn type_errors_name_the_value() {
	for prog in [
		"[1] | file_size",
		"[1] | file_meta",
		"[1] | file_read(1)",
		"[1] | hash",
		"[1] | file_hash",
	] {
		let err = run(prog).expect_err(prog);
		assert!(
			format!("{err:?}").contains("but got [1]"),
			"{prog}: {err:?}"
		);
	}
}
