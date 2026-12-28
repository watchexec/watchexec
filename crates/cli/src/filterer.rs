use std::{
	ffi::OsString,
	path::{Path, PathBuf, MAIN_SEPARATOR},
	sync::{Arc, Once},
};

use ignore_files::VCS_DIR_NAMES;
use miette::{IntoDiagnostic, Result};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{info, trace, trace_span};
use watchexec::{error::RuntimeError, filter::Filterer};
use watchexec_events::{
	filekind::{FileEventKind, ModifyKind},
	Event, Priority, Tag,
};
use watchexec_filterer_globset::{GlobsetFilterer, LegacyMatch};

use crate::args::{filtering::FsEvent, Args};

pub mod parse;
mod proglib;
mod progs;

/// A custom filterer that combines the library's Globset filterer and a switch for --no-meta
#[derive(Debug)]
pub struct WatchexecFilterer {
	inner: GlobsetFilterer,
	fs_events: Vec<FsEvent>,
	progs: Option<progs::FilterProgs>,
	legacy_warning: Once,
}

impl Filterer for WatchexecFilterer {
	fn check_dir(&self, path: &Path) -> Result<bool, RuntimeError> {
		self.inner.check_dir(path)
	}

	// The filter programs can have side effects, so they only run in `check_event`.
	fn precheck_event(&self, event: &Event) -> bool {
		self.check_kind(event) && self.inner.precheck_event(event)
	}

	#[tracing::instrument(level = "trace", skip(self))]
	fn check_event(&self, event: &Event, priority: Priority) -> Result<bool, RuntimeError> {
		if !self.check_kind(event) {
			return Ok(false);
		}

		trace!("check against original event");
		if !self.inner.check_event(event, priority)? {
			return Ok(false);
		}

		if let Some(progs) = &self.progs {
			trace!("check against program filters");
			if !progs.check(event)? {
				return Ok(false);
			}
		}

		if let Some(legacy) = self.inner.legacy_match() {
			self.legacy_warning
				.call_once(|| eprintln!("{}", legacy_match_warning(legacy)));
		}

		Ok(true)
	}
}

fn legacy_match_warning(LegacyMatch { filter, path, .. }: &LegacyMatch) -> String {
	let path = path.display();
	let mut warning = format!(
		"Warning: the filter '{filter}' only matches '{path}' because of a bug, and will stop doing so in the next major version."
	);
	if let Some(rest) = filter.strip_prefix("*/") {
		warning.push_str(&format!(" Add -f '/{rest}' to keep matching it."));
	}
	warning
}

impl WatchexecFilterer {
	/// Whether `--fs-events` includes the kind of the event.
	fn check_kind(&self, event: &Event) -> bool {
		for tag in &event.tags {
			if let Tag::FileEventKind(fek) = tag {
				let normalised = match fek {
					FileEventKind::Access(_) => FsEvent::Access,
					FileEventKind::Modify(ModifyKind::Name(_)) => FsEvent::Rename,
					FileEventKind::Modify(ModifyKind::Metadata(_)) => FsEvent::Metadata,
					FileEventKind::Modify(_) => FsEvent::Modify,
					FileEventKind::Create(_) => FsEvent::Create,
					FileEventKind::Remove(_) => FsEvent::Remove,
					_ => continue,
				};

				trace!(allowed=?self.fs_events, this=?normalised, "check against fs event filter");
				if !self.fs_events.contains(&normalised) {
					return false;
				}
			}
		}

		true
	}

	/// Create a new filterer from the given arguments
	pub async fn new(args: &Args) -> Result<Arc<Self>> {
		let project_origin = args.filtering.project_origin.clone().unwrap();
		let workdir = args.command.workdir.clone().unwrap();

		let ignore_files = crate::dirs::ignores(args).await?;

		let mut ignores = Vec::new();

		if !args.filtering.no_default_ignore {
			ignores.extend([
				(format!("**{MAIN_SEPARATOR}.DS_Store"), None),
				(String::from("watchexec.*.log"), None),
				(String::from("*.py[co]"), None),
				(String::from("#*#"), None),
				(String::from(".#*"), None),
				(String::from(".*.kate-swp"), None),
				(String::from(".*.sw?"), None),
				(String::from(".*.sw?x"), None),
			]);
			for directory in VCS_DIR_NAMES {
				ignores.extend([
					(format!("**{MAIN_SEPARATOR}{directory}"), None),
					(
						format!("**{MAIN_SEPARATOR}{directory}{MAIN_SEPARATOR}**"),
						None,
					),
				]);
			}
		}

		let whitelist = args.filtering.paths.iter().map(std::convert::Into::into);

		let mut filters = args
			.filtering
			.filter_patterns
			.iter()
			.map(|f| (f.to_owned(), Some(workdir.clone())))
			.collect::<Vec<_>>();

		for filter_file in &args.filtering.filter_files {
			filters.extend(read_filter_file(filter_file).await?);
		}

		ignores.extend(
			args.filtering
				.ignore_patterns
				.iter()
				.map(|f| (f.to_owned(), Some(workdir.clone()))),
		);

		let exts = extensions_to_filter(&args.filtering.filter_extensions);

		info!("initialising Globset filterer");
		Ok(Arc::new(Self {
			inner: GlobsetFilterer::new(
				project_origin,
				filters,
				ignores,
				whitelist,
				ignore_files,
				exts,
			)
			.await
			.into_diagnostic()?,
			fs_events: args.filtering.filter_fs_events.clone(),
			progs: if args.filtering.filter_programs_parsed.is_empty() {
				None
			} else {
				Some(progs::FilterProgs::new(args)?)
			},
			legacy_warning: Once::new(),
		}))
	}
}

/// The extensions given to `--exts`, without their leading dot. The option is split on commas
/// only, so `-e "rs, txt"` gives " txt": trim it. Empty entries, such as the one a trailing comma
/// leaves, are dropped: matching files whose name ends with a dot (`file.`) is not supported.
fn extensions_to_filter(extensions: &[String]) -> Vec<OsString> {
	extensions
		.iter()
		.map(|e| e.trim())
		.map(|e| e.strip_prefix('.').unwrap_or(e))
		.filter(|e| !e.is_empty())
		.map(OsString::from)
		.collect()
}

async fn read_filter_file(path: &Path) -> Result<Vec<(String, Option<PathBuf>)>> {
	let _span = trace_span!("loading filter file", ?path).entered();

	let file = tokio::fs::File::open(path).await.into_diagnostic()?;

	let metadata_len = file
		.metadata()
		.await
		.map_or(Ok(0), |metadata| usize::try_from(metadata.len()))
		.into_diagnostic()?;
	let filter_capacity = if metadata_len == 0 {
		0
	} else {
		metadata_len / 20
	};
	let mut filters = Vec::with_capacity(filter_capacity);

	let reader = BufReader::new(file);
	let mut lines = reader.lines();
	while let Some(line) = lines.next_line().await.into_diagnostic()? {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}

		trace!(?line, "adding filter line");
		filters.push((line.to_owned(), Some(path.to_owned())));
	}

	Ok(filters)
}

#[cfg(test)]
mod tests {
	use super::*;
	use clap::Parser;
	use watchexec_events::FileType;

	#[test]
	fn extensions_are_trimmed_and_empty_ones_dropped() {
		let extensions = ["rs", " txt", ".md ", "", " ", "tar.gz"]
			.map(String::from)
			.to_vec();
		assert_eq!(
			extensions_to_filter(&extensions),
			["rs", "txt", "md", "tar.gz"].map(OsString::from)
		);
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn first_check_has_every_filter_except_programs() {
		use watchexec_events::filekind::{AccessKind, CreateKind};

		let dir = tempfile::tempdir().unwrap();
		let origin = dunce::canonicalize(dir.path()).unwrap();
		std::fs::write(origin.join(".ignore"), "/ignored.rs\n").unwrap();
		let mut args =
			Args::parse_from(["watchexec", "-e", "rs", "--filter-prog", "false", "true"]);
		args.command.workdir = Some(origin.clone());
		args.filtering.project_origin = Some(origin.clone());
		args.filtering.normalise(&args.command).await.unwrap();
		let filterer = WatchexecFilterer::new(&args).await.unwrap();

		let create = FileEventKind::Create(CreateKind::File);
		for (name, kind, expected) in [
			("wanted.rs", create, true),
			("other.txt", create, false),
			("ignored.rs", create, false),
			("wanted.rs", FileEventKind::Access(AccessKind::Any), false),
		] {
			let event = Event {
				tags: vec![
					Tag::FileEventKind(kind),
					Tag::Path {
						path: origin.join(name),
						file_type: Some(FileType::File),
					},
				],
				metadata: Default::default(),
			};
			assert_eq!(filterer.precheck_event(&event), expected, "{name} {kind:?}");
			assert!(
				!filterer.check_event(&event, Priority::Normal).unwrap(),
				"the program rejects everything"
			);
		}
	}

	#[tokio::test]
	async fn explicit_ignore_files_apply_without_discovery() {
		let dir = tempfile::tempdir().unwrap();
		let origin = dunce::canonicalize(dir.path()).unwrap();
		std::fs::write(origin.join(".ignore"), "/discovered.txt\n").unwrap();
		std::fs::write(origin.join("explicit.ignore"), "/explicit.txt\n").unwrap();

		for mode in ["--no-discover-ignore", "--ignore-nothing"] {
			let mut args = Args::parse_from([
				"watchexec",
				mode,
				"--ignore-file",
				"explicit.ignore",
				"true",
			]);
			args.command.workdir = Some(origin.clone());
			args.filtering.project_origin = Some(origin.clone());
			args.filtering.normalise(&args.command).await.unwrap();
			let filterer = WatchexecFilterer::new(&args).await.unwrap();
			let accepts = |name| {
				filterer
					.check_event(
						&Event {
							tags: vec![Tag::Path {
								path: origin.join(name),
								file_type: Some(FileType::File),
							}],
							metadata: Default::default(),
						},
						Priority::Normal,
					)
					.unwrap()
			};

			assert!(!accepts("explicit.txt"), "{mode} ignored the explicit file");
			assert!(accepts("discovered.txt"), "{mode} loaded a discovered file");
			assert_eq!(accepts("cache.pyc"), mode == "--ignore-nothing", "{mode}");
		}
	}

	#[tokio::test]
	async fn later_ignore_file_flag_overrides_earlier() {
		let dir = tempfile::tempdir().unwrap();
		let origin = dunce::canonicalize(dir.path()).unwrap();
		std::fs::write(origin.join("first.ignore"), "*.log\n").unwrap();
		std::fs::write(origin.join("second.ignore"), "!keep.log\n").unwrap();

		for extra in [
			vec![],
			vec!["--no-discover-ignore"],
			vec!["--no-project-ignore"],
		] {
			let mut argv = vec!["watchexec"];
			argv.extend(extra.iter().copied());
			argv.extend([
				"--ignore-file",
				"first.ignore",
				"--ignore-file",
				"second.ignore",
				"true",
			]);
			let mut args = Args::parse_from(argv);
			args.command.workdir = Some(origin.clone());
			args.filtering.project_origin = Some(origin.clone());
			args.filtering.normalise(&args.command).await.unwrap();
			let filterer = WatchexecFilterer::new(&args).await.unwrap();
			let accepts = |name| {
				filterer
					.check_event(
						&Event {
							tags: vec![Tag::Path {
								path: origin.join(name),
								file_type: Some(FileType::File),
							}],
							metadata: Default::default(),
						},
						Priority::Normal,
					)
					.unwrap()
			};

			assert!(
				accepts("keep.log"),
				"later --ignore-file should override earlier ({extra:?})"
			);
			assert!(
				!accepts("other.log"),
				"earlier --ignore-file should still apply ({extra:?})"
			);
		}
	}

	#[tokio::test]
	async fn project_git_excludes_file_loses_to_app_ignore() {
		const NAME: &str = "filterer::tests::project_git_excludes_file_loses_to_app_ignore";
		const ORIGIN: &str = "WATCHEXEC_TEST_ORIGIN";

		// Discovery reads the process environment, which other tests share, so this test runs itself
		// again in a child process that has its own.
		let Some(origin) = std::env::var_os(ORIGIN).map(PathBuf::from) else {
			let dir = tempfile::tempdir().unwrap();
			let origin = dunce::canonicalize(dir.path()).unwrap();
			let git_dir = origin.join(".git");
			let project_excludes = origin.join("project.excludes");
			let xdg = origin.join("xdg");
			let app_ignore = xdg.join("watchexec/ignore");
			let empty_git_config = origin.join("empty.gitconfig");

			std::fs::create_dir_all(&git_dir).unwrap();
			std::fs::create_dir_all(app_ignore.parent().unwrap()).unwrap();
			std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
			std::fs::write(&project_excludes, "*.log\n").unwrap();
			std::fs::write(
				git_dir.join("config"),
				format!(
					"[core]\n\texcludesFile = {}\n",
					project_excludes.to_string_lossy().replace('\\', "/")
				),
			)
			.unwrap();
			std::fs::write(&app_ignore, "!keep.log\n").unwrap();
			std::fs::write(&empty_git_config, "").unwrap();

			let output = std::process::Command::new(std::env::current_exe().unwrap())
				.args(["--exact", NAME])
				.env(ORIGIN, &origin)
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

		let mut args = Args::parse_from(["watchexec", "true"]);
		args.command.workdir = Some(origin.clone());
		args.filtering.project_origin = Some(origin.clone());
		args.filtering.normalise(&args.command).await.unwrap();
		let filterer = WatchexecFilterer::new(&args).await.unwrap();

		let accepts = |name| {
			filterer
				.check_event(
					&Event {
						tags: vec![Tag::Path {
							path: origin.join(name),
							file_type: Some(FileType::File),
						}],
						metadata: Default::default(),
					},
					Priority::Normal,
				)
				.unwrap()
		};

		assert!(
			accepts("keep.log"),
			"watchexec app ignore should override project core.excludesFile"
		);
		assert!(
			!accepts("other.log"),
			"project core.excludesFile should still apply"
		);
	}

	#[tokio::test]
	async fn an_extension_after_a_comma_and_a_space_still_matches() {
		let origin = dunce::canonicalize(".").unwrap();
		// `-e "rs, txt"` is split on the comma only
		let extensions = ["rs", " txt"].map(String::from).to_vec();
		let filterer = GlobsetFilterer::new(
			&origin,
			Vec::<(String, Option<PathBuf>)>::new(),
			Vec::<(String, Option<PathBuf>)>::new(),
			Vec::<PathBuf>::new(),
			Vec::<ignore_files::IgnoreFile>::new(),
			extensions_to_filter(&extensions),
		)
		.await
		.unwrap();
		let event = |name: &str| Event {
			tags: vec![Tag::Path {
				path: origin.join(name),
				file_type: Some(FileType::File),
			}],
			metadata: Default::default(),
		};

		assert!(filterer
			.check_event(&event("notes.txt"), Priority::Normal)
			.unwrap());
		assert!(filterer
			.check_event(&event("main.rs"), Priority::Normal)
			.unwrap());
		assert!(!filterer
			.check_event(&event("image.png"), Priority::Normal)
			.unwrap());
	}

	#[tokio::test]
	async fn normalised_watch_root_whitelist_overrides_event_ignore() {
		let origin = dunce::canonicalize(".").unwrap();
		let emitted_root = origin.join("ignored");
		let configured_root = origin.join("intermediate").join("..").join("ignored");
		assert!(configured_root.is_absolute());
		assert_ne!(configured_root, emitted_root);

		let inner = GlobsetFilterer::new(
			&origin,
			Vec::<(String, Option<PathBuf>)>::new(),
			vec![(String::from("**/ignored"), None)],
			vec![configured_root],
			Vec::<ignore_files::IgnoreFile>::new(),
			Vec::<OsString>::new(),
		)
		.await
		.unwrap();
		let filterer = WatchexecFilterer {
			inner,
			fs_events: Vec::new(),
			progs: None,
			legacy_warning: Once::new(),
		};
		let event = Event {
			tags: vec![Tag::Path {
				path: emitted_root.clone(),
				file_type: Some(FileType::Dir),
			}],
			metadata: Default::default(),
		};

		assert!(filterer.check_event(&event, Priority::Normal).unwrap());
		assert!(!filterer.check_dir(&emitted_root).unwrap());
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn legacy_match_warning_suggests_an_equivalent() {
		let origin = dunce::canonicalize(".").unwrap();
		let filterer =
			GlobsetFilterer::new(&origin, [("*/src/**".to_owned(), None)], [], [], [], [])
				.await
				.unwrap();
		let event = Event {
			tags: vec![Tag::Path {
				path: origin.join("src/main.rs"),
				file_type: None,
			}],
			metadata: Default::default(),
		};
		assert!(filterer.check_event(&event, Priority::Normal).unwrap());
		assert_eq!(
			legacy_match_warning(filterer.legacy_match().unwrap()),
			"Warning: the filter '*/src/**' only matches 'src/main.rs' because of a bug, and will stop doing so in the next major version. Add -f '/src/**' to keep matching it."
		);
	}
}
