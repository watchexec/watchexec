//! From files to rules.

use tracing::warn;

use super::{
	classes::{glob_class, regex, Flavour},
	End, Rule,
};

fn rule(text: &str, regex: Result<String, String>, end: End) -> Rule {
	Rule {
		text: text.into(),
		regex,
		end,
		level: 0,
		ignores: true,
		is_bytes: false,
	}
}

fn literal(char: char) -> String {
	regex_syntax::escape(char.encode_utf8(&mut [0; 4]))
}

#[derive(Clone, Copy)]
enum Syntax {
	Regex,
	Glob,
	RootGlob,
	/// Other files, which aren't read here.
	Include,
}

pub fn mercurial(content: &str) -> Vec<Rule> {
	// The longer names have to come first.
	const PREFIXES: &[(&str, Syntax)] = &[
		("relre:", Syntax::Regex),
		("regexp:", Syntax::Regex),
		("re:", Syntax::Regex),
		("relglob:", Syntax::Glob),
		("glob:", Syntax::Glob),
		("rootglob:", Syntax::RootGlob),
		("include", Syntax::Include),
		("subinclude", Syntax::Include),
	];
	let mut rules = vec![];
	let mut current = Syntax::Regex;
	for line in content.split('\n') {
		let line = without_comment(line);
		let line = line.trim_end_matches([' ', '\t', '\r', '\x0b', '\x0c']);
		if line.is_empty() {
			continue;
		}
		if let Some(name) = line.strip_prefix("syntax:") {
			match name.trim() {
				"re" | "regexp" => current = Syntax::Regex,
				"glob" => current = Syntax::Glob,
				"rootglob" => current = Syntax::RootGlob,
				"include" | "subinclude" => current = Syntax::Include,
				_ => warn!(%line, "unknown syntax in a Mercurial ignore file"),
			}
			continue;
		}
		let found = PREFIXES
			.iter()
			.find_map(|(name, syntax)| Some((*syntax, line.strip_prefix(name)?)));
		let (syntax, pattern) = match found.unwrap_or((current, line)) {
			// Mercurial takes the name for a prefix even without a colon, and then it's this.
			(Syntax::Include, rest) if !rest.starts_with(':') && line.contains("include") => {
				(Syntax::RootGlob, line)
			}
			found => found,
		};
		let regex = match syntax {
			Syntax::Regex => {
				let (flags, pattern) = flags(pattern);
				// It's put in front of the rule before that is read, so `?a` is valid, and means `.*?a`.
				let start = if pattern.starts_with('^') { "" } else { ".*" };
				regex(&format!("{start}{pattern}"), Flavour::Python, true)
					.map(|pattern| format!("(?{flags}:{pattern})"))
			}
			// The rest is in the directory of this name.
			Syntax::Glob => Ok(format!("(?:.*/)?{}(?:/|$)", mercurial_glob(&tidy(pattern)))),
			Syntax::RootGlob => Ok(format!("{}(?:/|$)", mercurial_glob(&tidy(pattern)))),
			Syntax::Include => {
				warn!(%line, "including other Mercurial ignore files is not supported");
				continue;
			}
		};
		rules.push(Rule {
			is_bytes: true,
			..rule(line, regex, End::Anywhere)
		});
	}
	rules
}

/// A `#` starts a comment, unless there's an odd number of `\` before it.
fn without_comment(line: &str) -> String {
	let mut backslashes = 0;
	let mut end = line.len();
	for (at, char) in line.char_indices() {
		if char == '#' && backslashes % 2 == 0 {
			end = at;
			break;
		}
		backslashes = if char == '\\' { backslashes + 1 } else { 0 };
	}
	line[..end].replace("\\#", "#")
}

/// Flags at the start, such as in `(?i)thumbs`.
fn flags(pattern: &str) -> (&str, &str) {
	let found = pattern
		.strip_prefix("(?")
		.and_then(|rest| rest.split_once(')'));
	match found {
		Some((flags, rest))
			if !flags.is_empty() && flags.chars().all(|char| "aiLmsux".contains(char)) =>
		{
			(if flags.contains('i') { "i" } else { "" }, rest)
		}
		_ => ("", pattern),
	}
}

/// `build/` is `build`, and `./a//b` is `a/b`.
fn tidy(pattern: &str) -> String {
	let mut parts: Vec<&str> = vec![];
	for part in pattern.split('/') {
		match part {
			"" | "." => {}
			".." if parts.last().is_some_and(|last| *last != "..") => {
				parts.pop();
			}
			part => parts.push(part),
		}
	}
	// Paths never start with a slash, so then nothing matches.
	let start = if pattern.starts_with('/') { "/" } else { "" };
	if parts.is_empty() && start.is_empty() {
		".".into()
	} else {
		format!("{start}{}", parts.join("/"))
	}
}

fn mercurial_glob(pattern: &str) -> String {
	let all: Vec<char> = pattern.chars().collect();
	let mut result = String::new();
	let (mut at, mut open) = (0, 0);
	while let Some(&char) = all.get(at) {
		at += 1;
		match char {
			'*' if all[at..].starts_with(&['*', '/']) => {
				result += "(?:.*/)?";
				at += 2;
			}
			'*' if all.get(at) == Some(&'*') => {
				result += ".*";
				at += 1;
			}
			'*' => result += "[^/]*",
			'?' => result.push('.'),
			'[' => {
				// After a `!`, a `]` ends it.
				let from = at + usize::from(matches!(all.get(at), Some('!' | ']')));
				match all[from.min(all.len())..]
					.iter()
					.position(|char| *char == ']')
				{
					None => result += "\\[",
					Some(length) => {
						let negated = all[at] == '!';
						let inside = &all[at + usize::from(negated)..from + length];
						if inside.is_empty() {
							// An error in Mercurial.
							result.push('[');
						}
						result += &glob_class(inside, negated);
						at = from + length + 1;
					}
				}
			}
			'{' => {
				result += "(?:";
				open += 1;
			}
			'}' if open > 0 => {
				result.push(')');
				open -= 1;
			}
			',' if open > 0 => result.push('|'),
			'\\' => match all.get(at) {
				Some(&escaped) => {
					result += &literal(escaped);
					at += 1;
				}
				None => result += "\\\\",
			},
			other => result += &literal(other),
		}
	}
	result
}

pub fn bazaar(content: &str) -> Vec<Rule> {
	let lines = content.split('\n').map(|line| line.trim_end_matches('\r'));
	let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
	// Nothing is left of these.
	let lines = lines.filter(|line| {
		!line
			.trim_start_matches('!')
			.chars()
			.all(|char| "/\\".contains(char))
	});
	let rules = lines.map(|line| {
		// Exceptions, and exceptions to them.
		let (level, pattern) = match line.strip_prefix('!') {
			Some(rest) => rest.strip_prefix('!').map_or((1, rest), |rest| (2, rest)),
			None => (0, line),
		};
		let regex = if let Some(pattern) = pattern.strip_prefix("RE:") {
			let pattern = pattern.trim_end_matches('/');
			regex(pattern, Flavour::Python, false)
		} else {
			let pattern = pattern.replace('\\', "/");
			let pattern = pattern.trim_end_matches('/');
			Ok(if pattern.contains('/') {
				bazaar_glob(pattern)
			} else {
				format!("(?:.*/)?{}", bazaar_part(pattern, true))
			})
		};
		Rule {
			level,
			ignores: level != 1,
			..rule(line, regex, End::Path)
		}
	});
	rules.collect()
}

fn bazaar_glob(pattern: &str) -> String {
	// `./` and more slashes than needed don't mean anything.
	let mut parts: Vec<&str> = pattern.split('/').collect();
	let last = parts.pop().unwrap_or_default();
	parts.retain(|part| !part.is_empty() && *part != ".");
	let mut result = String::new();
	for part in parts {
		if part.len() > 1 && part.chars().all(|char| char == '*') {
			result += "(?:.*/)?";
		} else {
			result += &bazaar_part(part, false);
			result.push('/');
		}
	}
	result + &bazaar_part(last, false)
}

/// If it's only about a name, no class matches a slash.
fn bazaar_part(part: &str, is_name: bool) -> String {
	let all: Vec<char> = part.chars().collect();
	let mut result = String::new();
	let mut at = 0;
	while let Some(&char) = all.get(at) {
		at += 1;
		match char {
			'*' => {
				while all.get(at) == Some(&'*') {
					at += 1;
				}
				result += "[^/]*";
			}
			'?' => result += "[^/]",
			'[' => {
				let negated = matches!(all.get(at), Some('!' | '^'));
				let from = at + usize::from(negated);
				let closed = all
					.get(from + 1..)
					.and_then(|rest| rest.iter().position(|char| *char == ']'));
				match closed {
					Some(length) => {
						let mut inside = all[from..from + 1 + length].to_vec();
						inside.extend((negated && is_name).then_some('/'));
						result += &glob_class(&inside, negated);
						at = from + length + 2;
					}
					None => result += "\\[",
				}
			}
			other => result += &literal(other),
		}
	}
	result
}

pub fn darcs(content: &str) -> Vec<Rule> {
	let lines = content.split('\n').map(|line| line.trim_end_matches('\r'));
	let lines = lines.filter(|line| !line.trim().is_empty() && !line.starts_with('#'));
	// They can match anywhere.
	lines
		.map(|line| {
			let regex = regex(line, Flavour::Posix, false);
			rule(
				line,
				regex.map(|regex| format!(".*(?:{regex})")),
				End::Anywhere,
			)
		})
		.collect()
}

pub fn fossil(content: &str) -> Vec<Rule> {
	let mut rules = vec![];
	let content: Vec<&str> = content
		.split('\n')
		.filter(|line| !line.starts_with('#'))
		.collect();
	let content = content.join("\n");
	let is_between = |char: char| char == ',' || char.is_ascii_whitespace();
	let mut rest = content.trim_start_matches(is_between);
	while let Some(first) = rest.chars().next() {
		let pattern;
		if matches!(first, '\'' | '"') {
			let inside = &rest[1..];
			(pattern, rest) = inside.split_once(first).unwrap_or((inside, ""));
		} else {
			(pattern, rest) = rest.split_at(rest.find(is_between).unwrap_or(rest.len()));
		}
		rest = rest.trim_start_matches(is_between);
		rules.push(rule(pattern, Ok(fossil_glob(pattern)), End::Path));
	}
	rules
}

fn fossil_glob(pattern: &str) -> String {
	let all: Vec<char> = pattern.chars().collect();
	let mut result = String::new();
	let mut at = 0;
	while let Some(&char) = all.get(at) {
		at += 1;
		match char {
			'*' => result += ".*",
			'?' => result.push('.'),
			'[' => {
				let negated = all.get(at) == Some(&'^');
				let from = at + usize::from(negated);
				let closed = all
					.get(from + 1..)
					.and_then(|rest| rest.iter().position(|char| *char == ']'));
				// Without an end, it doesn't match anything.
				let Some(length) = closed else {
					return "[^\\s\\S]".into();
				};
				result += &glob_class(&all[from..from + 1 + length], negated);
				at = from + length + 2;
			}
			other => result += &literal(other),
		}
	}
	result
}
