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
fn the_folder_of_a_project_is_where_flows_tests_and_providers_are() {
    for (file, project) in [
        ("a/anabasis/flows/f.ts", "a/anabasis"),
        ("a/anabasis/flows/order/index.ts", "a/anabasis"),
        ("a/anabasis/tests/x/y/t.ts", "a/anabasis"),
        ("a/other/f.ts", "a/other"),
    ] {
        assert_eq!(bundle::project_of(Path::new(file)), Path::new(project));
    }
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
