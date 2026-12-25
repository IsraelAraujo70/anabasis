//! Names of the generated model: letters, digits and `_`, each used once.

use std::collections::HashSet;

/// What the model or TLA+ already uses.
const TAKEN: &[&str] = &[
    "Init",
    "Next",
    "Spec",
    "vars",
    "key",
    "TRUE",
    "FALSE",
    "BOOLEAN",
    "STRING",
    "Int",
    "Nat",
    "Cardinality",
    "IsFiniteSet",
    "ASSUME",
    "ASSUMPTION",
    "AXIOM",
    "CASE",
    "CHOOSE",
    "CONSTANT",
    "CONSTANTS",
    "DOMAIN",
    "ELSE",
    "ENABLED",
    "EXCEPT",
    "EXTENDS",
    "IF",
    "IN",
    "INSTANCE",
    "LET",
    "LOCAL",
    "MODULE",
    "OTHER",
    "SF_",
    "SUBSET",
    "THEN",
    "THEOREM",
    "UNCHANGED",
    "UNION",
    "VARIABLE",
    "VARIABLES",
    "WF_",
    "WITH",
    "LAMBDA",
    "RECURSIVE",
    "PROOF",
    "BY",
    "DEF",
    "DEFS",
    "OBVIOUS",
    "OMITTED",
    "QED",
    "HAVE",
    "TAKE",
    "WITNESS",
    "PICK",
    "SUFFICES",
    "ASSERT",
    "USE",
    "HIDE",
    "DEFINE",
    "NEW",
    "STATE",
    "ACTION",
    "TEMPORAL",
    "LEMMA",
    "PROPOSITION",
    "COROLLARY",
    "PROVE",
    "ONLY",
    // The words of a configuration file.
    "INVARIANT",
    "INVARIANTS",
    "SPECIFICATION",
    "PROPERTY",
    "PROPERTIES",
    "CONSTRAINT",
    "CONSTRAINTS",
    "ACTION_CONSTRAINT",
    "ACTION_CONSTRAINTS",
    "INIT",
    "NEXT",
    "SYMMETRY",
    "VIEW",
    "CHECK_DEADLOCK",
    "ALIAS",
    "POSTCONDITION",
    "POSTCONDITIONS",
    "TYPE",
    "TYPE_CONSTRAINT",
    // The name of the first check.
    "design",
    // What the module of the scenarios declares.
    "Nobody",
    "now",
    "left",
    "who",
    "got",
];

/// The text as part of a name: accents go, and what is not a letter or a digit is `_`.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let plain = match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'Á' | 'À' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'A',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'É' | 'È' | 'Ê' | 'Ë' => 'E',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'Í' | 'Ì' | 'Î' | 'Ï' => 'I',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'O',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'Ú' | 'Ù' | 'Û' | 'Ü' => 'U',
            'ç' => 'c',
            'Ç' => 'C',
            'ñ' => 'n',
            'Ñ' => 'N',
            c if c.is_ascii_alphanumeric() => c,
            _ => '_',
        };
        if plain != '_' || !(out.is_empty() || out.ends_with('_')) {
            out.push(plain);
        }
    }
    let out = out.trim_end_matches('_');
    match out.chars().next() {
        None => "x".into(),
        Some(c) if c.is_ascii_digit() => format!("n{out}"),
        _ => out.to_string(),
    }
}

pub fn capital(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The module of a file, which is not one that TLA+ already has.
pub fn module(stem: &str) -> String {
    const STANDARD: &[&str] = &[
        "Integers",
        "FiniteSets",
        "Naturals",
        "Sequences",
        "Bags",
        "Reals",
        "TLC",
        "TLCExt",
        "Json",
        "Randomization",
    ];
    let name = capital(&slug(stem));
    match STANDARD.contains(&name.as_str()) {
        true => format!("{name}_flow"),
        false => name,
    }
}

#[derive(Default)]
pub struct Names(HashSet<String>);

impl Names {
    /// `wanted`, or the first of `wanted_2`, `wanted_3`... that is free.
    pub fn take(&mut self, wanted: String) -> String {
        let free = |n: &str| !TAKEN.contains(&n) && !self.0.contains(n);
        let name = if free(&wanted) {
            wanted
        } else {
            (2..)
                .map(|i| format!("{wanted}_{i}"))
                .find(|n| free(n))
                .expect("some number is free")
        };
        self.0.insert(name.clone());
        name
    }
}
