//! Reads the ignore files of systems other than Git.
//!
//! Every rule becomes a regular expression first, as these tools do it themselves. [`git`] then makes
//! patterns for Git out of that, so that they're matched in the same way as all others. A few rules
//! can't be translated, such as `core\.[0-9]+$`: these stay regular expressions.

use project_origins::ProjectType;
use regex_syntax::hir::Hir;
use tracing::warn;

mod classes;
mod git;
mod read;

/// Where a match has to end. It always starts with the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
	/// With the path.
	Path,
	/// Anywhere.
	Anywhere,
}

#[derive(Clone, Debug)]
struct Rule {
	/// As it's in the file.
	text: String,
	/// The regular expression, in the syntax of the `regex` crate, or why there is none.
	regex: Result<String, String>,
	end: End,
	/// Rules with a higher level win. The order in the file doesn't matter for any of the formats.
	level: u8,
	ignores: bool,
	/// Whether `.` is a byte, and not a character.
	is_bytes: bool,
}

impl Rule {
	fn whole(&self) -> Result<String, String> {
		let regex = self.regex.as_ref().map_err(Clone::clone)?;
		Ok(match self.end {
			End::Path => format!("^(?:{regex})$"),
			End::Anywhere => format!("^(?:{regex})"),
		})
	}

	fn parsed(&self) -> Result<Hir, String> {
		parse(&self.whole()?, self.is_bytes)
	}

	fn compiled(&self) -> Result<regex::bytes::Regex, String> {
		regex::bytes::RegexBuilder::new(&self.whole()?)
			.unicode(!self.is_bytes)
			.dot_matches_new_line(true)
			.build()
			.map_err(|error| error.to_string())
	}
}

fn parse(regex: &str, is_bytes: bool) -> Result<Hir, String> {
	regex_syntax::ParserBuilder::new()
		.utf8(false)
		.unicode(!is_bytes)
		.dot_matches_new_line(true)
		.build()
		.parse(regex)
		.map_err(|error| error.to_string())
}

/// How a rule is matched.
#[derive(Clone, Debug)]
pub enum Matcher {
	/// Lines of a `.gitignore`. The rule matches if any of them does.
	Git(Vec<String>),
	/// On the path relative to the project, with slashes.
	Regex(regex::bytes::Regex),
}

/// A rule that's ready to be used.
#[derive(Clone, Debug)]
pub struct Translated {
	/// As it's in the file.
	pub text: String,
	/// Whether it ignores what it matches, or is an exception.
	pub ignores: bool,
	pub matcher: Matcher,
}

/// Reads the ignore file of another system than Git. The last rule that matches wins.
///
/// Returns `None` if the files of this type are like those of Git. Rules that can't be used are left
/// out, with a warning.
pub fn translate(project_type: Option<ProjectType>, content: &[u8]) -> Option<Vec<Translated>> {
	let content = String::from_utf8_lossy(content);
	let mut rules = match project_type? {
		ProjectType::Mercurial => read::mercurial(&content),
		ProjectType::Bazaar => read::bazaar(&content),
		ProjectType::Darcs => read::darcs(&content),
		ProjectType::Fossil => read::fossil(&content),
		_ => return None,
	};
	rules.sort_by_key(|rule| rule.level);

	let translated = rules.into_iter().filter_map(|rule| {
		let matcher = match git::patterns(&rule) {
			Ok(patterns) => Matcher::Git(patterns),
			Err(_) => match rule.compiled() {
				Ok(regex) => Matcher::Regex(regex),
				Err(err) => {
					warn!(rule=%rule.text, %err, "leaving out an ignore rule which can't be read");
					return None;
				}
			},
		};
		Some(Translated {
			text: rule.text,
			ignores: rule.ignores,
			matcher,
		})
	});
	Some(translated.collect())
}

#[cfg(test)]
mod tests;
