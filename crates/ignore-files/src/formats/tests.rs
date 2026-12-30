use super::*;

/// The patterns for Git, or the regular expression.
fn translated(project_type: ProjectType, content: &str) -> Vec<Vec<String>> {
	translate(Some(project_type), content.as_bytes())
		.unwrap()
		.into_iter()
		.map(|rule| match rule.matcher {
			Matcher::Git(patterns) => patterns,
			Matcher::Regex(regex) => vec![format!("regex {regex}")],
		})
		.collect()
}

#[test]
fn mercurial() {
	let content = [
		"\\.pyc$ # compiled",
		"^build/",
		"(^|/)tags$",
		"^\\.mozconfig",
		"^a.*b$",
		"^sift[0-9]*/",
		"^doc/(?!keep)",
		"syntax: glob",
		"*.{o,obj}",
		"doc/_build/",
		"rootglob:/x",
		"re:~$",
		"\\#*\\#",
		"syntax: nonsense",
		"subinclude:other",
		"é?",
		"re:?x$",
	]
	.join("\n");
	assert_eq!(
		translated(ProjectType::Mercurial, &content),
		[
			vec!["*.pyc"],
			vec!["/build/"],
			vec!["tags"],
			vec!["/.mozconfig*"],
			vec!["/a*/**/*b", "/a*b"],
			vec!["regex ^(?:(?:^sift[0-9]*/))"],
			vec!["*.o", "*.obj"],
			vec!["**/doc/_build"],
			vec![],
			vec!["*~"],
			vec!["**/#*#"],
			vec!["regex ^(?:(?:.*/)?é.(?:/|$))"],
			vec!["*x"],
		]
	);
}

#[test]
fn bazaar() {
	let content =
		"# comment\n./tags\n*.py[co]\n!keep.o\ndoc/**/*.html/\n!!very.o\nRE:lib/.*\\.o\r\na?b\n";
	assert_eq!(
		translated(ProjectType::Bazaar, content),
		[
			vec!["/tags"],
			vec!["*.py[co]"],
			vec!["/doc/**/*.html"],
			vec!["/lib/**/*.o"],
			// In Git's patterns, this wouldn't match `aéb`.
			vec!["regex ^(?:(?:.*/)?a[^/]b)$"],
			// Whatever the order in the file.
			vec!["keep.o"],
			vec!["very.o"],
		]
	);
	let rules = translate(Some(ProjectType::Bazaar), content.as_bytes()).unwrap();
	let exceptions: Vec<_> = rules.iter().filter(|rule| !rule.ignores).collect();
	assert_eq!(exceptions.len(), 1);
	assert_eq!(exceptions[0].text, "!keep.o");
}

#[test]
fn darcs() {
	assert_eq!(
		translated(
			ProjectType::Darcs,
			"# comment\n(^|/)CVS($|/)\n~$\n\\.[[:digit:]]+$\n(\n"
		),
		[
			vec!["CVS"],
			vec!["*~"],
			vec!["regex ^(?:.*(?:\\.[[:digit:]]+$))"]
		]
	);
}

#[test]
fn fossil() {
	assert_eq!(
		translated(
			ProjectType::Fossil,
			"*.o, 'a b'\n# comment\nsrc/*.c \"x,y\"\n[^a]*\n"
		),
		[
			vec!["*.o"],
			vec!["/a\\ b"],
			vec!["/src/**/*.c"],
			vec!["/x,y"],
			vec!["regex ^(?:[^a].*)$"],
		]
	);
}

#[test]
fn a_question_mark_is_a_character() {
	let patterns = |content| translated(ProjectType::Bazaar, content).remove(0);
	assert_eq!(patterns("a?*b"), ["a?*b"]);
	// In Git's patterns, these would match `é`.
	assert!(patterns("??")[0].starts_with("regex "));
	assert!(patterns("?*?")[0].starts_with("regex "));
}

#[test]
fn rules_that_are_not_valid_are_left_out() {
	// The parentheses only match those that the rule is put in.
	assert!(translated(ProjectType::Mercurial, ")|(").is_empty());
	assert!(translated(ProjectType::Bazaar, "RE:)|(").is_empty());
	assert!(translated(ProjectType::Darcs, ")|(").is_empty());
	// This is for `syntax: glob`. Otherwise it's `.**.o`.
	assert!(translated(ProjectType::Mercurial, "*.o").is_empty());
	for rule in ["a++", "a{2}*", "a*?+", "[a]*{2}"] {
		assert!(
			translated(ProjectType::Mercurial, rule).is_empty(),
			"{rule}"
		);
	}
	for rule in ["a*?", "a\\++", "[+*]+", "(a*)*", "a+{", "a?b*"] {
		assert!(
			!translated(ProjectType::Mercurial, rule).is_empty(),
			"{rule}"
		);
	}
}

#[test]
fn long_repetitions_are_not_translated() {
	let start = std::time::Instant::now();
	let regex = &translated(ProjectType::Mercurial, "a{10000}")[0][0];
	assert!(regex.starts_with("regex "), "{regex}");
	// This is more than the regex crate takes.
	assert!(translated(ProjectType::Mercurial, "(a{10000}){10000}").is_empty());
	assert!(start.elapsed().as_secs() < 5);
}

#[test]
fn others_are_like_git() {
	for project_type in [None, Some(ProjectType::Git), Some(ProjectType::Cargo)] {
		assert!(translate(project_type, b"*.o").is_none());
	}
}
