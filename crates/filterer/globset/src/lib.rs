//! A path-only Watchexec filterer based on globsets.
//!
//! This filterer mimics the behavior of the `watchexec` v1 filter, but does not match it exactly,
//! due to differing internals. It is used as the default filterer in Watchexec CLI currently.

#![doc(html_favicon_url = "https://watchexec.github.io/logo:watchexec.svg")]
#![doc(html_logo_url = "https://watchexec.github.io/logo:watchexec.svg")]
#![warn(clippy::unwrap_used, missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![deny(rust_2018_idioms)]

use std::{
	collections::HashSet,
	ffi::OsString,
	path::{Path, PathBuf},
	sync::OnceLock,
};

use ignore::{
	gitignore::{Gitignore, GitignoreBuilder},
	Match,
};
use ignore_files::{Error, IgnoreFile, IgnoreFilter};
use normalize_path::NormalizePath;
use tracing::{debug, trace, trace_span};
use watchexec::{error::RuntimeError, filter::Filterer};
use watchexec_events::{Event, FileType, Priority, Tag};
use watchexec_filterer_ignore::IgnoreFilterer;

fn simplify_path(path: &Path) -> PathBuf {
	dunce::simplified(path).normalize()
}

/// A path which was only allowed by a deprecated behaviour of a filter.
///
/// See [`GlobsetFilterer::legacy_match()`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LegacyMatch {
	/// The filter, as it was given.
	pub filter: String,

	/// The path, relative to the project origin.
	pub path: PathBuf,
}

/// Whether a filter pattern names a folder it could match, rather than using a wildcard for it.
///
/// This is so `src` and `src/*/` select everything inside the folders they match, but `src/*` only
/// selects what's directly in `src`.
fn can_name_folder(pattern: &str) -> bool {
	if pattern.ends_with('/') {
		return true;
	}

	let name = pattern.rsplit('/').next().unwrap_or(pattern);
	let mut chars = name.chars();
	while let Some(c) = chars.next() {
		match c {
			'\\' => {
				chars.next();
			}
			'*' | '?' | '[' | '{' => return false,
			_ => {}
		}
	}
	true
}

/// A simple filterer in the style of the watchexec v1.17 filter.
///
/// Its source-directory check uses ignore files and ignore globs only. Positive filters, extension
/// filters, and the exact-path whitelist remain event-only so they cannot prune directories which
/// may contain matching events.
#[cfg_attr(feature = "full_debug", derive(Debug))]
pub struct GlobsetFilterer {
	origin: PathBuf,
	filters: Gitignore,
	folder_filters: Gitignore,
	literal_filters: HashSet<PathBuf>,
	ignores: Gitignore,
	whitelist: HashSet<PathBuf>,
	ignore_files: IgnoreFilterer,
	extensions: Vec<OsString>,
	legacy_match: OnceLock<LegacyMatch>,
}

#[cfg(not(feature = "full_debug"))]
impl std::fmt::Debug for GlobsetFilterer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GlobsetFilterer")
			.field("origin", &self.origin)
			.field("filters", &"ignore::gitignore::Gitignore{...}")
			.field("folder_filters", &"ignore::gitignore::Gitignore{...}")
			.field("literal_filters", &self.literal_filters.len())
			.field("ignores", &"ignore::gitignore::Gitignore{...}")
			.field("ignore_files", &self.ignore_files)
			.field("extensions", &self.extensions)
			.finish()
	}
}

impl GlobsetFilterer {
	/// Create a new `GlobsetFilterer` from a project origin, allowed extensions, and lists of globs.
	///
	/// The first list is used to filter paths (only matching paths will pass the filter), the
	/// second is used to ignore paths (matching paths will fail the pattern). If the filter list is
	/// empty, only the ignore list will be used. If both lists are empty, the filter always passes.
	/// Whitelist is used to automatically accept files even if they would be filtered out
	/// otherwise. It is passed as an absolute path to the file that should not be filtered.
	/// Events for a whitelisted directory bypass ignores, but must still match the filters and
	/// extensions.
	///
	/// Ignores and filters are passed as a tuple of the glob pattern as a string and an optional
	/// path of the folder the pattern should apply in (e.g. the folder a gitignore file is in).
	/// A `None` to the latter will mark the pattern as being global.
	///
	/// A filter which names a folder also selects everything inside it, except for what's excluded by
	/// a negated filter. Filters ending with a wildcard, like `src/*`, only select what they match.
	///
	/// A literal filter can select an exact origin-relative file excluded by an ignore file.
	/// Ignore globs and ignored parent directories still take precedence.
	///
	/// The extensions list is used to filter files by extension.
	///
	/// Non-path events are always passed.
	///
	/// Ignore files are read during construction and are not monitored for later edits. Build a new
	/// filterer to load changed or newly discovered files.
	#[allow(clippy::future_not_send)]
	pub async fn new(
		origin: impl AsRef<Path>,
		filters: impl IntoIterator<Item = (String, Option<PathBuf>)>,
		ignores: impl IntoIterator<Item = (String, Option<PathBuf>)>,
		whitelist: impl IntoIterator<Item = PathBuf>,
		ignore_files: impl IntoIterator<Item = IgnoreFile>,
		extensions: impl IntoIterator<Item = OsString>,
	) -> Result<Self, Error> {
		let requested_origin = origin.as_ref();
		let origin = dunce::canonicalize(requested_origin).map_err(|err| Error::Canonicalize {
			path: requested_origin.to_owned(),
			err,
		})?;
		let origin = simplify_path(&origin);
		let mut filters_builder = GitignoreBuilder::new(&origin);
		let mut folder_filters_builder = GitignoreBuilder::new(&origin);
		let mut ignores_builder = GitignoreBuilder::new(&origin);

		let mut literal_filters = HashSet::new();
		for (filter, in_path) in filters {
			// Keep the exact paths separately: a later matching wildcard can hide a literal
			// in Gitignore::matched, and a bare name normally matches at any depth.
			if !filter.is_empty()
				&& !filter.starts_with(['!', '#'])
				&& !filter.ends_with('/')
				&& !filter.contains(['*', '?', '[', '{', '\\'])
			{
				literal_filters.insert(PathBuf::from(filter.trim_start_matches('/')));
			}

			if filter.starts_with('!') || can_name_folder(&filter) {
				folder_filters_builder
					.add_line(in_path.clone(), &filter)
					.map_err(|err| Error::Glob {
						file: in_path.clone(),
						err: err.into(),
					})?;
			}

			trace!(filter=?&filter, "add filter to globset filterer");
			filters_builder
				.add_line(in_path.clone(), &filter)
				.map_err(|err| Error::Glob {
					file: in_path,
					err: err.into(),
				})?;
		}

		for (ignore, in_path) in ignores {
			trace!(ignore=?&ignore, "add ignore to globset filterer");
			ignores_builder
				.add_line(in_path.clone(), &ignore)
				.map_err(|err| Error::Glob {
					file: in_path,
					err: err.into(),
				})?;
		}

		let filters = filters_builder.build().map_err(|err| Error::Glob {
			file: None,
			err: err.into(),
		})?;
		let folder_filters = folder_filters_builder.build().map_err(|err| Error::Glob {
			file: None,
			err: err.into(),
		})?;
		let ignores = ignores_builder.build().map_err(|err| Error::Glob {
			file: None,
			err: err.into(),
		})?;

		let extensions: Vec<OsString> = extensions.into_iter().collect();

		let ignore_files = ignore_files.into_iter().collect::<Vec<_>>();
		let mut ignore_files = if ignore_files.is_empty() {
			IgnoreFilter::empty(&origin)
		} else {
			IgnoreFilter::new(&origin, &ignore_files).await?
		};
		ignore_files.finish();
		let ignore_files = IgnoreFilterer(ignore_files);

		let whitelist = whitelist
			.into_iter()
			.map(|path| simplify_path(&path))
			.collect::<HashSet<_>>();

		debug!(
			?origin,
			num_filters=%filters.num_ignores(),
			num_neg_filters=%filters.num_whitelists(),
			num_ignores=%ignores.num_ignores(),
			num_in_ignore_files=?ignore_files.0.num_ignores(),
			num_neg_ignores=%ignores.num_whitelists(),
			num_extensions=%extensions.len(),
		"globset filterer built");

		Ok(Self {
			origin,
			filters,
			folder_filters,
			literal_filters,
			ignores,
			whitelist,
			ignore_files,
			extensions,
			legacy_match: OnceLock::new(),
		})
	}

	/// The first path, if any, which was only allowed by a deprecated behaviour.
	///
	/// On Unix, a filter like `*/file` also matches `file` directly in the project origin, though the
	/// `*` should need a folder. This was a bug in Watchexec 1.x which is kept for compatibility, and
	/// will be removed in the next major version of the CLI. Use this to warn about it.
	pub fn legacy_match(&self) -> Option<&LegacyMatch> {
		self.legacy_match.get()
	}

	/// Match a path like Watchexec 1.x did: see [`legacy_match()`](Self::legacy_match).
	// TODO: remove at CLI 3.0 (#258)
	#[cfg(unix)]
	fn matches_like_v1(&self, path: &Path, is_dir: bool) -> bool {
		let Ok(relative) = path.strip_prefix(&self.origin) else {
			return false;
		};

		// The doubled separator makes an empty first component, which `*` matches.
		let mut rebased = self.origin.clone().into_os_string();
		rebased.push("//");
		rebased.push(relative);

		let Match::Ignore(glob) = self.filters.matched(&rebased, is_dir) else {
			return false;
		};
		self.legacy_match.get_or_init(|| LegacyMatch {
			filter: glob.original().to_owned(),
			path: relative.to_owned(),
		});
		true
	}

	#[cfg(not(unix))]
	const fn matches_like_v1(&self, _path: &Path, _is_dir: bool) -> bool {
		false
	}

	/// Return whether an ignore glob rejects this path or an ancestor directory.
	///
	/// Ancestors are checked from the top down, as they would be during a filesystem walk. Once an
	/// ancestor is ignored, a negation matching only a descendant cannot reopen the pruned subtree.
	/// Paths outside the project origin are matched exactly, since this filterer does not know their
	/// traversal root and must not apply project-relative globs to arbitrary filesystem ancestors.
	fn ignored_by_globs(&self, path: &Path, is_dir: bool) -> bool {
		let ancestors = path
			.strip_prefix(&self.origin)
			.ok()
			.map(|_| {
				path.ancestors()
					.skip(1)
					.take_while(|ancestor| ancestor.starts_with(&self.origin))
					.collect::<Vec<_>>()
			})
			.unwrap_or_default();

		for ancestor in ancestors.into_iter().rev() {
			if self.ignores.matched(ancestor, true).is_ignore() {
				trace!(?path, ?ancestor, "ignored by ancestor globset ignore");
				return true;
			}
		}

		self.ignores.matched(path, is_dir).is_ignore()
	}

	/// Only an exact match can override an ignore file. Never reopen an ignored subtree.
	fn matches_literal_file(&self, path: &Path) -> bool {
		let Ok(relative) = path.strip_prefix(&self.origin) else {
			return false;
		};
		self.literal_filters.contains(relative)
			&& self.filters.matched(path, false).is_ignore()
			&& !self.ignored_by_globs(path, false)
			&& path
				.parent()
				.is_some_and(|parent| self.ignore_files.0.check_dir(parent))
	}

	/// Return whether a path is inside a folder named by a filter.
	///
	/// The closest folder which matches any filter decides, so a negated filter can exclude part of a
	/// selected folder. This doesn't look above the project origin, nor at the origin itself.
	fn in_filtered_folder(&self, path: &Path) -> bool {
		if self.folder_filters.num_ignores() == 0 || !path.starts_with(&self.origin) {
			return false;
		}

		path.ancestors()
			.skip(1)
			.take_while(|folder| *folder != self.origin)
			.map(|folder| self.folder_filters.matched(folder, true))
			.find(|matched| !matched.is_none())
			.map_or(false, |matched| matched.is_ignore())
	}

	/// Return whether a path matches the positive filters and extensions.
	///
	/// Passes when neither are configured.
	fn matches_filters(&self, path: &Path, is_dir: bool) -> bool {
		if self.matches_current_filters(path, is_dir) {
			return true;
		}

		let legacy = self.matches_like_v1(path, is_dir);
		if legacy {
			trace!("allowed by globset filters, 1.x bug compat (#258)");
		}
		legacy
	}

	fn matches_current_filters(&self, path: &Path, is_dir: bool) -> bool {
		let mut filtered = false;
		if self.filters.num_ignores() > 0 {
			trace!("running through glob filters");
			filtered = true;

			match self.filters.matched(path, is_dir) {
				Match::Ignore(_) => {
					trace!("allowed by globset filters");
					return true;
				}
				Match::None if self.in_filtered_folder(path) => {
					trace!("allowed by globset filters on a parent folder");
					return true;
				}
				Match::None | Match::Whitelist(_) => {}
			}
		}

		if !self.extensions.is_empty() {
			trace!("running through extension filters");
			filtered = true;

			if is_dir {
				trace!("failed on extension check due to being a dir");
				return false;
			}

			if let Some(ext) = path.extension() {
				if self.extensions.iter().any(|e| e == ext) {
					trace!("allowed by extension filter");
					return true;
				}
			} else {
				trace!(
					?path,
					"failed on extension check due to having no extension"
				);
				return false;
			}
		}

		!filtered
	}
}

impl Filterer for GlobsetFilterer {
	/// Filter a source directory using ignore files and ignore globs.
	///
	/// Positive filters, extension filters, and the exact-path whitelist are event-only and do not
	/// affect this check.
	fn check_dir(&self, path: &Path) -> Result<bool, RuntimeError> {
		let path = simplify_path(path);
		let path = path.as_path();
		let _span = trace_span!("filterer_check_dir", ?path).entered();

		trace!("checking internal ignore filterer");
		if !self.ignore_files.check_dir(path)? {
			trace!("internal ignore filterer matched (fail)");
			return Ok(false);
		}

		if self.ignored_by_globs(path, true) {
			trace!("ignored by globset ignore");
			Ok(false)
		} else {
			Ok(true)
		}
	}

	/// Filter an event before it's queued.
	///
	/// This is the same as `check_event`, as that is fast and can be repeated safely.
	fn precheck_event(&self, event: &Event) -> bool {
		self.check_event(event, Priority::Normal).unwrap_or(true)
	}

	/// Filter an event.
	///
	/// This implementation never errors.
	fn check_event(&self, event: &Event, priority: Priority) -> Result<bool, RuntimeError> {
		let _span = trace_span!("filterer_check").entered();
		let mut event = Event {
			tags: event.tags.clone(),
			metadata: Default::default(),
		};
		for tag in &mut event.tags {
			if let Tag::Path { path, .. } = tag {
				*path = simplify_path(path);
			}
		}
		let event = &event;

		{
			trace!("checking internal whitelist");
			for (path, file_type) in event
				.paths()
				.filter(|(path, _)| self.whitelist.contains(*path))
			{
				if !matches!(file_type, Some(FileType::Dir)) {
					trace!("internal whitelist filterer matched (success)");
					return Ok(true);
				}

				// A whitelisted directory (an exact watch root) bypasses ignores only. It must
				// still match the positive filters and extensions, or every event reported on
				// the root itself (such as an FSEvents rescan) would pass a filter like `dir/**`.
				if self.matches_filters(path, true) {
					trace!("internal whitelist matched directory allowed by filters (success)");
					return Ok(true);
				}
			}
		}

		trace!("checking internal ignore filterer");
		if !self
			.ignore_files
			.check_event(event, priority)
			.expect("IgnoreFilterer never errors")
		{
			return Ok(!self.literal_filters.is_empty()
				&& event.paths().any(|(path, kind)| {
					!matches!(kind, Some(FileType::Dir)) && self.matches_literal_file(path)
				}));
		}

		let mut paths = event.paths().peekable();
		if paths.peek().is_none() {
			trace!("non-path event (pass)");
			Ok(true)
		} else {
			Ok(paths.any(|(path, file_type)| {
				let _span = trace_span!("path", ?path).entered();
				let is_dir = file_type.map_or(false, |t| matches!(t, FileType::Dir));

				if self.ignored_by_globs(path, is_dir) {
					trace!("ignored by globset ignore");
					return false;
				}

				self.matches_filters(path, is_dir)
			}))
		}
	}
}
