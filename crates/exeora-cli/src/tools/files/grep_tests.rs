//! The literals grep looks for must change what it skips, never what it finds.
//!
//! Each pattern here, written by hand or generated, searches the same files
//! twice: as `grep` does, and with the searcher handing every line to the
//! regex, which is how it was before.

use super::{
    CancellationToken, ErrorCode, LineMatchKind, Match, Matcher, NoCaptures, NoError,
    RegressMatcher, WalkEntry, grep, search_path, searcher,
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tempfile::TempDir;

const PATTERNS: &[&str] = &[
    r"\w+Error",
    r"\bfooError\b",
    r"^\s*export",
    r"^export",
    r"^\s*(export\s+)?function",
    r"(class|interface) \w+",
    r"await\s+fetch",
    r"\.then\(",
    r".*Error.*Error",
    r"foo.*bar",
    r"\s+fetch",
    r"[A-Z]{3}[0-9]{4}",
    r"[A-Z]{3}_[0-9]{4}",
    r"(TODO|FIXME)",
    r"(?:foo|Bar)Error",
    r"(foo)?Error",
    r"Er{2,}or",
    r"a?b",
    r"x*",
    r"^$",
    r"\r$",
    r"\n",
    r"[^a-z]foo",
    r"(?=foo)foo",
    r"(?<!x)Error",
    r"(\w)\1",
    r"caf\xe9",
    "caf\u{e9}",
    r"\u00e9",
    r"[[]a]",
    r"[a[b]c]",
    r"foo|",
    r"(|foo)Error",
    r"Error$",
    r"^const.*;$",
    r"\Bar",
    r"\<foo",
    r".",
    r"fetch\s?\(",
    r"(?:\w+\.)+bar",
    r"(?i:foo)error",
    r"\ufffd",
    r"bad .* foo",
    r"foo\nclass",
    r"const\s\w+Error|class\s\w+Error",
    // Where Rust and JavaScript end a class at different places.
    r".*[]|foo]bar",
    r".*[^]|foo]bar",
    r".*[a[b]|c]Error",
    // What a line shows that its file does not, and the other way round.
    "bad \u{fffd}",
    r"\w*\u212a",
    r"\w*\u017f",
    r"\w+k",
    r"\s\w+foo",
    r"\w+(?:Error)?$",
];

const SAMPLE: &str = "\u{feff}export class fooError extends Error {}\n\
    \texport function foo() { return bar; }\r\n\
    const data = await  fetch (url).then(done);\r\n\
    export default interface Named\n\
    // TODO: ABC1234 and ABC_1234 FIXME\n\
    xError Errror eror BarError\n\
    a.b.bar.fooerror\n\
    caf\u{e9} CAF\u{c9} cafe\n\
    []a] ac] bc] b\n\
    [|foo]bar foo]bar\n\
    \u{feff}foo \u{a0}foo\n\
    one\rtwo foo\rclass\n\
    foo\n\
    class\n\
    \n\
    \r\n\
    x\u{212a} x\u{17f} xK xS xk xs\n\
    const fooError = 1;\n\
    \u{fffd} bad \u{fffd} foo\n";

/// Xorshift: the same patterns and lines on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize % bound
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

const LITERALS: &[&str] = &[
    "foo", "bar", "is", "Er", "or", "k", "S", "é", "\u{212a}", "ſ", "😀", " ", "-", "\u{fffd}",
    r"\.", r"\(", r"\x66", r"\u00e9", r"\n", r"\r", r"\t", "]",
];
const OTHERS: &[&str] = &[
    ".", r"\w", r"\W", r"\s", r"\S", r"\d", r"\D", "[a-f]", "[^a-z]", "[Ee]", "[ks]", r"[\[(]",
    r"[^\W]", "[a[b]", "[]", "[^]", "^", "$", r"\b", r"\B", r"\<", r"\a", r"\1", r"\cJ",
];
const GROUPS: &[&str] = &[
    "(", "(", "(?:", "(?:", "(?:", "(?i:", "(?-i:", "(?s:", "(?<name>", "(?=", "(?!", "(?<=",
    "(?<!",
];
const QUANTIFIERS: &[&str] = &[
    "?", "??", "{0}", "{0,2}", "{1,2}", "{2}", "{,2}", "*", "+", "*?", "+?", "{1,}",
];
/// The first few have an upper bound.
const BOUNDED: usize = 7;

/// Some of them are not valid, and are skipped. `loops` is how many repeats
/// without an upper bound are left; a repeated group gets none, because the
/// engine backtracks and could take minutes over a line of a few words.
fn pattern(random: &mut Random, depth: usize, loops: &mut usize) -> String {
    let mut out = String::new();
    for branch in 0..random.pick(&[1, 1, 1, 2, 3]) {
        if branch > 0 {
            out.push('|');
        }
        for _ in 0..random.pick(&[0, 1, 2, 2, 3, 4]) {
            let repeated = random.below(3) == 0;
            let mut bounded = BOUNDED;
            if depth > 0 && random.below(4) == 0 {
                let mut none = 0;
                let loops = if repeated { &mut none } else { &mut *loops };
                out.push_str(random.pick(GROUPS));
                out.push_str(&pattern(random, depth - 1, loops));
                out.push(')');
            } else {
                let atoms = random.pick(&[LITERALS, LITERALS, OTHERS]);
                out.push_str(random.pick(atoms));
                if *loops > 0 {
                    bounded = QUANTIFIERS.len();
                }
            }
            if repeated {
                let choice = random.below(bounded);
                *loops -= usize::from(choice >= BOUNDED);
                out.push_str(QUANTIFIERS[choice]);
            }
        }
    }
    out
}

fn line(random: &mut Random) -> Vec<u8> {
    const PIECES: &[&[u8]] = &[
        b"foo",
        b"foo",
        b"bar",
        b"bar",
        b"Er",
        b"or",
        b"Error",
        b"FOO",
        b"Bar",
        b"k",
        b"K",
        b"s",
        b"S",
        b" ",
        b" ",
        b"\t",
        b"-",
        b".",
        b"(",
        b"[",
        b"]",
        b"1",
        b"a",
        b"e",
        b"\r",
        "é".as_bytes(),
        "É".as_bytes(),
        "\u{212a}".as_bytes(),
        "ſ".as_bytes(),
        "ı".as_bytes(),
        b"is",
        "😀".as_bytes(),
        "\u{feff}".as_bytes(),
        "\u{fffd}".as_bytes(),
        "\u{2028}".as_bytes(),
        b"\xff",
        b"\xe9",
        b"\xc3",
    ];
    let mut out = Vec::new();
    for _ in 0..random.below(8) {
        out.extend(random.pick(PIECES));
    }
    out.extend(random.pick(&[&b"\n"[..], b"\n", b"\n", b"\r\n"]));
    out
}

/// Leaves out what lets the searcher skip a line.
struct LineByLine(RegressMatcher);

impl Matcher for LineByLine {
    type Captures = NoCaptures;
    type Error = NoError;
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        self.0.find_at(haystack, at)
    }
    fn new_captures(&self) -> Result<NoCaptures, NoError> {
        self.0.new_captures()
    }
}

struct Sample {
    _root: TempDir,
    entry: WalkEntry,
}

impl Sample {
    fn new(content: &[u8]) -> Self {
        let root = TempDir::new().unwrap();
        let absolute = root.path().join("sample.txt");
        fs::write(&absolute, content).unwrap();
        Self {
            _root: root,
            entry: WalkEntry {
                absolute,
                relative: PathBuf::from("sample.txt"),
                directory: false,
                symlink: false,
            },
        }
    }

    fn search(&self, matcher: &impl Matcher, limit: usize) -> (Vec<Value>, bool) {
        search_path(&mut searcher(), matcher, &self.entry, "sample.txt", limit).unwrap()
    }

    /// Whether something was required of a line, and how many matched. `None`
    /// for a pattern that is not valid.
    fn compare(&self, pattern: &str) -> Option<(bool, usize)> {
        let mut outcome = (false, 0);
        for case_insensitive in [false, true] {
            let matcher = RegressMatcher::new(pattern, case_insensitive).ok()?;
            let every_line = LineByLine(matcher.clone());
            outcome.0 |= !matcher.required.is_empty();
            for limit in [usize::MAX, 3, 0] {
                let expected = self.search(&every_line, limit);
                assert_eq!(
                    self.search(&matcher, limit),
                    expected,
                    "{pattern:?}, ignoring case: {case_insensitive}, at most {limit}"
                );
                outcome.1 = outcome.1.max(expected.0.len());
            }
        }
        Some(outcome)
    }
}

#[test]
fn known_patterns_find_the_same_lines() {
    let latin = b"bad \xe9 foo\nfooError \xff Error\ncaf\xe9 foo";
    let nul = b"fooError\nbar Err\0or\nfooError\n";
    let late_nul = [SAMPLE.repeat(200).as_bytes(), nul].concat();
    for content in [SAMPLE.as_bytes(), latin, nul, &late_nul, b""] {
        let sample = Sample::new(content);
        for pattern in PATTERNS {
            sample.compare(pattern);
        }
    }
}

#[test]
fn generated_patterns_find_the_same_lines() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut compared, mut filtered, mut found) = (0, 0, 0);
    for _ in 0..50 {
        let content = (0..60).flat_map(|_| line(&mut random)).collect::<Vec<_>>();
        let sample = Sample::new(&content);
        for _ in 0..80 {
            if let Some((required, lines)) = sample.compare(&pattern(&mut random, 2, &mut 3)) {
                compared += 1;
                filtered += usize::from(required);
                found += usize::from(required && lines > 0);
            }
        }
    }
    assert!(
        compared > 1_500 && filtered > 500 && found > 250,
        "{compared} patterns, {filtered} required something, {found} of those matched"
    );
}

/// The searcher reads in blocks of 64 KiB, so lines and literals fall across
/// their ends, and one line is longer than a block.
#[test]
fn lines_around_the_ends_of_a_block_are_found() {
    let mut random = Random(7);
    let mut content = Vec::new();
    while content.len() < 200_000 {
        content.extend(b"let filler = value; ".repeat(random.below(9)));
        content.extend(b"\n");
        if random.below(40) == 0 {
            content.extend(b"const fooError = bar;\n");
        }
    }
    content.extend(b"fooError ");
    content.extend(b"filler ".repeat(12_000));
    content.extend(b"bar\nlast fooError");
    let sample = Sample::new(&content);
    for pattern in [r"[a-z]+Error", r"const \w+Error", r"foo[A-Z]\w+ .*bar"] {
        let (required, lines) = sample.compare(pattern).unwrap();
        assert!(required && lines > 1, "{pattern}");
    }
}

/// Where the lines that reach the regex start.
fn candidates(pattern: &str, text: &str) -> Vec<usize> {
    let matcher = RegressMatcher::new(pattern, false).unwrap();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(LineMatchKind::Candidate(line)) =
        matcher.find_candidate_line(&text.as_bytes()[at..]).unwrap()
    {
        found.push(at + line);
        let Some(end) = text[at + line..].find('\n') else {
            break;
        };
        at += line + end + 1;
    }
    found
}

#[test]
fn only_lines_with_every_required_literal_reach_the_regex() {
    let text = "const a\nBeacon\nconst aBeacon\n\nBeacon const \nconst\nfooBeacon";
    assert_eq!(candidates(r"const \w+Beacon", text), [15, 30]);
    assert_eq!(candidates(r".*Beacon", text), [8, 15, 30, 50]);
    // The regex would be tried at every position of this line.
    assert!(candidates(r".*Beacon", &"x ".repeat(100_000)).is_empty());
}

#[tokio::test]
async fn a_cancelled_search_stops_before_the_next_file() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("a.txt"), "foo\n").unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = grep(root.path(), json!({ "pattern": "foo" }), cancel)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
}
