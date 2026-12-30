//! Which kind of file a path names, before it is read as a spec: a flow file (`.ts`) or a file of
//! `test(...)` is not a reproduction.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast as ts;
use oxc_parser::Parser;
use oxc_span::SourceType;
use regex::Regex;

/// Whether the path is a flow file, or a file of tests.
pub fn is_flow(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "ts")
}

/// Whether the file is one of tests: it imports `test`.
pub fn is_api_test(path: &Path) -> bool {
    if !is_flow(path) {
        return false;
    }
    // One that cannot be read is told as an error, and never left out of a folder.
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound && !path.is_dir(),
    };
    let text = String::from_utf8_lossy(&text);
    let text = text.trim_start_matches('\u{feff}');
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::ts()).parse();
    if !parsed.diagnostics.is_empty() || !parsed.program.directives.is_empty() {
        static LOOKS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?s)\btest\b.*from\s*['"]anabasis['"]|from\s*['"]anabasis['"].*\btest\s*\("#,
            )
            .unwrap()
        });
        return LOOKS.is_match(text);
    }
    let program = parsed.program;
    let mut of_anabasis = false;
    for s in &program.body {
        let ts::Statement::ImportDeclaration(i) = s else {
            continue;
        };
        if i.source.value == "anabasis" {
            of_anabasis = true;
            let words = i.specifiers.iter().flatten();
            for s in words {
                match s {
                    ts::ImportDeclarationSpecifier::ImportSpecifier(s)
                        if s.imported.name() == "test" =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    // One that forgot the import of `test`.
    let calls_test = |s: &ts::Statement| {
        let ts::Statement::ExpressionStatement(e) = s else {
            return false;
        };
        matches!(&e.expression, ts::Expression::CallExpression(c)
            if matches!(&c.callee, ts::Expression::Identifier(i) if i.name == "test"))
    };
    let elsewhere = program.body.iter().any(|s| match s {
        ts::Statement::ImportDeclaration(i) if i.source.value != "anabasis" => {
            (i.specifiers.iter().flatten()).any(|s| s.local().name == "test")
        }
        _ => false,
    });
    of_anabasis && !elsewhere && program.body.iter().any(calls_test)
}

/// Refuses a flow file, or one of tests, where only a spec will do.
pub fn not_here(path: &Path) -> Result<()> {
    if is_api_test(path) {
        bail!(
            "'{}' is a file of tests, and only `run`, `check`, `validate`, `pair` and `mutant` take one",
            path.display()
        );
    }
    if is_flow(path) {
        bail!(
            "'{}' is a flow file, and only `check` and `run` take one. To see a scenario fail with a \
             defect in the service, commit the defect and use `run --sha <COMMIT>`",
            path.display()
        );
    }
    Ok(())
}
