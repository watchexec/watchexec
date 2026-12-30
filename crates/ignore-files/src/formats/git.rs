//! Tries to say the same as a regular expression with patterns for Git.
//!
//! One rule can need several patterns, as nothing in Git's syntax can match a slash and other characters: `a.*b`
//! is `/a*b` and `/a*/**/*b`. Some rules can't be translated at all, such as `[0-9]+`.
use regex_syntax::hir::{Class, Hir, HirKind, Look};

use super::{End, Rule};

/// More than this isn't useful any more.
const MOST: usize = 256;

/// More than this in all alternatives isn't useful either, as paths aren't that long. Without a limit,
/// `a{100000}` would take very long.
const MOST_PIECES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Piece {
	Byte(u8),
	/// Anything but a slash.
	One,
	/// Ranges, without a slash.
	Class(Vec<(u8, u8)>),
	/// Any number of anything but a slash.
	Star,
	/// Any number of anything.
	Everything,
	/// The start or the end of the path.
	Start,
	Stop,
}
use Piece::{Byte, Everything, One, Star, Start};

type Pieces = Vec<Piece>;

/// The patterns, or why there are none.
pub fn patterns(rule: &Rule) -> Result<Vec<String>, &'static str> {
	let mut parsed = rule.parsed().map_err(|_| "not valid")?;
	if rule.end == End::Anywhere {
		parsed = without_tail(parsed);
	}
	let mut result = vec![];
	for pieces in alternatives(&parsed)? {
		if let Some(pieces) = in_place(&pieces, rule.end == End::Anywhere) {
			if !rule.is_bytes && counts_characters(&pieces) {
				return Err("characters of several bytes");
			}
			result.extend(written(&pieces)?);
		}
	}
	result.sort_by_key(|pattern| (pattern.len(), pattern.clone()));
	result.dedup();
	shorten(&mut result);
	if result.len() > MOST {
		Err("too many")
	} else {
		Ok(result)
	}
}

/// If a match can end anywhere, `config*` is as good as `confi`.
fn without_tail(hir: Hir) -> Hir {
	match hir.into_kind() {
		HirKind::Concat(mut all) => {
			if let Some(last) = all.pop() {
				all.push(without_tail(last));
			}
			Hir::concat(all)
		}
		HirKind::Alternation(all) => Hir::alternation(all.into_iter().map(without_tail).collect()),
		HirKind::Capture(capture) => without_tail(*capture.sub),
		HirKind::Repetition(mut repetition) => {
			repetition.max = Some(repetition.min);
			Hir::repetition(repetition)
		}
		HirKind::Empty => Hir::empty(),
		HirKind::Literal(literal) => Hir::literal(literal.0),
		HirKind::Class(class) => Hir::class(class),
		HirKind::Look(look) => Hir::look(look),
	}
}

fn alternatives(hir: &Hir) -> Result<Vec<Pieces>, &'static str> {
	Ok(match hir.kind() {
		HirKind::Empty => vec![vec![]],
		HirKind::Literal(literal) => vec![literal.0.iter().map(|byte| Byte(*byte)).collect()],
		HirKind::Class(class) => one_of(class)?
			.into_iter()
			.map(|piece| vec![piece])
			.collect(),
		HirKind::Look(Look::Start) => vec![vec![Start]],
		HirKind::Look(Look::End) => vec![vec![Piece::Stop]],
		HirKind::Look(_) => return Err("the edge of a word"),
		HirKind::Capture(capture) => alternatives(&capture.sub)?,
		HirKind::Alternation(all) => {
			let mut result = vec![];
			for one in all {
				result.extend(alternatives(one)?);
			}
			limited(result)?
		}
		HirKind::Concat(all) => {
			let mut result = vec![vec![]];
			for one in all {
				result = joined(&result, &alternatives(one)?)?;
			}
			result
		}
		HirKind::Repetition(repetition) => {
			let one = alternatives(&repetition.sub)?;
			let mut result = vec![vec![]];
			for _ in 0..repetition.min {
				result = joined(&result, &one)?;
			}
			let has = |piece: &Piece| {
				one.iter()
					.any(|pieces| pieces.as_slice() == std::slice::from_ref(piece))
			};
			match repetition.max {
				None if has(&One) && has(&Byte(b'/')) => joined(&result, &[vec![Everything]])?,
				None if has(&One) => joined(&result, &[vec![Star]])?,
				// There are never two next to each other.
				None if one == [[Byte(b'/')]] => joined(&result, &[vec![], vec![Byte(b'/')]])?,
				None => return Err("repeats something"),
				Some(max) => {
					let mut more = result.clone();
					for _ in repetition.min..max {
						more = joined(&more, &one)?;
						result.extend(more.clone());
						result = limited(result)?;
					}
					result
				}
			}
		}
	})
}

fn limited(all: Vec<Pieces>) -> Result<Vec<Pieces>, &'static str> {
	if all.len() > MOST {
		Err("too many")
	} else {
		Ok(all)
	}
}

fn joined(first: &[Pieces], second: &[Pieces]) -> Result<Vec<Pieces>, &'static str> {
	if first.len() * second.len() > MOST {
		return Err("too many");
	}
	let joined = first.iter().flat_map(|first| {
		second
			.iter()
			.map(move |second| [first.as_slice(), second].concat())
	});
	let joined: Vec<Pieces> = joined.collect();
	if joined.iter().map(Vec::len).sum::<usize>() > MOST_PIECES {
		Err("too long")
	} else {
		Ok(joined)
	}
}

/// A class, with the slash apart.
fn one_of(class: &Class) -> Result<Vec<Piece>, &'static str> {
	let ranges: Vec<(u32, u32)> = match class {
		Class::Bytes(class) => class
			.iter()
			.map(|range| (range.start().into(), range.end().into()))
			.collect(),
		Class::Unicode(class) => class
			.iter()
			.map(|range| (range.start().into(), range.end().into()))
			.collect(),
	};
	let has = |byte: u8| {
		ranges
			.iter()
			.any(|(from, to)| (*from..=*to).contains(&byte.into()))
	};
	let highest = ranges.last().map_or(0, |range| range.1);
	if matches!(class, Class::Unicode(_)) && highest > 0x7f && highest < 0x10_ffff {
		return Err("characters of several bytes");
	}
	let mut pieces = vec![];
	if has(b'/') {
		pieces.push(Byte(b'/'));
	}
	let mut rest = vec![];
	for byte in (1..=255_u8).filter(|byte| *byte != b'/' && has(*byte)) {
		match rest.last_mut() {
			Some((_, to)) if *to + 1 == byte => *to = byte,
			_ => rest.push((byte, byte)),
		}
	}
	match rest.as_slice() {
		[] => {}
		[(1, 46), (48, 255)] => pieces.push(One),
		[(from, to)] if from == to => pieces.push(Byte(*from)),
		_ => pieces.push(Piece::Class(rest)),
	}
	Ok(pieces)
}

/// Whether it matters that a `?` is one byte for Git, and not one character.
///
/// It doesn't for a single `?` next to a `*`: together they're at least one of either. With two, such as
/// in `?*?`, one character of two bytes would be enough.
fn counts_characters(pieces: &[Piece]) -> bool {
	let is_wide = |piece: &Piece| match piece {
		Piece::Class(ranges) => ranges.last().is_some_and(|range| range.1 > 0x7f),
		_ => false,
	};
	let is_wildcard = |piece: &Piece| matches!(piece, One | Star | Everything);
	pieces.iter().any(is_wide)
		|| pieces.split(|piece| !is_wildcard(piece)).any(|run| {
			match run.iter().filter(|piece| **piece == One).count() {
				0 => false,
				1 => run.len() == 1,
				_ => true,
			}
		})
}

/// Resolves the start and the end, and leaves out what no path can match.
fn in_place(pieces: &[Piece], is_open: bool) -> Option<Pieces> {
	let is_nothing = |piece: &Piece| matches!(piece, Star | Everything | Start | Piece::Stop);
	let from = pieces
		.iter()
		.rposition(|piece| *piece == Start)
		.map_or(0, |at| at + 1);
	let to = pieces.iter().position(|piece| *piece == Piece::Stop);
	let end = to.unwrap_or(pieces.len());
	if !pieces[..from].iter().all(is_nothing) || !pieces[end..].iter().all(is_nothing) || from > end
	{
		return None;
	}
	let mut result: Pieces = vec![];
	for piece in &pieces[from..end] {
		match (result.last(), piece) {
			(Some(Star | Everything), Star) | (Some(Everything), Everything) => {}
			(Some(Star), Everything) => *result.last_mut()? = Everything,
			(Some(Byte(b'/')) | None, Byte(b'/')) => return None,
			_ => result.push(piece.clone()),
		}
	}
	if to.is_none() && is_open {
		match result.last() {
			Some(Star | Everything) => {}
			// All that is in the directory.
			_ => result.push(Star),
		}
	}
	// What is in an ignored directory is ignored as well.
	if result.last() == Some(&Everything) {
		*result.last_mut()? = Star;
	}
	(!matches!(result.last(), None | Some(Byte(b'/')))).then_some(result)
}

/// Each `Everything` stays in one name, or doesn't. `**` can only stand for whole names.
fn written(pieces: &[Piece]) -> Result<Vec<String>, &'static str> {
	let mut all = vec![String::from("/")];
	for (at, piece) in pieces.iter().enumerate() {
		let before = at.checked_sub(1).map(|at| &pieces[at]);
		let after = pieces.get(at + 1);
		let starts_name = matches!(before, None | Some(Byte(b'/')));
		let mut more = vec![];
		for text in &mut all {
			match piece {
				Byte(byte) if !byte.is_ascii() => return Err("not ASCII"),
				Byte(byte) => {
					if b"*?[\\ ".contains(byte) {
						text.push('\\');
					}
					text.push(char::from(*byte));
				}
				One => text.push('?'),
				Star => text.push('*'),
				Piece::Class(ranges) => *text += &class(ranges).ok_or("not ASCII")?,
				Everything if starts_name => *text += "**/*",
				// The slash after it follows by itself.
				Everything if after == Some(&Byte(b'/')) => *text += "*/**",
				Everything => {
					more.push(format!("{text}*/**/*"));
					text.push('*');
				}
				Start | Piece::Stop => unreachable!("they are resolved"),
			}
		}
		all.extend(more);
		if all.len() > MOST {
			return Err("too many");
		}
	}
	Ok(all)
}

fn class(ranges: &[(u8, u8)]) -> Option<String> {
	let negated = ranges.first().is_some_and(|range| range.0 == 1)
		&& ranges.last().is_some_and(|range| range.1 == 255);
	let mut turned = vec![];
	if negated {
		let mut from = 1;
		for (start, end) in ranges {
			if *start > from {
				turned.push((from, start - 1));
			}
			from = end.saturating_add(1);
		}
	}
	let mut result = String::from(if negated { "[!" } else { "[" });
	for (from, to) in if negated { &turned } else { ranges } {
		if !to.is_ascii() {
			// It would be two bytes.
			return None;
		}
		for (byte, sign) in [(from, ""), (to, "-")] {
			if sign.is_empty() || from != to {
				result += sign;
				if byte.is_ascii_punctuation() {
					result.push('\\');
				}
				result.push(char::from(*byte));
			}
		}
	}
	Some(result + "]")
}

/// Only so that people can read them: `/a` and `/**/*/a` are `a`.
fn shorten(patterns: &mut Vec<String>) {
	let all = patterns.clone();
	for pattern in patterns.iter_mut() {
		// With `a/b`, `a/**/*/b` is `a/**/b`.
		if all.contains(&pattern.replacen("/**/*/", "/", 1)) {
			*pattern = pattern.replacen("/**/*/", "/**/", 1);
		}
	}
	let deep: Vec<String> = patterns
		.iter()
		.filter(|pattern| pattern.contains("/**/"))
		.map(|pattern| pattern.replacen("/**/", "/", 1))
		.collect();
	patterns.retain(|pattern| !deep.contains(pattern));
	// `/a/*` says nothing more than `/a`.
	let all = patterns.clone();
	patterns.retain(|pattern| {
		!pattern
			.strip_suffix("/*")
			.is_some_and(|above| all.iter().any(|other| other == above))
	});
	for pattern in patterns.iter_mut() {
		if let Some(rest) = pattern.strip_prefix("/**/") {
			// At the start, these mean something else.
			let is_name = !rest.contains('/') && !rest.starts_with(['!', '#']);
			*pattern = if is_name {
				rest.into()
			} else {
				pattern[1..].into()
			};
		}
		if let Some(rest) = pattern.strip_suffix("/*") {
			if rest.len() > 1 && !rest.ends_with("**") {
				let slash = if rest.contains('/') { "" } else { "/" };
				*pattern = format!("{slash}{rest}/");
			}
		}
	}
	patterns.sort();
	patterns.dedup();
}
