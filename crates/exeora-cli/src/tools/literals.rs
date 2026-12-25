//! The literals a line must contain before a grep pattern can match on it.
//!
//! This only decides which lines the regex runs on, so it may ask for too
//! little but never for too much: a literal the JavaScript pattern does not
//! need would hide matches without a word. Anything read differently by
//! JavaScript and by `regex-syntax`, whose parser is used here, asks for
//! nothing.

use super::files::escapes_agree;
use regex_syntax::ast::{Ast, GroupKind, RepetitionKind, RepetitionRange, parse::Parser};
use std::{cmp::Reverse, slice};

/// Literals of which a line needs at least one.
pub(super) type AnyOf = Vec<String>;

/// Scanning for a fifth literal costs more than the lines it would rule out.
const MAX_REQUIRED: usize = 4;
/// Alternatives past which the automaton is not worth building for one call.
const MAX_ALTERNATIVES: usize = 64;

/**
 * What a line needs for `pattern` to match on it: something from every set.
 * Empty when nothing can be proven.
 *
 * It reads the syntax tree and not the simplified `Hir`, which turns a class
 * into a literal when Rust sees one character in it. JavaScript may see more:
 * its `\D` and `\W` are wider, and so is its `\s`. Here a class, like every
 * assertion, asks for nothing.
 */
pub(super) fn required(pattern: &str, case_insensitive: bool) -> Vec<AnyOf> {
    if !escapes_agree(pattern) || !brackets_agree(pattern) {
        return Vec::new();
    }
    let Ok(ast) = Parser::new().parse(pattern) else {
        return Vec::new();
    };
    let mut sets = Vec::new();
    collect(&ast, case_insensitive, &mut sets);
    sets.sort_by(|a, b| weight(b).cmp(&weight(a)).then_with(|| a.cmp(b)));
    sets.dedup();
    sets.truncate(MAX_REQUIRED);
    sets
}

fn collect(ast: &Ast, case_insensitive: bool, sets: &mut Vec<AnyOf>) {
    match ast {
        Ast::Literal(_) => collect_concat(slice::from_ref(ast), case_insensitive, sets),
        Ast::Concat(concat) => collect_concat(&concat.asts, case_insensitive, sets),
        // `(?i:...)` changes how its literals compare, so they are left out.
        Ast::Group(group) => match &group.kind {
            GroupKind::NonCapturing(flags) if !flags.items.is_empty() => {}
            _ => collect(&group.ast, case_insensitive, sets),
        },
        Ast::Repetition(repetition) if at_least_once(&repetition.op.kind) => {
            collect(&repetition.ast, case_insensitive, sets);
        }
        // Every branch has to offer a set, and a line needs one of any of them.
        Ast::Alternation(alternation) => {
            let mut any = AnyOf::new();
            for branch in &alternation.asts {
                let mut offered = Vec::new();
                collect(branch, case_insensitive, &mut offered);
                let Some(best) = offered.into_iter().max_by_key(weight) else {
                    return;
                };
                any.extend(best);
            }
            if any.len() <= MAX_ALTERNATIVES {
                sets.push(any);
            }
        }
        _ => {}
    }
}

/// Neighbouring characters make one literal; anything else ends it.
fn collect_concat(parts: &[Ast], case_insensitive: bool, sets: &mut Vec<AnyOf>) {
    let mut run = String::new();
    for part in parts {
        if let Ast::Literal(literal) = part
            && comparable(literal.c, case_insensitive)
        {
            run.push(literal.c);
            continue;
        }
        if !run.is_empty() {
            sets.push(vec![std::mem::take(&mut run)]);
        }
        if !matches!(part, Ast::Literal(_)) {
            collect(part, case_insensitive, sets);
        }
    }
    if !run.is_empty() {
        sets.push(vec![run]);
    }
}

/**
 * Whether the bytes of a matching line show this character as it is written.
 *
 * A line that is not UTF-8 is matched with U+FFFD where its bytes are invalid,
 * and that character is not in the file. Ignoring case, the filter folds ASCII
 * only, so any other character is left out, and so are the two letters that
 * `regress`, unlike JavaScript, also finds outside ASCII: it takes a dotless i
 * (U+0131) for an `i` and a long s (U+017F) for an `s`.
 */
fn comparable(character: char, case_insensitive: bool) -> bool {
    if case_insensitive {
        character.is_ascii() && !matches!(character, 'i' | 'I' | 's' | 'S')
    } else {
        character != char::REPLACEMENT_CHARACTER
    }
}

fn at_least_once(kind: &RepetitionKind) -> bool {
    match kind {
        RepetitionKind::ZeroOrOne | RepetitionKind::ZeroOrMore => false,
        RepetitionKind::OneOrMore => true,
        RepetitionKind::Range(
            RepetitionRange::Exactly(min)
            | RepetitionRange::AtLeast(min)
            | RepetitionRange::Bounded(min, _),
        ) => *min > 0,
    }
}

/// Orders sets by how few lines they are likely to let through.
fn weight(set: &AnyOf) -> (usize, Reverse<usize>) {
    let shortest = set.iter().map(String::len).min().unwrap_or(0);
    (shortest, Reverse(set.len()))
}

/**
 * Whether both parsers end every bracket class at the same place.
 *
 * JavaScript reads `[]` as a class without characters, `[^]` as any character
 * and a `[` inside a class as itself. Rust reads the first two as a class that
 * starts with `]`, and the last as a nested class, so in `[a[b]|c]d` it does
 * not see the alternation.
 */
fn brackets_agree(pattern: &str) -> bool {
    let mut characters = pattern.chars().peekable();
    let mut inside = false;
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                characters.next();
            }
            '[' if inside => return false,
            '[' => {
                inside = true;
                characters.next_if_eq(&'^');
                if characters.peek() == Some(&']') {
                    return false;
                }
            }
            ']' => inside = false,
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sets(pattern: &str) -> Vec<Vec<String>> {
        required(pattern, false)
    }

    #[test]
    fn asks_for_every_literal_a_match_contains() {
        for (pattern, expected) in [
            (r".*BeaconError", &[&["BeaconError"][..]][..]),
            (r"^\s*export class Quantum", &[&["export class Quantum"]]),
            (r"const \w+Beacon", &[&["Beacon"], &["const "]]),
            (r"(?:\w+\.)+quantum\(", &[&["quantum("], &["."]]),
            (r"(class|interface) \w+", &[&["class", "interface"], &[" "]]),
            (r"const\s\w+Err|class\s\w+", &[&["const", "class"]]),
            (r"Er{2,}or", &[&["or"], &["E"], &["r"]]),
            (r"(?<name>foo)\b", &[&["foo"]]),
            (r"[Ee]rror", &[&["rror"]]),
            (r"[\[(]x", &[&["x"]]),
            (r"a.a.a", &[&["a"]]),
        ] {
            assert_eq!(sets(pattern), expected, "{pattern}");
        }
    }

    #[test]
    fn asks_for_nothing_a_match_can_do_without() {
        for pattern in [
            "",
            "x*",
            "foo|",
            "(|foo)",
            "(foo)?",
            "(?:foo){0,3}",
            "(?:foo){0}",
            r"foo|\w+",
            r"[A-Z]{3}[0-9]{4}",
            // One character to Rust, more of them to JavaScript.
            "[x]",
            // Not the same class to both.
            "[a[b]|c]Error",
            "[]|a]Error",
            "[^]|a]Error",
            // Only JavaScript has these, or flags the filter does not follow.
            "(?=foo)foo",
            "(?<!x)foo",
            r"(foo)\1",
            "(?i:foo)",
            "\u{fffd}",
        ] {
            assert_eq!(sets(pattern), Vec::<AnyOf>::new(), "{pattern}");
        }
        assert_eq!(sets("a?b"), [["b"]]);
        assert_eq!(sets("bad \u{fffd}foo"), [["bad "], ["foo"]]);
    }

    #[test]
    fn ignoring_case_leaves_out_what_is_not_ascii() {
        assert_eq!(required("café au", false), [["café au"]]);
        assert_eq!(required("café au", true), [[" au"], ["caf"]]);
        assert_eq!(required("Beacon class", true), [["Beacon cla"]]);
        assert!(required("é", true).is_empty());
    }

    #[test]
    fn nothing_outside_ascii_folds_onto_a_character_it_asks_for() {
        let foldable = (0x80..=0x10_ffff)
            .filter_map(char::from_u32)
            .filter(|c| !c.to_lowercase().eq([*c]) || !c.to_uppercase().eq([*c]))
            .collect::<String>();
        assert!(foldable.contains('\u{212a}'), "the Kelvin sign is there");
        for character in '\0'..='\x7f' {
            let regex = regress::Regex::with_flags(&format!(r"\x{:02x}", character as u32), "i");
            if regex.unwrap().find(&foldable).is_some() {
                assert!(!comparable(character, true), "{character:?}");
            }
        }
    }
}
