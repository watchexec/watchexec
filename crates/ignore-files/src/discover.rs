use std::{
	collections::HashSet,
	env,
	io::{Error, ErrorKind},
	path::{Path, PathBuf},
};

use futures::future::try_join_all;
use gix_config::{path::interpolate::Context as InterpolateContext, File, Path as GitPath};
use miette::{bail, Result};
use normalize_path::NormalizePath;
use project_origins::ProjectType;
use tokio::fs::{canonicalize, metadata, read, read_dir};
use tracing::{trace, trace_span};

use crate::{IgnoreFile, IgnoreFilter, VCS_DIR_NAMES};

/// Arguments for finding ignored files in a given directory and subdirectories
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct IgnoreFilesFromOriginArgs {
	/// Origin from which finding ignored files will start.
	pub origin: PathBuf,

	/// Paths that have been explicitly selected to be watched.
	///
	/// If this list is non-empty, all paths not on this list will be ignored.
	///
	/// These paths *must* be absolute and normalised (no `.` and `..` components).
	pub explicit_watches: Vec<PathBuf>,

	/// Paths that have been explicitly ignored.
	///
	/// If this list is non-empty, all paths on this list will be ignored.
	///
	/// These paths *must* be absolute and normalised (no `.` and `..` components).
	pub explicit_ignores: Vec<PathBuf>,
}

impl IgnoreFilesFromOriginArgs {
	/// Check that this struct is correctly-formed.
	pub fn check(&self) -> Result<()> {
		if self.explicit_watches.iter().any(|p| !p.is_absolute()) {
			bail!("explicit_watches contains non-absolute paths");
		}
		if self.explicit_watches.iter().any(|p| !p.is_normalized()) {
			bail!("explicit_watches contains non-normalised paths");
		}
		if self.explicit_ignores.iter().any(|p| !p.is_absolute()) {
			bail!("explicit_ignores contains non-absolute paths");
		}
		if self.explicit_ignores.iter().any(|p| !p.is_normalized()) {
			bail!("explicit_ignores contains non-normalised paths");
		}

		Ok(())
	}

	/// Canonicalise all paths.
	///
	/// The result is always well-formed.
	pub async fn canonicalise(self) -> std::io::Result<Self> {
		Ok(Self {
			origin: canonicalize(&self.origin).await?,
			explicit_watches: try_join_all(self.explicit_watches.into_iter().map(canonicalize))
				.await?,
			explicit_ignores: try_join_all(self.explicit_ignores.into_iter().map(canonicalize))
				.await?,
		})
	}

	/// Create args with all fields set and check that they are correctly-formed.
	pub fn new(
		origin: impl AsRef<Path>,
		explicit_watches: Vec<PathBuf>,
		explicit_ignores: Vec<PathBuf>,
	) -> Result<Self> {
		let this = Self {
			origin: PathBuf::from(origin.as_ref()),
			explicit_watches,
			explicit_ignores,
		};
		this.check()?;
		Ok(this)
	}

	/// Create args without checking well-formed-ness.
	///
	/// Use this only if you know that the args are well-formed, or if you are about to call
	/// [`canonicalise()`][IgnoreFilesFromOriginArgs::canonicalise()] on them.
	pub fn new_unchecked(
		origin: impl AsRef<Path>,
		explicit_watches: impl IntoIterator<Item = impl Into<PathBuf>>,
		explicit_ignores: impl IntoIterator<Item = impl Into<PathBuf>>,
	) -> Self {
		Self {
			origin: origin.as_ref().into(),
			explicit_watches: explicit_watches.into_iter().map(Into::into).collect(),
			explicit_ignores: explicit_ignores.into_iter().map(Into::into).collect(),
		}
	}
}

impl From<&Path> for IgnoreFilesFromOriginArgs {
	fn from(path: &Path) -> Self {
		Self {
			origin: path.into(),
			..Default::default()
		}
	}
}

/// Finds all ignore files in the given directory and subdirectories.
///
/// This considers:
/// - Git ignore files (`.gitignore`)
/// - Mercurial ignore files (`.hgignore`) in the `path` directory, and in the root of repositories below
/// - Darcs ignore files (`_darcs/prefs/boring`, and the file set as `boringfile` in `_darcs/prefs/prefs`)
/// - Tool-generic `.ignore` files
/// - `.git/info/exclude` files in the `path` directory only
/// - Git configurable project ignore files (with `core.excludesFile` in `.git/config`)
///
/// Importantly, this should be called from the origin of the project, not a subfolder. This
/// function will not discover the project origin, and will not traverse parent directories. Use the
/// `project-origins` crate for that.
///
/// This function also does not distinguish between project folder types, and collects all files for
/// all supported VCSs and other project types. Use the `applies_to` field to filter the results.
///
/// All errors (permissions, etc) are collected and returned alongside the ignore files: you may
/// want to show them to the user while still using whatever ignores were successfully found. Errors
/// from files not being found are silently ignored (the files are just not returned).
///
/// ## Special case: project-local git config specifying `core.excludesFile`
///
/// If the project's `.git/config` specifies a value for `core.excludesFile`, this function will
/// return an `IgnoreFile { path: path/to/that/file, applies_in: None, applies_to: Some(ProjectType::Git) }`.
/// This is the only case in which the `applies_in` field is None from this function. When such is
/// received the global Git ignore files found by [`from_environment()`] **should be ignored**.
///
/// ## Async
///
/// This future is not `Send` due to [`gix_config`] internals.
///
/// ## Panics
///
/// This function panics if the `args` are not correctly-formed; this can be checked beforehand
/// without panicking with [`IgnoreFilesFromOriginArgs::check()`].
#[expect(
	clippy::future_not_send,
	reason = "gix_config internals, if this changes: update the doc"
)]
#[allow(
	clippy::too_many_lines,
	reason = "it's just the discover_file calls that explode the line count"
)]
pub async fn from_origin(
	args: impl Into<IgnoreFilesFromOriginArgs>,
) -> (Vec<IgnoreFile>, Vec<Error>) {
	let args = args.into();
	args.check()
		.expect("checking well-formedness of IgnoreFilesFromOriginArgs");

	let origin = &args.origin;
	let mut ignore_files: Vec<IgnoreFile> = args
		.explicit_ignores
		.iter()
		.rev()
		.map(|p| IgnoreFile {
			path: p.clone(),
			applies_in: Some(origin.clone()),
			applies_to: None,
		})
		.collect();
	let explicit_count = ignore_files.len();
	let mut errors = Vec::new();

	discover_file(
		&mut ignore_files,
		&mut errors,
		Some(origin.clone()),
		Some(ProjectType::Bazaar),
		origin.join(".bzrignore"),
	)
	.await;

	discover_file(
		&mut ignore_files,
		&mut errors,
		Some(origin.clone()),
		Some(ProjectType::Darcs),
		origin.join("_darcs/prefs/boring"),
	)
	.await;

	match darcs_boringfile(origin).await {
		Err(err) => errors.push(err),
		Ok(None) => {}
		Ok(Some(path)) => {
			discover_file(
				&mut ignore_files,
				&mut errors,
				Some(origin.clone()),
				Some(ProjectType::Darcs),
				path,
			)
			.await;
		}
	}

	discover_file(
		&mut ignore_files,
		&mut errors,
		Some(origin.clone()),
		Some(ProjectType::Fossil),
		origin.join(".fossil-settings/ignore-glob"),
	)
	.await;

	discover_file(
		&mut ignore_files,
		&mut errors,
		Some(origin.clone()),
		Some(ProjectType::Git),
		origin.join(".git/info/exclude"),
	)
	.await;

	match find_file(origin.join(".git/config")).await {
		Err(err) => errors.push(err),
		Ok(None) => {}
		Ok(Some(path)) => match path.parent().map(|path| File::from_git_dir(path.into())) {
			None => errors.push(Error::new(
				ErrorKind::Other,
				"unreachable: .git/config must have a parent",
			)),
			Some(Err(err)) => errors.push(Error::new(ErrorKind::Other, err)),
			Some(Ok(config)) => {
				let config_excludes = config.value::<GitPath>("core.excludesFile");
				if let Ok(excludes) = config_excludes {
					match excludes.interpolate(InterpolateContext {
						home_dir: env::var("HOME").ok().map(PathBuf::from).as_deref(),
						..Default::default()
					}) {
						Ok(e) => {
							discover_file(
								&mut ignore_files,
								&mut errors,
								None,
								Some(ProjectType::Git),
								e,
							)
							.await;
						}
						Err(err) => {
							errors.push(Error::new(ErrorKind::Other, err));
						}
					}
				}
			}
		},
	}

	let repo_excludes_end = ignore_files.len();

	trace!("visiting child directories for ignore files");
	match DirTourist::new(origin, &ignore_files, &args.explicit_watches).await {
		Ok(mut dirs) => {
			loop {
				match dirs.next().await {
					Visit::Done => break,
					Visit::Skip => continue,
					Visit::Find(dir) => {
						let found_before = ignore_files.len();

						// Attempt to find a .ignore file in the directory
						discover_file(
							&mut ignore_files,
							&mut errors,
							Some(dir.clone()),
							None,
							dir.join(".ignore"),
						)
						.await;

						// Attempt to find a .gitignore file in the directory
						discover_file(
							&mut ignore_files,
							&mut errors,
							Some(dir.clone()),
							Some(ProjectType::Git),
							dir.join(".gitignore"),
						)
						.await;

						// Mercurial only reads the .hgignore file in the root of a repository, which
						// isn't always the origin
						if dir == dirs.base || is_dir(&dir.join(".hg")).await {
							discover_file(
								&mut ignore_files,
								&mut errors,
								Some(dir.clone()),
								Some(ProjectType::Mercurial),
								dir.join(".hgignore"),
							)
							.await;
						}

						// The filter lets rules added later win, so add the files that take
						// precedence last. The explicit ignores win over the files in the origin.
						for file in ignore_files[found_before..].iter().rev() {
							dirs.add_file_to_filter(file, &mut errors).await;
						}
						if dir == dirs.base {
							for file in ignore_files[..explicit_count].iter().rev() {
								dirs.add_file_to_filter(file, &mut errors).await;
							}
							// Never enter these, whatever the files say.
							if let Err(err) = add_vcs_ignores(&mut dirs.filter, &dirs.base) {
								errors.push(Error::new(ErrorKind::Other, err));
							}
						}
					}
				}
			}
			errors.extend(dirs.errors);
		}
		Err(err) => {
			errors.push(err);
		}
	}

	// Move repo-level VCS excludes behind per-directory files so .gitignore overrides
	// .git/info/exclude (git order) and .ignore overrides both. They were discovered first so
	// DirTourist still prunes directories ignored by them while walking.
	ignore_files[explicit_count..].rotate_left(repo_excludes_end - explicit_count);

	(ignore_files, errors)
}

/// Finds all ignore files that apply to the current runtime.
///
/// Takes an optional `appname` for the calling application for application-specific config files.
///
/// This considers:
/// - User-specific git ignore files (e.g. `~/.gitignore`)
/// - Git configurable ignore files (e.g. with `core.excludesFile` in system or user config)
/// - `$XDG_CONFIG_HOME/{appname}/ignore`, as well as other locations (APPDATA on Windows…)
///
/// All errors (permissions, etc) are collected and returned alongside the ignore files: you may
/// want to show them to the user while still using whatever ignores were successfully found. Errors
/// from files not being found are silently ignored (the files are just not returned).
///
/// ## Async
///
/// This future is not `Send` due to [`gix_config`] internals.
#[expect(
	clippy::future_not_send,
	reason = "gix_config internals, if this changes: update the doc"
)]
#[allow(clippy::too_many_lines, reason = "clearer than broken up needlessly")]
pub async fn from_environment(appname: Option<&str>) -> (Vec<IgnoreFile>, Vec<Error>) {
	let mut files = Vec::new();
	let mut errors = Vec::new();

	if let Some(name) = appname {
		let mut wgis = Vec::with_capacity(4);
		if let Ok(home) = env::var("XDG_CONFIG_HOME") {
			wgis.push(Path::new(&home).join(format!("{name}/ignore")));
		}
		if let Ok(home) = env::var("APPDATA") {
			wgis.push(Path::new(&home).join(format!("{name}/ignore")));
		}
		if let Ok(home) = env::var("USERPROFILE") {
			wgis.push(Path::new(&home).join(format!(".{name}/ignore")));
		}
		if let Ok(home) = env::var("HOME") {
			wgis.push(Path::new(&home).join(format!(".{name}/ignore")));
		}

		for path in wgis {
			if discover_file(&mut files, &mut errors, None, None, path).await {
				break;
			}
		}
	}

	let mut bzrs = Vec::with_capacity(5);
	if let Ok(home) = env::var("APPDATA") {
		bzrs.push(Path::new(&home).join("Bazzar/2.0/ignore"));
	}
	if let Ok(home) = env::var("HOME") {
		bzrs.push(Path::new(&home).join(".bazarr/ignore"));
	}

	for path in bzrs {
		if discover_file(
			&mut files,
			&mut errors,
			None,
			Some(ProjectType::Bazaar),
			path,
		)
		.await
		{
			break;
		}
	}

	let mut found_git_global = false;
	match File::from_environment_overrides().and_then(|mut env| {
		File::from_globals().and_then(move |glo| {
			env.append(glo)?;
			Ok(env)
		})
	}) {
		Err(err) => errors.push(Error::new(ErrorKind::Other, err)),
		Ok(config) => {
			let config_excludes = config.value::<GitPath>("core.excludesFile");
			if let Ok(excludes) = config_excludes {
				match excludes.interpolate(InterpolateContext {
					home_dir: env::var("HOME").ok().map(PathBuf::from).as_deref(),
					..Default::default()
				}) {
					Ok(e) => {
						if discover_file(&mut files, &mut errors, None, Some(ProjectType::Git), e)
							.await
						{
							found_git_global = true;
						}
					}
					Err(err) => {
						errors.push(Error::new(ErrorKind::Other, err));
					}
				}
			}
		}
	}

	if !found_git_global {
		let mut tries = Vec::with_capacity(3);
		if let Ok(home) = env::var("XDG_CONFIG_HOME") {
			tries.push(Path::new(&home).join("git/ignore"));
		}
		if let Ok(home) = env::var("HOME") {
			tries.push(Path::new(&home).join(".config/git/ignore"));
		}
		if let Ok(home) = env::var("USERPROFILE") {
			tries.push(Path::new(&home).join(".config/git/ignore"));
		}

		for path in tries {
			if discover_file(&mut files, &mut errors, None, Some(ProjectType::Git), path).await {
				break;
			}
		}
	}

	(files, errors)
}

// TODO: add context to these errors

/// Utility function to handle looking for an ignore file and adding it to a list if found.
///
/// This is mostly an internal function, but it is exposed for other filterers to use.
#[allow(clippy::future_not_send)]
#[tracing::instrument(skip(files, errors), level = "trace")]
#[inline]
pub async fn discover_file(
	files: &mut Vec<IgnoreFile>,
	errors: &mut Vec<Error>,
	applies_in: Option<PathBuf>,
	applies_to: Option<ProjectType>,
	path: PathBuf,
) -> bool {
	match find_file(path).await {
		Err(err) => {
			trace!(?err, "found an error");
			errors.push(err);
			false
		}
		Ok(None) => {
			trace!("found nothing");
			false
		}
		Ok(Some(path)) => {
			trace!(?path, "found a file");
			files.push(IgnoreFile {
				path,
				applies_in,
				applies_to,
			});
			true
		}
	}
}

/// The file that's set with `darcs setpref boringfile`, which usually is one in the repository.
///
/// Darcs reads it as well as `_darcs/prefs/boring`, though its documentation says that it's instead.
async fn darcs_boringfile(origin: &Path) -> Result<Option<PathBuf>, Error> {
	let Some(preferences) = find_file(origin.join("_darcs/prefs/prefs")).await? else {
		return Ok(None);
	};
	let preferences = read(preferences).await?;
	let preferences = String::from_utf8_lossy(&preferences);
	let mut files = preferences
		.lines()
		.filter_map(|line| line.strip_prefix("boringfile "));
	Ok(match (files.next(), files.next()) {
		(Some(file), None) if !file.trim().is_empty() => Some(origin.join(file)),
		// Like Darcs, use none if it's set more than once.
		_ => None,
	})
}

async fn is_dir(path: &Path) -> bool {
	metadata(path).await.is_ok_and(|meta| meta.is_dir())
}

async fn find_file(path: PathBuf) -> Result<Option<PathBuf>, Error> {
	match metadata(&path).await {
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(err) => Err(err),
		Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(Some(path)),
		Ok(_) => Ok(None),
	}
}

/// Leaves out the metadata directories of version control systems in `base`.
fn add_vcs_ignores(filter: &mut IgnoreFilter, base: &PathBuf) -> Result<(), crate::Error> {
	let ignores: Vec<_> = VCS_DIR_NAMES
		.iter()
		.map(|directory| format!("/{directory}"))
		.collect();
	let ignores: Vec<_> = ignores.iter().map(String::as_str).collect();
	filter.add_globs(&ignores, Some(base))
}

#[derive(Debug)]
struct DirTourist {
	base: PathBuf,
	to_visit: Vec<PathBuf>,
	to_explicitly_watch: HashSet<PathBuf>,
	pub errors: Vec<std::io::Error>,
	filter: IgnoreFilter,
}

#[derive(Debug)]
enum Visit {
	Find(PathBuf),
	Skip,
	Done,
}

impl DirTourist {
	pub async fn new(
		base: &Path,
		ignore_files: &[IgnoreFile],
		watch_files: &[PathBuf],
	) -> Result<Self, Error> {
		let base = canonicalize(base).await?;
		trace!("create IgnoreFilterer for visiting directories");
		let mut filter = IgnoreFilter::new(&base, ignore_files)
			.await
			.map_err(|err| Error::new(ErrorKind::Other, err))?;

		add_vcs_ignores(&mut filter, &base).map_err(|err| Error::new(ErrorKind::Other, err))?;

		Ok(Self {
			to_visit: vec![base.clone()],
			base,
			to_explicitly_watch: watch_files.iter().cloned().collect(),
			errors: Vec::new(),
			filter,
		})
	}

	#[allow(clippy::future_not_send)]
	pub async fn next(&mut self) -> Visit {
		if let Some(path) = self.to_visit.pop() {
			self.visit_path(path).await
		} else {
			Visit::Done
		}
	}

	#[allow(clippy::future_not_send)]
	#[tracing::instrument(skip(self), level = "trace")]
	async fn visit_path(&mut self, path: PathBuf) -> Visit {
		// Directories below this one are only added to the list further down, so returning early
		// leaves them all out.
		if !self.filter.check_dir(&path) {
			trace!(?path, "path is ignored, skipping");
			return Visit::Skip;
		}

		// If explicitly watched paths were not specified, we can include any path
		//
		// If explicitly watched paths *were* specified, then to include the path, either:
		// - the path in question starts with an explicitly included path (/a/b starting with /a)
		// - the path in question is *above* the explicitly included path (/a is above /a/b)
		if self.to_explicitly_watch.is_empty()
			|| self
				.to_explicitly_watch
				.iter()
				.any(|p| path.starts_with(p) || p.starts_with(&path))
		{
			trace!(?path, ?self.to_explicitly_watch, "including path; it starts with one of the explicitly watched paths");
		} else {
			trace!(?path, ?self.to_explicitly_watch, "excluding path; it did not start with any of explicitly watched paths");
			return Visit::Skip;
		}

		let mut dir = match read_dir(&path).await {
			Ok(dir) => dir,
			Err(err) => {
				trace!("failed to read dir: {}", err);
				self.errors.push(err);
				return Visit::Skip;
			}
		};

		while let Some(entry) = match dir.next_entry().await {
			Ok(entry) => entry,
			Err(err) => {
				trace!("failed to read dir entries: {}", err);
				self.errors.push(err);
				return Visit::Skip;
			}
		} {
			let path = entry.path();
			let _span = trace_span!("dir_entry", ?path).entered();

			match entry.file_type().await {
				Ok(ft) => {
					if ft.is_dir() {
						// This directory's own ignore files aren't loaded yet, and may un-ignore the
						// path, so it's only checked against the filter once it's visited.
						trace!("found a dir, adding to list");
						self.to_visit.push(path);
					} else {
						trace!("not a dir");
					}
				}
				Err(err) => {
					trace!("failed to read filetype, skipping: {}", err);
					self.errors.push(err);
				}
			}
		}

		Visit::Find(path)
	}

	pub(crate) async fn add_file_to_filter(&mut self, file: &IgnoreFile, errors: &mut Vec<Error>) {
		if let Err(err) = self.filter.add_file(file).await {
			errors.push(Error::new(ErrorKind::Other, err));
		}
	}
}
