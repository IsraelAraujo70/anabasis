//! TLA+ lexer: produces a flat token array for one source file.
use crate::intern::*;
use std::rc::Rc;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum T {
    Id,
    Num,
    Str,
    Op,
    Kw,
    Step,
    Sep,
    End,
    Eof,
    Bad,
}

#[derive(Clone, Debug)]
pub struct Tok {
    pub t: T,
    pub v: Rc<str>,
    pub line: u32,
    pub col: u32,
    pub ec: u32,
    pub n: i64,
    pub stop: bool,
}

const KEYWORDS: &[&str] = &[
    "ASSUME", "ASSUMPTION", "AXIOM", "CASE", "CHOOSE", "CONSTANT", "CONSTANTS", "DOMAIN", "ELSE", "ENABLED", "EXCEPT",
    "EXTENDS", "IF", "IN", "INSTANCE", "LET", "LOCAL", "MODULE", "OTHER", "SUBSET", "THEN", "THEOREM", "UNCHANGED",
    "UNION", "VARIABLE", "VARIABLES", "WITH", "LAMBDA", "RECURSIVE", "PROPOSITION", "LEMMA", "COROLLARY", "BY",
    "OBVIOUS", "OMITTED", "PROOF", "QED", "HAVE", "TAKE", "WITNESS", "PICK", "SUFFICES", "PROVE", "DEFINE", "DEF",
    "DEFS", "USE", "HIDE", "ONLY", "NEW", "STATE", "ACTION", "TEMPORAL", "TRUE", "FALSE",
];

// Symbol tokens, longest first.
const SYMBOLS: &[&str] = &[
    "-+->", "(\\X)", "<=>", "...", "::=", "|->", "(+)", "(-)", "(.)", "(/)", ">>_", "=>", "~>", "->", "<-", "==", "=<",
    "<=", ">=", "/=", "/\\", "..", ":=", "::", ":>", "<:", "@@", "!!", "##", "$$", "??", "%%", "&&", "**", "++", "--",
    "//", "^^", "||", "|-", "|=", "-|", "=|", "<<", ">>", "]_", "[]", "<>", "^+", "^*", "^#", "-.", "~", "=", "<", ">",
    "#", "$", "%", "&", "*", "+", "-", "/", "^", "|", "(", ")", "[", "]", "{", "}", ",", ":", ";", ".", "!", "@", "_",
    "'",
];

/// The symbols that start with the ASCII character `c`, longest first.
fn symbols_from(c: u8) -> &'static [&'static str] {
    static BY_BYTE: std::sync::OnceLock<Vec<Vec<&'static str>>> = std::sync::OnceLock::new();
    BY_BYTE.get_or_init(|| {
        let mut v = vec![vec![]; 128];
        for s in SYMBOLS {
            v[s.as_bytes()[0] as usize].push(*s);
        }
        v
    })[c as usize]
        .as_slice()
}

// The words SANY reads after a backslash (tla+.jj). It takes the longest one that the source starts
// with, so `\inS` is `\in` then `S` and `\intersectS` is `\intersect`; with none, the backslash alone
// is set difference and the letters are the next token.
const BACKSLASH_WORDS: &[&str] = &[
    "A", "AA", "E", "EE", "X", "approx", "asymp", "bigcirc", "bullet", "cap", "cdot", "circ", "cong", "cup", "div",
    "doteq", "equiv", "exists", "forall", "geq", "gg", "in", "intersect", "land", "leq", "ll", "lnot", "lor", "neg",
    "notin", "o", "odot", "ominus", "oplus", "oslash", "otimes", "prec", "preceq", "propto", "sim", "simeq", "sqcap",
    "sqcup", "sqsubset", "sqsubseteq", "sqsupset", "sqsupseteq", "star", "subset", "subseteq", "succ", "succeq",
    "supset", "supseteq", "times", "union", "uplus", "wr",
];

fn canon(s: &str) -> &str {
    match s {
        "\\land" => "/\\",
        "\\lor" => "\\/",
        "\\lnot" | "\\neg" => "~",
        "\\equiv" => "<=>",
        "#" => "/=",
        "=<" | "\\leq" => "<=",
        "\\geq" => ">=",
        "\\union" => "\\cup",
        "\\intersect" => "\\cap",
        "\\times" => "\\X",
        "\\circ" => "\\o",
        "(+)" => "\\oplus",
        "(-)" => "\\ominus",
        "(.)" => "\\odot",
        "(/)" => "\\oslash",
        "(\\X)" => "\\otimes",
        "\\forall" => "\\A",
        "\\exists" => "\\E",
        _ => s,
    }
}

fn unicode(c: char) -> Option<&'static str> {
    Some(match c {
        '∧' => "/\\",
        '∨' => "\\/",
        '¬' => "~",
        '∈' => "\\in",
        '∉' => "\\notin",
        '⇒' => "=>",
        '≡' | '⇔' => "<=>",
        '≠' => "/=",
        '≤' => "<=",
        '≥' => ">=",
        '∪' => "\\cup",
        '∩' => "\\cap",
        '⊆' => "\\subseteq",
        '×' => "\\X",
        '∀' => "\\A",
        '∃' => "\\E",
        '□' => "[]",
        '◇' => "<>",
        '↦' => "|->",
        '→' => "->",
        '←' => "<-",
        '≜' => "==",
        '⟨' => "<<",
        '⟩' => ">>",
        '∘' => "\\o",
        '÷' => "\\div",
        '⊂' => "\\subset",
        '⊃' => "\\supset",
        '⊇' => "\\supseteq",
        '↝' => "~>",
        '‥' => "..",
        '⋅' => "\\cdot",
        _ => return None,
    })
}

fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}
fn is_id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn starts_with(src: &[u8], i: usize, s: &str) -> bool {
    src.get(i..).is_some_and(|r| r.starts_with(s.as_bytes()))
}

/// `intern`: whether the token images are interned as strings, as TLC does.
///
/// The lexer reads bytes: every character it tells apart is ASCII, and a byte of a UTF-8 character
/// that is not is never ASCII. Columns count characters, as before, through `col` below.
pub fn lex(src0: &str, module_name: &str, intern: bool) -> R<Vec<Tok>> {
    let expanded;
    let src_str: &str = if src0.contains('\t') {
        let mut out = String::with_capacity(src0.len() + 64);
        let mut first = true;
        for l in src0.split('\n') {
            if !first {
                out.push('\n');
            }
            first = false;
            if !l.contains('\t') {
                out.push_str(l);
                continue;
            }
            let mut n = 0usize;
            for ch in l.chars() {
                if ch == '\t' {
                    let k = 8 - (n % 8);
                    for _ in 0..k {
                        out.push(' ');
                    }
                    n += k;
                } else {
                    out.push(ch);
                    n += ch.len_utf16();
                }
            }
        }
        expanded = out;
        &expanded
    } else {
        src0
    };
    let src: &[u8] = src_str.as_bytes();
    let n = src.len();
    let at = |i: usize| -> u8 { if i < n { src[i] } else { 0 } };
    // The number of characters before each byte, only for a source that is not all ASCII (where
    // positions in bytes are positions in characters).
    let chars_before: Vec<u32> = if src_str.is_ascii() {
        vec![]
    } else {
        let mut v = Vec::with_capacity(n + 1);
        let mut k = 0u32;
        for b in src {
            v.push(k);
            k += (b & 0xC0 != 0x80) as u32;
        }
        v.push(k);
        v
    };
    let ch = |b: usize| -> usize { if chars_before.is_empty() { b } else { chars_before[b] as usize } };
    let mut toks: Vec<Tok> = Vec::with_capacity(n / 4 + 8);
    let mut i = 0usize;
    let mut line: u32 = 1;
    let mut line_start = 0usize;
    // the column of byte `b` of the current line, counting characters from 0
    macro_rules! col {
        ($b:expr) => {
            (ch($b) - ch(line_start)) as u32
        };
    }
    // Skip any prelude before the first module header.
    {
        let mut k = 0;
        'outer: while k < n {
            if src[k] == b'-' {
                let s = k;
                while k < n && src[k] == b'-' {
                    k += 1;
                }
                if k - s >= 4 {
                    let mut j = k;
                    while j < n && (src[j] == b' ' || src[j] == b'\t') {
                        j += 1;
                    }
                    if starts_with(src, j, "MODULE") && !is_id_char(at(j + 6)) {
                        for (q, c) in src.iter().enumerate().take(s) {
                            if *c == b'\n' {
                                line += 1;
                                line_start = q + 1;
                            }
                        }
                        i = s;
                        break 'outer;
                    }
                }
            } else {
                k += 1;
            }
        }
    }
    let kw: FxHashSet<&str> = KEYWORDS.iter().copied().collect();
    let mut seps = 0;
    // modules open: SANY reads nothing after the end of the first one
    let mut open = 0;
    // the next token is part of a module header, whose dashes and MODULE are one token to SANY
    let mut header = false;
    macro_rules! push {
        ($t:expr, $v:expr, $start:expr, $end:expr, $num:expr) => {
            if intern && !std::mem::take(&mut header) {
                // TLC interns the image of every token (TLC_NOTES 1.1)
                str_id(&src_str[$start..$end]);
            }
            toks.push(Tok { t: $t, v: Rc::from($v), line, col: col!($start) + 1, ec: col!($end), n: $num, stop: false })
        };
    }

    while i < n {
        let c = src[i];
        if c == b'\n' {
            i += 1;
            line += 1;
            line_start = i;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\x0c' {
            i += 1;
            continue;
        }
        // comments
        if c == b'\\' && at(i + 1) == b'*' {
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'(' && at(i + 1) == b'*' {
            let mut depth = 1;
            i += 2;
            while i < n && depth > 0 {
                let d = src[i];
                if d == b'\n' {
                    line += 1;
                    line_start = i + 1;
                    i += 1;
                } else if d == b'(' && at(i + 1) == b'*' {
                    depth += 1;
                    i += 2;
                } else if d == b'*' && at(i + 1) == b')' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        if c == b'-' && starts_with(src, i, "----") {
            while i < n && src[i] == b'-' {
                i += 1;
            }
            let mut j = i;
            while j < n && (src[j] == b' ' || src[j] == b'\t') {
                j += 1;
            }
            if starts_with(src, j, "MODULE") && !is_id_char(at(j + 6)) {
                if intern {
                    str_id(&src_str[start..j + 6]);
                }
                header = true;
                push!(T::Sep, "----", start, i, 0);
                header = true;
                open += 1;
                continue;
            }
            push!(T::Sep, "----", start, i, 0);
            seps += 1;
            if intern && seps == 1 {
                crate::tlcstrings::after_header();
            }
            continue;
        }
        if c == b'=' && starts_with(src, i, "====") {
            while i < n && src[i] == b'=' {
                i += 1;
            }
            push!(T::End, "====", start, i, 0);
            open -= 1;
            if open == 0 {
                break;
            }
            continue;
        }
        if c == b'"' {
            i += 1;
            let mut s = String::new();
            // the start of the characters not yet copied to `s`
            let mut run = i;
            while i < n && src[i] != b'"' {
                if src[i] == b'\n' {
                    break;
                } else if src[i] == b'\\' {
                    s.push_str(&src_str[run..i]);
                    let e = at(i + 1);
                    match e {
                        b'n' => s.push('\n'),
                        b't' => s.push('\t'),
                        b'r' => s.push('\r'),
                        b'f' => s.push('\x0c'),
                        _ if e < 0x80 => s.push(e as char),
                        // a character that is not ASCII stands for itself: it starts the next run
                        _ => {}
                    }
                    i += 2;
                    run = if e < 0x80 { i } else { i - 1 };
                } else {
                    i += 1;
                }
            }
            // the line or the file ends inside the string (after a backslash, `i` is past the end)
            if i >= n || src[i] != b'"' {
                let i = i.min(n);
                return Err(Box::new(Fail::Tla(TlaError {
                    msg: "Unterminated string".into(),
                    loc: Some([line, col!(start) + 1, line, col!(i)]),
                    module: Some(module_name.to_string()),
                    kind: "parse",
                    in_fcn: false,
                })));
            }
            s.push_str(&src_str[run..i]);
            i += 1;
            push!(T::Str, s.as_str(), start, i, 0);
            continue;
        }
        if is_id_char(c) {
            while i < n && is_id_char(src[i]) {
                i += 1;
            }
            let word: &str = &src_str[start..i];
            if word.bytes().all(is_digit) {
                if at(i) == b'.' && is_digit(at(i + 1)) {
                    i += 1;
                    while i < n && is_digit(src[i]) {
                        i += 1;
                    }
                    let word = &src_str[start..i];
                    let f: f64 = word.parse().unwrap_or(0.0);
                    push!(T::Num, word, start, i, f as i64);
                } else {
                    let v: i64 = word.parse().unwrap_or(i64::MAX);
                    push!(T::Num, word, start, i, v);
                }
                continue;
            }
            if word.starts_with("WF_") || word.starts_with("SF_") {
                i = start + 3;
                push!(T::Kw, &word[0..3], start, i, 0);
                continue;
            }
            if word == "_" {
                push!(T::Op, "_", start, i, 0);
                continue;
            }
            let t = if kw.contains(word) { T::Kw } else { T::Id };
            push!(t, word, start, i, 0);
            continue;
        }
        if c == b'\\' {
            let nx = at(i + 1);
            if nx == b'/' {
                i += 2;
                push!(T::Op, "\\/", start, i, 0);
                continue;
            }
            // the longest token SANY can read here: a numeral, a backslash word or the backslash alone
            let word = BACKSLASH_WORDS.iter().filter(|w| starts_with(src, i + 1, w)).map(|w| w.len()).max().unwrap_or(0);
            if matches!(nx, b'b' | b'B' | b'o' | b'O' | b'h' | b'H') {
                let radix = match nx {
                    b'b' | b'B' => 2,
                    b'o' | b'O' => 8,
                    _ => 16,
                };
                let mut j = i + 2;
                while j < n && (src[j] as char).is_digit(radix) {
                    j += 1;
                }
                if j > i + 2 && j - i - 1 > word {
                    let v = i64::from_str_radix(&src_str[i + 2..j], radix).unwrap_or(i64::MAX);
                    i = j;
                    // (the image as written: TLC names a numeral it refuses by it)
                    push!(T::Num, &src_str[start..i], start, i, v);
                    continue;
                }
            }
            if word > 0 {
                i += 1 + word;
                push!(T::Op, canon(&src_str[start..i]), start, i, 0);
                continue;
            }
            i += 1;
            push!(T::Op, "\\", start, i, 0);
            continue;
        }
        // proof step tokens: <1>, <1>2., <*>, <+>
        if c == b'<' {
            let mut j = i + 1;
            let mut ok = false;
            if at(j) == b'*' || at(j) == b'+' {
                j += 1;
                ok = true;
            } else if is_digit(at(j)) {
                while is_digit(at(j)) {
                    j += 1;
                }
                ok = true;
            }
            if ok && at(j) == b'>' {
                j += 1;
                while is_id_char(at(j)) {
                    j += 1;
                }
                while at(j) == b'.' {
                    j += 1;
                }
                i = j;
                push!(T::Step, &src_str[start..i], start, i, 0);
                continue;
            }
        }
        if c < 0x80 {
            if let Some(s) = symbols_from(c).iter().find(|s| starts_with(src, i, s)) {
                i += s.len();
                push!(T::Op, canon(s), start, i, 0);
                continue;
            }
            i += 1;
            push!(T::Bad, &src_str[start..i], start, i, 0);
            continue;
        }
        // a character that is not ASCII
        let u = src_str[i..].chars().next().unwrap();
        i += u.len_utf8();
        let v = unicode(u).unwrap_or(&src_str[start..i]);
        push!(if unicode(u).is_some() { T::Op } else { T::Bad }, v, start, i, 0);
    }
    toks.push(Tok { t: T::Eof, v: Rc::from("<EOF>"), line, col: 0, ec: 0, n: 0, stop: false });
    Ok(toks)
}
