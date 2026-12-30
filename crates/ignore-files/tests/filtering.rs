mod helpers;

use std::path::Path;

use helpers::ignore_tests::*;
use ignore_files::{IgnoreFilter, Match};
use project_origins::ProjectType;

fn path_is_ignored(filter: &IgnoreFilter, path: &Path, is_dir: bool) -> bool {
	matches!(
		filter.match_path_or_ancestors(path, is_dir),
		Match::Ignore(_)
	)
}

#[tokio::test]
async fn globals() {
	let filter = filt(
		"tree",
		&[
			file("global/first").applies_globally(),
			file("global/second").applies_globally(),
		],
	)
	.await;

	// Both ignores should be loaded as global
	filter.agnostic_fail("/apples");
	filter.agnostic_fail("/oranges");

	// Sanity check
	filter.agnostic_pass("/kiwi");
}

#[tokio::test]
async fn tree() {
	let filter = filt("tree", &[file("tree/base"), file("tree/branch/inner")]).await;

	// "oranges" is not ignored at any level
	filter.agnostic_pass("tree/oranges");
	filter.agnostic_pass("tree/branch/oranges");
	filter.agnostic_pass("tree/branch/inner/oranges");
	filter.agnostic_pass("tree/other/oranges");

	// "apples" should only be ignored at the root
	filter.agnostic_fail("tree/apples");
	filter.agnostic_pass("tree/branch/apples");
	filter.agnostic_pass("tree/branch/inner/apples");
	filter.agnostic_pass("tree/other/apples");

	// "carrots" should be ignored at any level
	filter.agnostic_fail("tree/carrots");
	filter.agnostic_fail("tree/branch/carrots");
	filter.agnostic_fail("tree/branch/inner/carrots");
	filter.agnostic_fail("tree/other/carrots");

	// "pineapples/grapes" should only be ignored at the root
	filter.agnostic_fail("tree/pineapples/grapes");
	filter.agnostic_pass("tree/branch/pineapples/grapes");
	filter.agnostic_pass("tree/branch/inner/pineapples/grapes");
	filter.agnostic_pass("tree/other/pineapples/grapes");

	// "cauliflowers" should only be ignored at the root of "branch/"
	filter.agnostic_pass("tree/cauliflowers");
	filter.agnostic_fail("tree/branch/cauliflowers");
	filter.agnostic_pass("tree/branch/inner/cauliflowers");
	filter.agnostic_pass("tree/other/cauliflowers");

	// "artichokes" should be ignored anywhere inside of "branch/"
	filter.agnostic_pass("tree/artichokes");
	filter.agnostic_fail("tree/branch/artichokes");
	filter.agnostic_fail("tree/branch/inner/artichokes");
	filter.agnostic_pass("tree/other/artichokes");

	// "bananas/pears" should only be ignored at the root of "branch/"
	filter.agnostic_pass("tree/bananas/pears");
	filter.agnostic_fail("tree/branch/bananas/pears");
	filter.agnostic_pass("tree/branch/inner/bananas/pears");
	filter.agnostic_pass("tree/other/bananas/pears");
}

#[tokio::test]
async fn nested_negation_does_not_reopen_ignored_parent() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let branch = origin.join("branch");
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter
		.add_globs(&["branch/parent/"], Some(&origin))
		.unwrap();
	filter.add_globs(&["!parent/child"], Some(&branch)).unwrap();

	let parent = branch.join("parent");
	let child = parent.join("child");
	assert!(!filter.check_dir(&parent));
	assert!(path_is_ignored(&filter, &child, false));
	assert!(!filter.check_dir(&child));
}

#[tokio::test]
async fn nested_negation_works_when_parent_is_explicitly_unignored() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let branch = origin.join("branch");
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter
		.add_globs(&["branch/parent/"], Some(&origin))
		.unwrap();
	filter
		.add_globs(&["!parent/", "parent/*", "!parent/child"], Some(&branch))
		.unwrap();

	let parent = branch.join("parent");
	let child = parent.join("child");
	let sibling = parent.join("sibling");
	assert!(filter.check_dir(&parent));
	assert!(!path_is_ignored(&filter, &child, false));
	assert!(filter.check_dir(&child));
	assert!(path_is_ignored(&filter, &sibling, false));
	assert!(!filter.check_dir(&sibling));
}

#[tokio::test]
async fn scoped_ignores_respect_path_component_boundaries() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let scoped = origin.join("tests");
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter
		.add_globs(&["item", "!allowed"], Some(&origin))
		.unwrap();
	filter
		.add_globs(&["!item", "allowed"], Some(&scoped))
		.unwrap();

	assert!(!path_is_ignored(&filter, &scoped.join("item"), false));
	assert!(path_is_ignored(&filter, &scoped.join("allowed"), false));
	assert!(path_is_ignored(
		&filter,
		&origin.join("tests2").join("item"),
		false
	));
	assert!(!path_is_ignored(
		&filter,
		&origin.join("tests2").join("allowed"),
		false
	));
}

#[tokio::test]
async fn out_of_origin_paths_do_not_match_external_ancestors() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter.add_globs(&["rust"], None).unwrap();

	let external = origin
		.parent()
		.unwrap()
		.join("rust")
		.join("watched")
		.join("child");
	let internal = origin.join("rust").join("child");
	assert!(!path_is_ignored(&filter, &external, false));
	assert!(filter.check_dir(&external));
	assert!(path_is_ignored(&filter, &internal, false));
	assert!(!filter.check_dir(&internal));
}

#[tokio::test]
async fn allowlist_globs() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let scoped = origin.join("scoped");
	let nested = scoped.join("nested");
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter
		.add_globs(&["*", "!scoped/", "!scoped/*"], Some(&origin))
		.unwrap();
	filter
		.add_globs(&["*", "!nested/", "!nested/*"], Some(&scoped))
		.unwrap();

	assert!(filter.check_dir(&origin));
	assert!(path_is_ignored(&filter, &scoped, false));
	assert!(filter.check_dir(&scoped));

	assert!(path_is_ignored(&filter, &origin.join("not-allowed"), false));
	assert!(!filter.check_dir(&origin.join("not-allowed")));
	assert!(path_is_ignored(&filter, &scoped.join("not-allowed"), false));
	assert!(!filter.check_dir(&scoped.join("not-allowed")));

	assert!(!path_is_ignored(&filter, &nested.join("allowed"), false));
	assert!(filter.check_dir(&nested.join("allowed")));
}

#[tokio::test]
async fn allowlist_with_global_glob() {
	let origin = std::fs::canonicalize("tests/tree").unwrap();
	let scoped = origin.join("scoped");
	let mut filter = IgnoreFilter::new(&origin, &[]).await.unwrap();
	filter.add_globs(&["*"], None).unwrap();
	filter
		.add_globs(&["!scoped/", "!scoped/*"], Some(&origin))
		.unwrap();

	assert!(filter.check_dir(&origin));
	assert!(path_is_ignored(&filter, &scoped, false));
	assert!(filter.check_dir(&scoped));

	assert!(path_is_ignored(&filter, &origin.join("not-allowed"), false));
	assert!(!filter.check_dir(&origin.join("not-allowed")));

	assert!(!path_is_ignored(
		&filter,
		&scoped.join("not-allowed"),
		false
	));
	assert!(filter.check_dir(&scoped.join("not-allowed")));
}

#[tokio::test]
async fn rules_are_read_like_git_reads_them() {
	let dir = TempDir::new("like-git");
	let root = &dir.0;
	// Starts with a byte order mark. Git never matches anything with the unclosed bracket or the
	// backslash at the end, but still uses the other rules, also after the one that isn't UTF-8.
	std::fs::write(
		root.join(".gitignore"),
		b"\xef\xbb\xbffirst\nunclosed[\nbackslash\\\n{\n*.{js,css}\n[\\]a]x\n\xe9\nlast\n",
	)
	.unwrap();

	let (files, errors) = ignore_files::from_origin(root.as_path()).await;
	assert!(errors.is_empty(), "{errors:?}");
	let filter = filt(root.to_str().unwrap(), &files).await;
	assert_eq!(filter.num_ignores(), (8, 0));
	for (name, passes) in [
		("first", false),
		("unclosed[", true),
		("backslash", true),
		("backslash\\", true),
		("{", false),
		("a.js", true),
		("a.{js,css}", false),
		("]x", false),
		("ax", false),
		("last", false),
	] {
		// A backslash is a separator on Windows.
		if !(cfg!(windows) && name.contains('\\')) {
			assert_eq!(
				!path_is_ignored(&filter, &root.join(name), false),
				passes,
				"{name}"
			);
		}
	}
}

#[tokio::test]
async fn match_path_with_a_scope_next_to_it() {
	let dir = TempDir::new("beside");
	let root = &dir.0;
	let mut filter = filt(root.to_str().unwrap(), &[]).await;
	filter.add_globs(&["*"], Some(&root.join("a"))).unwrap();
	assert!(filter.match_path(&root.join("a/b"), false).is_ignore());
	assert!(filter.match_path(&root.join("ab"), false).is_none());
}

#[tokio::test]
async fn nothing_can_be_added_once_finished() {
	let mut filter = filt("tree", &[file("tree/base")]).await;
	let before = filter.num_ignores();
	filter.finish();
	filter.add_globs(&["*"], None).unwrap();
	filter.add_file(&file("tree/branch/inner")).await.unwrap();
	assert_eq!(filter.num_ignores(), before);
}

struct TempDir(std::path::PathBuf);

impl TempDir {
	fn new(name: &str) -> Self {
		let nanos = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap()
			.as_nanos();
		let dir = std::env::temp_dir().join(format!(
			"ignore-files-{name}-{}-{nanos}",
			std::process::id()
		));
		std::fs::create_dir_all(&dir).unwrap();
		Self(std::fs::canonicalize(dir).unwrap())
	}
}

impl Drop for TempDir {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

#[tokio::test]
async fn earlier_files_override_later_ones() {
	let dir = TempDir::new("order");
	let root = &dir.0;
	let first = root.join("first");
	let second = root.join("second");

	// A 2 MiB comment makes one read finish last, so completion order would show up here.
	let padding = format!("#{}\n", "a".repeat(2 * 1024 * 1024));

	let root_str = root.to_str().unwrap();
	let keep = root.join("keep.log");
	let other = root.join("other.log");
	let files = [
		file(first.to_str().unwrap()),
		file(second.to_str().unwrap()),
	];

	for (first_padding, second_padding) in [(padding.as_str(), ""), ("", padding.as_str())] {
		std::fs::write(&first, format!("{first_padding}!keep.log\n")).unwrap();
		std::fs::write(&second, format!("{second_padding}*.log\n")).unwrap();

		for _ in 0..10 {
			let filter = filt(root_str, &files).await;
			filter.file_does_pass(keep.to_str().unwrap());
			filter.file_doesnt_pass(other.to_str().unwrap());
		}
	}
}

#[tokio::test]
async fn discovery_order_decides_precedence() {
	let dir = TempDir::new("discovery");
	let root = &dir.0;
	std::fs::create_dir_all(root.join(".git/info")).unwrap();
	std::fs::write(root.join(".git/info/exclude"), "*.log\n*.tmp\n").unwrap();
	std::fs::write(root.join(".gitignore"), "!keep.log\n*.tmp\n").unwrap();
	std::fs::write(root.join(".ignore"), "!keep.tmp\n").unwrap();

	let (files, errors) = ignore_files::from_origin(root.as_path()).await;
	assert!(errors.is_empty(), "{errors:?}");

	// .ignore > .gitignore > .git/info/exclude at the same directory scope.
	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_does_pass(root.join("keep.log").to_str().unwrap());
	filter.file_doesnt_pass(root.join("other.log").to_str().unwrap());
	filter.file_does_pass(root.join("keep.tmp").to_str().unwrap());
	filter.file_doesnt_pass(root.join("other.tmp").to_str().unwrap());
}

#[tokio::test]
async fn discovery_enters_directories_that_a_nearer_file_unignores() {
	let dir = TempDir::new("discovery-unignored");
	let root = &dir.0;
	std::fs::create_dir_all(root.join("sub/build")).unwrap();
	std::fs::write(root.join(".gitignore"), "build\n").unwrap();
	std::fs::write(root.join("sub/.gitignore"), "!build\n").unwrap();
	std::fs::write(root.join("sub/build/.gitignore"), "*.log\n").unwrap();

	let (files, errors) = ignore_files::from_origin(root.as_path()).await;
	assert!(errors.is_empty(), "{errors:?}");

	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_does_pass(root.join("sub/build/file").to_str().unwrap());
	filter.file_doesnt_pass(root.join("sub/build/file.log").to_str().unwrap());
}

#[tokio::test]
async fn discovery_does_not_enter_ignored_directories() {
	let dir = TempDir::new("discovery-ignored");
	let root = &dir.0;
	std::fs::create_dir_all(root.join("sub/build/below")).unwrap();
	std::fs::write(root.join("sub/.gitignore"), "build\n").unwrap();
	std::fs::write(root.join("sub/build/.gitignore"), "!*\n").unwrap();
	std::fs::write(root.join("sub/build/below/.gitignore"), "!*\n").unwrap();

	let (files, errors) = ignore_files::from_origin(root.as_path()).await;
	assert!(errors.is_empty(), "{errors:?}");
	let files: Vec<_> = files.into_iter().map(|file| file.path).collect();
	assert_eq!(files, [root.join("sub/.gitignore")]);
}

#[tokio::test]
async fn discovery_enters_directories_by_the_same_precedence() {
	let dir = TempDir::new("discovery-precedence");
	let root = &dir.0;
	let explicit = root.join("explicit.ignore");
	std::fs::write(&explicit, "!by-explicit\n").unwrap();
	std::fs::write(root.join(".ignore"), "!by-ignore\nby-explicit\n").unwrap();
	std::fs::write(root.join(".gitignore"), "by-ignore\nby-explicit\n").unwrap();
	for name in ["by-ignore", "by-explicit"] {
		std::fs::create_dir(root.join(name)).unwrap();
		std::fs::write(root.join(name).join(".gitignore"), "*.log\n").unwrap();
	}

	let args = ignore_files::IgnoreFilesFromOriginArgs::new(root, vec![], vec![explicit]).unwrap();
	let (files, errors) = ignore_files::from_origin(args).await;
	assert!(errors.is_empty(), "{errors:?}");

	let filter = filt(root.to_str().unwrap(), &files).await;
	for name in ["by-ignore", "by-explicit"] {
		let dir = root.join(name);
		filter.file_does_pass(dir.join("file").to_str().unwrap());
		filter.file_doesnt_pass(dir.join("file.log").to_str().unwrap());
	}
}

#[tokio::test]
async fn discovery_never_enters_vcs_directories() {
	let dir = TempDir::new("discovery-vcs");
	let root = &dir.0;
	let explicit = root.join("explicit.ignore");
	std::fs::create_dir_all(root.join(".git/below")).unwrap();
	std::fs::write(root.join(".git/below/.gitignore"), "a\n").unwrap();
	std::fs::write(&explicit, "!*\n").unwrap();
	std::fs::write(root.join(".gitignore"), "!*\n").unwrap();

	let args =
		ignore_files::IgnoreFilesFromOriginArgs::new(root, vec![], vec![explicit.clone()]).unwrap();
	let (files, errors) = ignore_files::from_origin(args).await;
	assert!(errors.is_empty(), "{errors:?}");
	let files: Vec<_> = files.into_iter().map(|file| file.path).collect();
	assert_eq!(files, [explicit, root.join(".gitignore")]);
}

#[tokio::test]
async fn explicit_ignore_files_follow_ripgrep_order() {
	let dir = TempDir::new("explicit-order");
	let root = &dir.0;
	let first = root.join("first.ignore");
	let second = root.join("second.ignore");
	std::fs::write(&first, "*.log\n").unwrap();
	std::fs::write(&second, "!keep.log\n").unwrap();

	let args = ignore_files::IgnoreFilesFromOriginArgs::new(
		root,
		vec![],
		vec![first.clone(), second.clone()],
	)
	.unwrap();
	let (files, errors) = ignore_files::from_origin(args).await;
	assert!(errors.is_empty(), "{errors:?}");
	assert_eq!(files[0].path, second);
	assert_eq!(files[1].path, first);

	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_does_pass(root.join("keep.log").to_str().unwrap());
	filter.file_doesnt_pass(root.join("other.log").to_str().unwrap());

	// Reversing the order reverses precedence: the last flag (first) wins.
	let args =
		ignore_files::IgnoreFilesFromOriginArgs::new(root, vec![], vec![second, first]).unwrap();
	let (files, errors) = ignore_files::from_origin(args).await;
	assert!(errors.is_empty(), "{errors:?}");

	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_doesnt_pass(root.join("keep.log").to_str().unwrap());
}

#[tokio::test]
async fn from_environment_prefers_app_ignore_over_git() {
	const NAME: &str = "from_environment_prefers_app_ignore_over_git";
	const ROOT: &str = "IGNORE_FILES_TEST_ROOT";

	// Discovery reads the process environment, which other tests share, so this test runs itself
	// again in a child process that has its own.
	let Some(root) = std::env::var_os(ROOT).map(std::path::PathBuf::from) else {
		let dir = TempDir::new("env-order");
		let xdg = dir.0.join("xdg");
		let empty_git_config = dir.0.join("empty.gitconfig");
		std::fs::create_dir_all(xdg.join("git")).unwrap();
		std::fs::create_dir_all(xdg.join("watchexec")).unwrap();
		std::fs::write(xdg.join("git/ignore"), "*.log\n").unwrap();
		std::fs::write(xdg.join("watchexec/ignore"), "!keep.log\n").unwrap();
		std::fs::write(&empty_git_config, "").unwrap();

		let output = std::process::Command::new(std::env::current_exe().unwrap())
			.args(["--exact", NAME])
			.env(ROOT, &dir.0)
			.env("XDG_CONFIG_HOME", &xdg)
			.env("GIT_CONFIG_GLOBAL", &empty_git_config)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.output()
			.unwrap();
		let stdout = String::from_utf8_lossy(&output.stdout);
		assert!(
			output.status.success() && stdout.contains("1 passed"),
			"{stdout}\n{}",
			String::from_utf8_lossy(&output.stderr)
		);
		return;
	};

	let git_ignore = root.join("xdg/git/ignore");
	let app_ignore = root.join("xdg/watchexec/ignore");

	let (files, errors) = ignore_files::from_environment(Some("watchexec")).await;

	assert!(errors.is_empty(), "{errors:?}");
	let app_pos = files.iter().position(|f| f.path == app_ignore);
	let git_pos = files.iter().position(|f| f.path == git_ignore);
	assert!(
		app_pos.is_some() && git_pos.is_some() && app_pos < git_pos,
		"expected app ignore before git ignore, got: {files:?}"
	);

	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_does_pass(root.join("keep.log").to_str().unwrap());
	filter.file_doesnt_pass(root.join("other.log").to_str().unwrap());
}

#[tokio::test]
async fn other_systems_are_read_in_their_own_syntax() {
	for (project_type, name, content, ignored, passing) in [
		(
			ProjectType::Mercurial,
			".hgignore",
			"^build/\n\\.o$\n^core\\.[0-9]+$\n",
			&["build/a", "sub/a.o", "x.o/below", "core.12"][..],
			&["sub/build/a", "a.old", "core.x"][..],
		),
		(
			ProjectType::Bazaar,
			".bzrignore",
			"!keep.o\n*.o\n./tags\n",
			&["sub/a.o", "tags"],
			&["sub/keep.o", "sub/tags"],
		),
		(
			ProjectType::Darcs,
			"_darcs/prefs/boring",
			"(^|/)CVS($|/)\n",
			&["CVS", "sub/CVS/a"],
			&["CVSx"],
		),
		(
			ProjectType::Fossil,
			".fossil-settings/ignore-glob",
			"*.o,src/*.c\n",
			&["sub/a.o", "src/sub/a.c"],
			&["a.c"],
		),
	] {
		let dir = TempDir::new("systems");
		let root = &dir.0;
		let path = root.join(name);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, content).unwrap();

		let (files, errors) = ignore_files::from_origin(root.as_path()).await;
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(files.len(), 1);
		assert_eq!(files[0].applies_to, Some(project_type));

		let filter = filt(root.to_str().unwrap(), &files).await;
		for path in ignored {
			assert!(
				path_is_ignored(&filter, &root.join(path), false),
				"{name}: {path}"
			);
		}
		for path in passing {
			assert!(
				!path_is_ignored(&filter, &root.join(path), false),
				"{name}: {path}"
			);
		}
	}
}

#[tokio::test]
async fn only_the_hgignore_in_the_root_of_a_repository_is_used() {
	let dir = TempDir::new("hgignore");
	let root = &dir.0;
	std::fs::create_dir_all(root.join("sub")).unwrap();
	std::fs::create_dir_all(root.join("repository/.hg")).unwrap();
	std::fs::create_dir_all(root.join("repository/sub")).unwrap();
	for folder in ["", "sub", "repository", "repository/sub"] {
		std::fs::write(root.join(folder).join(".hgignore"), "a$\n").unwrap();
	}

	let (files, errors) = ignore_files::from_origin(root.as_path()).await;
	assert!(errors.is_empty(), "{errors:?}");
	let files: Vec<_> = files.into_iter().map(|file| file.path).collect();
	assert_eq!(
		files,
		[root.join(".hgignore"), root.join("repository/.hgignore")]
	);
}

#[tokio::test]
async fn the_darcs_boringfile_is_used() {
	let dir = TempDir::new("boringfile");
	let root = &dir.0;
	let preferences = root.join("_darcs/prefs");
	std::fs::create_dir_all(&preferences).unwrap();
	std::fs::write(preferences.join("boring"), "\\.o$\n").unwrap();
	std::fs::write(root.join(".boring"), "(^|/)build($|/)\n").unwrap();
	std::fs::write(root.join("my boring"), "a\n").unwrap();

	let boring = preferences.join("boring");
	for (content, expected) in [
		("test make\nboringfile .boring\n", Some(".boring")),
		("boringfile my boring\r\n", Some("my boring")),
		("boringfile missing\n", None),
		("boringfile \n", None),
		("boringfiles .boring\n", None),
		("boringfile .boring\nboringfile my boring\n", None),
	] {
		std::fs::write(preferences.join("prefs"), content).unwrap();
		let (files, errors) = ignore_files::from_origin(root.as_path()).await;
		assert!(errors.is_empty(), "{errors:?}");
		let files: Vec<_> = files.into_iter().map(|file| file.path).collect();
		let expected: Vec<_> = std::iter::once(boring.clone())
			.chain(expected.map(|name| root.join(name)))
			.collect();
		assert_eq!(files, expected, "{content:?}");
	}

	std::fs::write(preferences.join("prefs"), "boringfile .boring\n").unwrap();
	let (files, _) = ignore_files::from_origin(root.as_path()).await;
	let filter = filt(root.to_str().unwrap(), &files).await;
	filter.file_doesnt_pass(root.join("sub/build/a").to_str().unwrap());
	filter.file_doesnt_pass(root.join("a.o").to_str().unwrap());
	filter.file_does_pass(root.join("builds").to_str().unwrap());
}
