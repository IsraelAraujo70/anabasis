use std::path::Path;

use super::*;

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn load(dir: &Path, file: &str) -> anyhow::Result<bundle::Bundle> {
    let path = dir.join(file);
    bundle::load(&path, &path.display().to_string())
}

fn refused(dir: &tempfile::TempDir, file: &str) -> String {
    format!("{:#}", load(dir.path(), file).unwrap_err())
        .replace(&dir.path().display().to_string(), "")
}

#[test]
fn a_file_without_imports_is_read_as_it_is() {
    let text = "import { one } from 'anabasis'\nconst w = one('W', { n: 0 })\n";
    let dir = project(&[("anabasis/flows/f.ts", text)]);
    let bundle = load(dir.path(), "anabasis/flows/f.ts").unwrap();
    assert_eq!(bundle.text, text);
    assert!(bundle.segments.is_empty());
    assert!(bundle.covers.is_empty());
}

#[test]
fn imports_and_exports_are_blanked_where_they_are() {
    let dir = project(&[
        (
            "anabasis/flows/m.ts",
            "export const a = 1 // ação 🙂\nexport type T = 'x' | 'y'\nexport interface I { a: number }\nexport function f() { return a }\n",
        ),
        (
            "anabasis/flows/f.ts",
            "import { a, f } from './m'\nimport type { T } from './m'\nconst b = a\n",
        ),
    ]);
    let bundle = load(dir.path(), "anabasis/flows/f.ts").unwrap();
    let lines: Vec<&str> = bundle.text.lines().collect();
    assert_eq!(lines[0], "");
    assert_eq!(lines[1].trim(), "const a = 1 // ação 🙂");
    assert!(lines[2].trim().starts_with("type T"));
    assert!(lines[3].trim().is_empty(), "{}", lines[3]);
    assert!(lines[4].trim().starts_with("function f"));
    assert!(lines[5].trim().is_empty() && lines[6].trim().is_empty());
    assert_eq!(lines[7], "const b = a");
    // Each of the two files is where it begins.
    assert_eq!(bundle.segments.len(), 2);
    let source = Text::bundled(bundle, "f.ts");
    let at = source.text.find("const b").unwrap();
    let place = source.place(ast::At(at as u32));
    assert_eq!(
        (place.file.ends_with("anabasis/flows/f.ts"), place.line),
        (true, 3)
    );
    let at = source.text.find("function f").unwrap();
    let place = source.place(ast::At(at as u32));
    assert_eq!(
        (place.file.ends_with("anabasis/flows/m.ts"), place.line),
        (true, 4)
    );
}

#[test]
fn a_name_has_one_meaning_in_all_files() {
    let dir = project(&[
        ("anabasis/flows/m.ts", "export const a = 1\n"),
        ("anabasis/flows/f.ts", "import { a as b } from './m'\n"),
        ("anabasis/flows/g.ts", "const x = 1\nexport { x as y }\n"),
        ("anabasis/flows/h.ts", "export default 1\n"),
        ("anabasis/flows/i.ts", "export { nothing }\n"),
        ("anabasis/flows/j.ts", "import * as m from './m'\n"),
        ("anabasis/flows/k.ts", "export * as m from './m'\n"),
    ]);
    for (file, says) in [
        ("f.ts", "without `as`"),
        ("g.ts", "without `as`"),
        ("h.ts", "there is no default export"),
        ("i.ts", "'nothing' is not declared in this file"),
        ("j.ts", "import by name"),
        ("k.ts", "export * from"),
    ] {
        let told = refused(&dir, &format!("anabasis/flows/{file}"));
        assert!(told.contains(says), "{file}: {told}");
        assert!(told.contains(&format!("anabasis/flows/{file}:")), "{told}");
    }
}

#[test]
fn covers_are_sorted_without_repeats_and_from_constants() {
    let dir = project(&[
        (
            "anabasis/tests/shared.ts",
            "export const BILLING = ['libs/billing', 'libs/billing/']\ncovers(...BILLING, `src/pay`)\n",
        ),
        (
            "anabasis/tests/t.ts",
            "import { BILLING } from './shared'\nconst ALL = [...BILLING, './src/orders']\ncovers(ALL)\ncovers('src/orders', 'a')\n",
        ),
    ]);
    let bundle = load(dir.path(), "anabasis/tests/t.ts").unwrap();
    assert_eq!(
        bundle.covers,
        ["a", "libs/billing", "src/orders", "src/pay"]
    );
    // What only `covers` reads is not a part of what the file says.
    assert!(!bundle.text.contains("BILLING ="), "{}", bundle.text);
    assert!(!bundle.text.contains("covers"));
}

#[test]
fn a_path_keeps_the_parents_that_it_cannot_take_away() {
    for (path, normal) in [
        ("a/./b/../c", "a/c"),
        ("../../q/m", "../../q/m"),
        ("a/../../b", "../b"),
        ("../a/../../b", "../../b"),
        ("x/y/../../../z", "../z"),
    ] {
        assert_eq!(bundle::normal(Path::new(path)), Path::new(normal), "{path}");
    }
}

#[test]
fn what_a_file_may_import_stops_at_the_repository_and_at_the_nearest_flows_or_tests() {
    let dir = project(&[
        ("repo/.git/HEAD", ""),
        ("repo/anabasis/flows/order/index.ts", ""),
        ("repo/anabasis/tests/x/y/t.ts", ""),
        ("repo/tests/e2e/shop.ts", ""),
        ("far/tests/proj/other/f.ts", ""),
        ("far/tests/proj/anabasis.yaml", ""),
    ]);
    let real = |p: &str| dir.path().join(p).canonicalize().unwrap();
    for (file, root) in [
        ("repo/anabasis/flows/order/index.ts", "repo/anabasis"),
        ("repo/anabasis/tests/x/y/t.ts", "repo/anabasis"),
        // A `tests` folder is the root, as in the file of tests it is the folder of the suite.
        ("repo/tests/e2e/shop.ts", "repo"),
        // A `tests` folder far above the project is not where it ends.
        ("far/tests/proj/other/f.ts", "far/tests/proj"),
    ] {
        assert_eq!(
            bundle::root_of(&dir.path().join(file)),
            real(root),
            "{file}"
        );
    }
}

#[test]
fn a_chain_of_imports_has_an_end() {
    let mut files: Vec<(String, String)> = (0..70)
        .map(|n| {
            (
                format!("anabasis/flows/m{n}.ts"),
                format!("import './m{}'\n", n + 1),
            )
        })
        .collect();
    files.push((
        "anabasis/flows/m70.ts".into(),
        "export const x = 1\n".into(),
    ));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let dir = project(&refs);
    let told = refused(&dir, "anabasis/flows/m0.ts");
    assert!(told.contains("more than 64 deep"), "{told}");
}

#[test]
fn a_constant_cannot_be_declared_in_two_files() {
    let dir = project(&[
        (
            "anabasis/tests/m.ts",
            "export const DIR = 'src/billing'\ncovers(DIR)\n",
        ),
        (
            "anabasis/tests/a.ts",
            "import './m'\nconst DIR = 'src/orders'\ncovers(DIR)\n",
        ),
        ("anabasis/tests/n.ts", "export const L = ['x']\n"),
        (
            "anabasis/tests/b.ts",
            "import './n'\nconst L = ['y']\ncovers(L)\n",
        ),
    ]);
    for file in ["a.ts", "b.ts"] {
        let told = refused(&dir, &format!("anabasis/tests/{file}"));
        assert!(told.contains("is declared twice"), "{told}");
        assert!(told.contains(&format!("anabasis/tests/{file}:")), "{told}");
    }
}

#[test]
fn covers_is_a_statement_of_its_own_called_by_its_name() {
    let dir = project(&[]);
    for (n, text) in [
        "(covers('x'))",
        "if (true) { covers('x') }",
        "const f = () => covers('x')",
        "const c = covers('x')",
        "covers('x') || 1",
    ]
    .iter()
    .enumerate()
    {
        let file = format!("anabasis/flows/f{n}.ts");
        std::fs::create_dir_all(dir.path().join("anabasis/flows")).unwrap();
        std::fs::write(
            dir.path().join(&file),
            format!("import {{ covers }} from 'anabasis'\n{text}\n"),
        )
        .unwrap();
        let told = refused(&dir, &file);
        assert!(
            told.contains("a line of its own at the top"),
            "{text}: {told}"
        );
    }
    std::fs::write(
        dir.path().join("anabasis/flows/alias.ts"),
        "import { covers as c } from 'anabasis'\nc('x')\n",
    )
    .unwrap();
    let told = refused(&dir, "anabasis/flows/alias.ts");
    assert!(told.contains("a line of its own at the top"), "{told}");
}

#[test]
fn a_constant_that_covers_reads_and_the_file_too() {
    // A text stays where the file reads it.
    let dir = project(&[(
        "anabasis/tests/t.ts",
        "const DIR = 'src/orders'\ncovers(DIR)\nconst again = DIR\n",
    )]);
    let bundle = load(dir.path(), "anabasis/tests/t.ts").unwrap();
    assert!(bundle.text.contains("const DIR"), "{}", bundle.text);
    assert_eq!(bundle.covers, ["src/orders"]);
    // A list cannot be one, and says so with the place.
    let dir = project(&[(
        "anabasis/tests/t.ts",
        "const DIRS = ['src/orders']\ncovers(DIRS)\nconst n = DIRS.length\n",
    )]);
    let told = refused(&dir, "anabasis/tests/t.ts");
    assert!(told.contains("is a list that `covers` reads"), "{told}");
    assert!(told.contains("anabasis/tests/t.ts:3:"), "{told}");
}

#[test]
fn a_file_that_is_not_utf8_is_refused() {
    let dir = project(&[("anabasis/flows/f.ts", "")]);
    std::fs::write(dir.path().join("anabasis/flows/f.ts"), b"// \xff\xfe\n").unwrap();
    let told = refused(&dir, "anabasis/flows/f.ts");
    assert!(told.contains("is not valid UTF-8"), "{told}");
}

#[test]
fn a_flow_is_named_after_its_file_or_its_folder() {
    for (file, name) in [
        ("p/flows/pay.ts", "pay"),
        ("p/flows/pay/index.ts", "pay"),
        ("p/flows/pay/pay.ts", "pay"),
        ("p/flows/pay/refund.ts", "pay-refund"),
        ("p/flows/a/b/index.ts", "a-b"),
        ("p/other/x.ts", "x"),
    ] {
        assert_eq!(dist_name(Path::new(file)), name, "{file}");
    }
}

#[test]
fn the_line_above_is_of_the_same_file() {
    let dir = project(&[
        (
            "anabasis/tests/h.ts",
            "export const a = 1\n// the helper's last words\n",
        ),
        ("anabasis/tests/t.ts", "import './h'\nconst b = 2\n"),
    ]);
    let bundle = load(dir.path(), "anabasis/tests/t.ts").unwrap();
    let source = Text::bundled(bundle, "t.ts");
    let at = ast::At(source.text.find("const b").unwrap() as u32);
    // The first line of `t.ts` has the last line of `h.ts` above it in the text, and not in the file.
    let first = source.line_above(at);
    assert_eq!(first.map(str::trim), Some(""), "{first:?}");
    let at = ast::At(source.text.find("const a").unwrap() as u32);
    assert_eq!(source.line_above(at), None);
}
