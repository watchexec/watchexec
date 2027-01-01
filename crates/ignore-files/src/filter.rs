use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::Arc,
};

use futures::stream::{FuturesOrdered, StreamExt};
use gix_glob::{pattern, wildmatch, Pattern};
use project_origins::ProjectType;
use tokio::fs::{canonicalize, read};
use tracing::{trace, trace_span};

use crate::{
	formats::{translate, Matcher as Translation, Translated},
	simplify_path, Error, IgnoreFile,
};

/// A rule from an ignore file, or added with [`IgnoreFilter::add_globs()`].
#[derive(Clone, Debug)]
pub struct Glob {
	matcher: Matcher,
	/// What was in the file, if that wasn't for Git.
	text: Option<Box<str>>,
	is_whitelist: bool,
	from: Arc<Path>,
}

#[derive(Clone, Debug)]
enum Matcher {
	Git(Pattern),
	/// One rule of another system can need several patterns, or none if it can't match anything.
	Several(Box<[Pattern]>),
	Regex(regex::bytes::Regex),
}

impl PartialEq for Glob {
	fn eq(&self, other: &Self) -> bool {
		self.original() == other.original()
			&& self.is_whitelist == other.is_whitelist
			&& self.from == other.from
	}
}

impl Eq for Glob {}

impl Glob {
	/// The folder that the rule applies in.
	#[must_use]
	pub fn from(&self) -> &Path {
		&self.from
	}

	/// The rule as it could be written in an ignore file.
	///
	/// This can differ from what was in the file, for example in the escaping at the start. Rules from
	/// ignore files of other systems than Git are in the syntax of that system.
	#[must_use]
	pub fn original(&self) -> String {
		match (&self.text, &self.matcher) {
			(None, Matcher::Git(pattern)) => pattern.to_string(),
			(text, _) => text.as_deref().unwrap_or_default().into(),
		}
	}

	/// Whether the rule is an exception, which starts with a `!`.
	#[must_use]
	pub const fn is_whitelist(&self) -> bool {
		self.is_whitelist
	}

	/// Whether the rule is only for directories.
	#[must_use]
	pub fn is_only_dir(&self) -> bool {
		let is_only_dir = |pattern: &Pattern| pattern.mode.contains(pattern::Mode::MUST_BE_DIR);
		match &self.matcher {
			Matcher::Git(pattern) => is_only_dir(pattern),
			Matcher::Several(patterns) => !patterns.is_empty() && patterns.iter().all(is_only_dir),
			Matcher::Regex(_) => false,
		}
	}

	/// `path` is relative, with slashes, and its last name starts at `name`.
	fn is_match(&self, path: &[u8], name: Option<usize>, is_dir: bool) -> bool {
		let is_match = |pattern: &Pattern| {
			pattern.matches_repo_relative_path(
				path.into(),
				name,
				Some(is_dir),
				pattern::Case::Sensitive,
				wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
			)
		};
		match &self.matcher {
			Matcher::Git(pattern) => is_match(pattern),
			Matcher::Several(patterns) => patterns.iter().any(is_match),
			Matcher::Regex(regex) => regex.is_match(path),
		}
	}

	const fn as_match(&self) -> Match<'_> {
		if self.is_whitelist() {
			Match::Whitelist(self)
		} else {
			Match::Ignore(self)
		}
	}
}

/// What the rules say about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match<'a> {
	/// No rule matches.
	None,
	/// The path is ignored by this rule.
	Ignore(&'a Glob),
	/// The path is explicitly not ignored, by this rule.
	Whitelist(&'a Glob),
}

impl Match<'_> {
	/// Whether no rule matches.
	#[must_use]
	pub const fn is_none(&self) -> bool {
		matches!(self, Self::None)
	}

	/// Whether the path is ignored.
	#[must_use]
	pub const fn is_ignore(&self) -> bool {
		matches!(self, Self::Ignore(_))
	}

	/// Whether the path is explicitly not ignored.
	#[must_use]
	pub const fn is_whitelist(&self) -> bool {
		matches!(self, Self::Whitelist(_))
	}
}

/// The rules that apply in one folder.
#[derive(Clone)]
#[cfg_attr(feature = "full_debug", derive(Debug))]
struct Scope {
	/// What rules with a slash are relative to.
	base: PathBuf,
	/// The last one that matches wins.
	globs: Vec<Glob>,
}

#[cfg(not(feature = "full_debug"))]
impl std::fmt::Debug for Scope {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Scope")
			.field("base", &self.base)
			.field("globs", &self.globs.len())
			.finish()
	}
}

impl Scope {
	const fn new(base: PathBuf) -> Self {
		Self {
			base,
			globs: Vec::new(),
		}
	}

	/// Adds rules after the others, so that these take precedence.
	fn add(&mut self, applies_in: &Path, applies_to: Option<ProjectType>, content: &[u8]) {
		let from: Arc<Path> = applies_in.into();
		if let Some(rules) = translate(applies_to, content) {
			self.globs.extend(rules.into_iter().map(|rule| {
				trace!(?rule, "adding rule of another system");
				let Translated {
					text,
					ignores,
					matcher,
				} = rule;
				Glob {
					matcher: match matcher {
						Translation::Regex(regex) => Matcher::Regex(regex),
						Translation::Git(lines) => Matcher::Several(
							lines
								.iter()
								.filter_map(|line| {
									Pattern::from_bytes_without_negation(line.as_bytes())
								})
								.collect(),
						),
					},
					text: Some(text.into()),
					is_whitelist: !ignores,
					from: from.clone(),
				}
			}));
			return;
		}

		// Git doesn't have "precious" files, which are the other syntax that gix knows.
		let support_precious = false;
		self.globs
			.extend(
				gix_ignore::parse(content, support_precious).map(|(pattern, line, _)| {
					trace!(%line, ?pattern, "adding ignore line");
					Glob {
						is_whitelist: pattern.is_negative(),
						matcher: Matcher::Git(pattern),
						text: None,
						from: from.clone(),
					}
				}),
			);
	}

	/// `path` is relative to the base, with slashes.
	fn matched(&self, path: &[u8], is_dir: bool) -> Match<'_> {
		let name = path.iter().rposition(|byte| *byte == b'/').map(|at| at + 1);
		self.globs
			.iter()
			.rev()
			.find(|glob| glob.is_match(path, name, is_dir))
			.map_or(Match::None, Glob::as_match)
	}

	fn matched_path_or_any_parents(&self, mut path: &[u8], mut is_dir: bool) -> Match<'_> {
		loop {
			let matched = self.matched(path, is_dir);
			if !matched.is_none() {
				return matched;
			}
			let Some(end) = path.iter().rposition(|byte| *byte == b'/') else {
				return Match::None;
			};
			path = &path[..end];
			is_dir = true;
		}
	}
}

/// A mutable filter dedicated to ignore files and trees of ignore files.
///
/// This reads ignore files, and should be used for handling ignore files. It's created
/// with a project origin and a list of ignore files, and new ignore files can be added later
/// (unless [`finish`](IgnoreFilter::finish()) is called).
///
/// Files which [apply to](IgnoreFile::applies_to) Mercurial, Bazaar, Darcs, or Fossil are read as these
/// systems read them. All others are read as Git reads a `.gitignore`. There are no errors in the
/// syntax: a rule that doesn't make sense is a rule that doesn't match anything.
///
/// Files are read only when construction or a mutation method is called. The filter does not monitor
/// loaded files for edits or automatically discover new ignore files.
#[derive(Clone, Debug)]
pub struct IgnoreFilter {
	origin: PathBuf,
	/// For rules which apply everywhere. These with a slash are relative to the origin.
	global: Scope,
	scopes: HashMap<PathBuf, Scope>,
	finished: bool,
}

impl IgnoreFilter {
	/// Create a new empty filterer.
	///
	/// Prefer [`new()`](IgnoreFilter::new()) if you have ignore files ready to use.
	pub fn empty(origin: impl AsRef<Path>) -> Self {
		let requested_origin = origin.as_ref();
		let origin = std::path::absolute(requested_origin)
			.expect("failed to make empty ignore filter origin absolute");
		Self::with_origin(simplify_path(&origin))
	}

	fn with_origin(origin: PathBuf) -> Self {
		Self {
			global: Scope::new(origin.clone()),
			origin,
			scopes: HashMap::new(),
			finished: false,
		}
	}

	/// Read ignore files from disk and load them for filtering.
	///
	/// Files are read concurrently. Within the same scope, earlier files in the list take precedence
	/// over later ones, while lines within a file keep their usual order. Rules added afterwards with
	/// [`add_file()`](IgnoreFilter::add_file()) or [`add_globs()`](IgnoreFilter::add_globs())
	/// take precedence over these.
	///
	/// Use [`empty()`](IgnoreFilter::empty()) if you want an empty filterer,
	/// or to construct one outside an async environment.
	pub async fn new(origin: impl AsRef<Path> + Send, files: &[IgnoreFile]) -> Result<Self, Error> {
		let origin = origin.as_ref().to_owned();
		let origin = canonicalize(&origin)
			.await
			.map_err(move |err| Error::Canonicalize { path: origin, err })?;

		let origin = simplify_path(&origin);
		let _span = trace_span!("build_filterer", ?origin);

		trace!(files=%files.len(), "loading file contents");
		let (files_contents, errors): (Vec<_>, Vec<_>) = files
			.iter()
			.map(|file| async move { read_file(file).await.map(|content| (file, content)) })
			.collect::<FuturesOrdered<_>>()
			.collect::<Vec<_>>()
			.await
			.into_iter()
			.map(|res| match res {
				Ok(o) => (Some(o), None),
				Err(e) => (None, Some(e)),
			})
			.unzip();

		let errors: Vec<Error> = errors.into_iter().flatten().collect();
		if !errors.is_empty() {
			trace!("found {} errors", errors.len());
			return Err(Error::Multi(errors));
		}

		let mut filter = Self::with_origin(origin);

		// added in reverse, as the last matching rule wins
		for (file, content) in files_contents.into_iter().flatten().rev() {
			filter.add(file, &content);
		}

		let (ignores, allows) = filter.num_ignores();
		trace!(files=%files.len(), ?filter, %ignores, %allows, "ignore files loaded");

		Ok(filter)
	}

	/// Returns the number of ignores and allowlists loaded.
	#[must_use]
	pub fn num_ignores(&self) -> (u64, u64) {
		self.scopes
			.values()
			.chain([&self.global])
			.flat_map(|scope| &scope.globs)
			.fold((0, 0), |(ignores, allows), glob| {
				if glob.is_whitelist() {
					(ignores, allows + 1)
				} else {
					(ignores + 1, allows)
				}
			})
	}

	/// Makes it impossible to add new ignore files.
	///
	/// Methods that add rules do nothing after this.
	pub const fn finish(&mut self) {
		self.finished = true;
	}

	/// Reads and adds an ignore file, unless [`finish()`](IgnoreFilter::finish()) was called.
	///
	/// Does nothing silently otherwise.
	pub async fn add_file(&mut self, file: &IgnoreFile) -> Result<(), Error> {
		if !self.finished {
			let content = read_file(file).await?;
			self.add(file, &content);
		}

		Ok(())
	}

	/// Adds some globs manually, unless [`finish()`](IgnoreFilter::finish()) was called.
	///
	/// Each is read like a line of an ignore file. Does nothing silently otherwise.
	///
	/// This never fails at the moment.
	pub fn add_globs(&mut self, globs: &[&str], applies_in: Option<&PathBuf>) -> Result<(), Error> {
		if !self.finished {
			let virtual_ignore_file = IgnoreFile {
				path: "manual glob".into(),
				applies_in: applies_in.cloned(),
				applies_to: None,
			};
			self.add(&virtual_ignore_file, globs.join("\n").as_bytes());
		}

		Ok(())
	}

	fn add(&mut self, file: &IgnoreFile, content: &[u8]) {
		let _span = trace_span!("loading ignore file", ?file).entered();
		let everywhere = prefix(&self.origin);
		let applies_in = file
			.applies_in
			.as_ref()
			.map_or_else(|| everywhere.clone(), |path| simplify_path(path));

		let scope = if applies_in == everywhere {
			&mut self.global
		} else {
			self.scopes
				.entry(applies_in.clone())
				.or_insert_with(|| Scope::new(applies_in.clone()))
		};
		scope.add(&applies_in, file.applies_to, content);
	}

	fn match_path_in_scopes(&self, path: &Path, is_dir: bool, include_parents: bool) -> Match<'_> {
		if path.parent().is_none() {
			// No rule is about the root of the file system.
			return Match::None;
		}

		let in_origin = path.starts_with(&self.origin);
		let global =
			(prefix(path) == prefix(&self.origin) && path != self.origin).then_some(&self.global);
		// The scope of the path itself is left out, as ignores don't apply to their own root.
		let scopes = path
			.ancestors()
			.skip(1)
			.filter_map(|folder| self.scopes.get(folder))
			.chain(global);

		for scope in scopes {
			let relative = relative_with_slashes(&scope.base, path);
			let matched = if include_parents && in_origin {
				scope.matched_path_or_any_parents(&relative, is_dir)
			} else {
				scope.matched(&relative, is_dir)
			};
			trace!(?path, base=?scope.base, ?matched, "checked against the rules of a folder");
			if !matched.is_none() {
				return matched;
			}
		}

		Match::None
	}

	/// Match a particular path against the ignore set.
	#[must_use]
	pub fn match_path(&self, path: &Path, is_dir: bool) -> Match<'_> {
		let path = simplify_path(path);
		self.match_path_in_scopes(&path, is_dir, true)
	}

	/// Match a path using the same top-down ancestor semantics as a filesystem walk.
	///
	/// An ignored ancestor is returned before matches on its descendants. Therefore, a descendant
	/// negation cannot reopen a subtree that would already have been pruned. An explicit negation on
	/// the ancestor itself allows matching to continue below it. Paths outside the filter origin are
	/// matched exactly so project and global patterns are not applied to unrelated filesystem
	/// ancestors.
	#[must_use]
	pub fn match_path_or_ancestors(&self, path: &Path, is_dir: bool) -> Match<'_> {
		let path = simplify_path(path);
		let Ok(in_origin) = path.strip_prefix(&self.origin) else {
			return self.match_path_in_scopes(&path, is_dir, false);
		};
		let origin_level = in_origin.components().count();

		let scopes: Vec<_> = path
			.ancestors()
			.enumerate()
			.skip(1)
			.filter_map(|(level, folder)| Some((level, self.scopes.get(folder)?)))
			.chain([(origin_level, &self.global)])
			.map(|(level, scope)| (level, scope, relative_with_slashes(&scope.base, &path)))
			.collect();

		for level in (1..=origin_level).rev() {
			let matched = match_at_level(&scopes, level, true);
			if matched.is_ignore() {
				trace!(?path, level, ?matched, "ancestor is ignored");
				return matched;
			}
		}

		match_at_level(&scopes, 0, is_dir)
	}

	/// Check a particular folder path against the ignore set.
	///
	/// Returns `false` if the folder should be ignored.
	///
	/// Note that this is a slightly different implementation than watchexec's Filterer trait, as
	/// the latter handles events with multiple associated paths.
	pub fn check_dir(&self, path: &Path) -> bool {
		let _span = trace_span!("check_dir", ?path).entered();

		trace!("checking against ignore files");
		match self.match_path_or_ancestors(path, true) {
			Match::None => {
				trace!("no match (pass)");
				true
			}
			Match::Ignore(glob) => {
				trace!(?glob, "positive match (fail)");
				false
			}
			Match::Whitelist(glob) => {
				trace!(?glob, "negative match (pass)");
				true
			}
		}
	}
}

/// Match the ancestor which is `level` folders above a path.
///
/// The scopes are in order of precedence. Each is with its own level, and the path relative to it.
fn match_at_level<'a>(
	scopes: &[(usize, &'a Scope, Vec<u8>)],
	level: usize,
	is_dir: bool,
) -> Match<'a> {
	scopes
		.iter()
		.filter(|(scope_level, ..)| *scope_level > level)
		.map(|(_, scope, path)| {
			let ancestor = path.rsplitn(level + 1, |byte| *byte == b'/').last();
			scope.matched(ancestor.unwrap_or_default(), is_dir)
		})
		.find(|matched| !matched.is_none())
		.unwrap_or(Match::None)
}

async fn read_file(file: &IgnoreFile) -> Result<Vec<u8>, Error> {
	trace!(?file, "reading ignore file");
	read(&file.path).await.map_err(|err| Error::Read {
		file: file.path.clone(),
		err,
	})
}

/// The path from `base` to `path`, with slashes on every system.
///
/// If `path` isn't in `base`, nothing that is relative to `base` may match, only rules for names at
/// any depth. So there's something in front then that can't be in a path.
fn relative_with_slashes(base: &Path, path: &Path) -> Vec<u8> {
	let (start, relative) = path
		.strip_prefix(base)
		.map_or((Some(&b"\0"[..]), path), |relative| (None, relative));
	let names = relative
		.components()
		.filter_map(|component| match component {
			std::path::Component::Normal(name) => Some(name.as_encoded_bytes()),
			_ => None,
		});
	start
		.into_iter()
		.chain(names)
		.collect::<Vec<_>>()
		.join(&b'/')
}

/// Gets the root component of a given path.
///
/// This will be `/` on unix systems, or a Drive letter (`C:`, `D:`, etc)
fn prefix(path: &Path) -> PathBuf {
	match path.components().next() {
		Some(std::path::Component::Prefix(prefix)) => prefix.as_os_str().into(),
		_ => "/".into(),
	}
}

#[cfg(test)]
mod tests {
	use super::{IgnoreFilter, Match};

	#[test]
	fn matches_like_checking_each_ancestor_from_the_top() {
		let origin = std::env::current_dir().unwrap().join("origin");
		let mut filter = IgnoreFilter::empty(&origin);
		filter.add_globs(&["*.log", "/c", "b/a"], None).unwrap();
		for (folder, globs) in [
			("..", &["origin/b/y", "*.up"][..]),
			("", &["target/", "!kept.log", "a/b/c"]),
			("a", &["/x", "!/y", "c/"]),
			("a/b", &["!x", "/c/y"]),
		] {
			let folder = origin.join(folder);
			filter.add_globs(globs, Some(&folder)).unwrap();
		}

		let names = [
			"a", "b", "c", "x", "y", "target", "kept.log", "f.log", "f.up",
		];
		let mut paths = vec![origin.with_file_name("f.up"), origin.clone()];
		let mut parents = vec![origin.clone()];
		for _ in 0..4 {
			parents = parents
				.iter()
				.flat_map(|parent| names.map(|name| parent.join(name)))
				.collect();
			paths.extend_from_slice(&parents);
		}

		for path in &paths {
			for is_dir in [false, true] {
				let mut ancestors: Vec<_> = path.ancestors().skip(1).collect();
				ancestors.retain(|ancestor| ancestor.starts_with(&origin));
				let expected = ancestors
					.into_iter()
					.rev()
					.map(|ancestor| filter.match_path_in_scopes(ancestor, true, false))
					.find(Match::is_ignore)
					.unwrap_or_else(|| filter.match_path_in_scopes(path, is_dir, false));
				assert_eq!(
					filter.match_path_or_ancestors(path, is_dir),
					expected,
					"{path:?}"
				);
			}
		}
	}

	#[tokio::test]
	async fn handle_relative_paths() {
		let ignore = IgnoreFilter::new(".", &[]).await.unwrap();
		assert!(ignore.origin.is_absolute());
	}

	#[test]
	fn empty_normalises_relative_origin() {
		let ignore = IgnoreFilter::empty("relative/../origin");
		assert!(ignore.origin.is_absolute());
		assert_eq!(
			ignore.origin,
			std::env::current_dir().unwrap().join("origin")
		);
	}
}
