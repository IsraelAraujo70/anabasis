//! Loads a project: its Prisma schema, `anabasis.toml`, and every TypeScript
//! source file, parsed and scoped with oxc, with imports resolved to files.
//!
//! All ASTs live in one arena for the whole extraction, so values in the
//! interpreter can point straight at nodes in any file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use miette::{IntoDiagnostic, LabeledSpan, NamedSource, Report, WrapErr, miette};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, ExportDefaultDeclarationKind, ImportDeclarationSpecifier, ModuleExportName,
    Program, Statement,
};
use oxc_parser::Parser;
use oxc_resolver::{ResolveOptions, Resolver, TsConfig, TsconfigDiscovery};
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{SourceType, Span};

use crate::adapter::prisma::schema::{self, Schema};
use crate::adapter::table::TableAccess;
use crate::adapter::{Database, prisma};
use crate::config::{self, Config};
use crate::ir::Loc;

pub type FileId = usize;

pub struct SourceFile<'a> {
    /// Relative to the project root, with `/` separators.
    pub rel: String,
    pub text: &'a str,
    pub program: &'a Program<'a>,
    pub semantic: Semantic<'a>,
    line_starts: Vec<usize>,
    /// Local binding of each import.
    pub imports: HashMap<SymbolId, Import>,
    /// Exported name to what it refers to.
    pub exports: HashMap<String, Export>,
    /// `export * from '...'`.
    pub star_exports: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Import {
    pub specifier: String,
    pub name: ImportName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportName {
    Named(String),
    Default,
    Namespace,
}

#[derive(Debug, Clone)]
pub enum Export {
    Local(SymbolId),
    From { specifier: String, name: ImportName },
}

pub struct Project<'a> {
    pub root: PathBuf,
    pub schema: Schema,
    /// The database the schema's datasource names: its adapter.
    pub database: &'static dyn Database,
    /// The data-access library the code calls: its table-driven reader.
    pub(crate) data: &'static TableAccess,
    pub schema_rel: String,
    pub config: Config,
    pub files: Vec<SourceFile<'a>>,
    /// `anabasis.promises.ts`, which is not application code.
    pub promises: Option<SourceFile<'a>>,
    by_path: HashMap<PathBuf, FileId>,
    resolver: Resolver,
    resolved: RefCell<HashMap<(FileId, String), Option<FileId>>>,
    pub(crate) class_dispatch: std::cell::OnceCell<crate::extract::escape::ClassDispatchIndex>,
}

const SCHEMA_PATH: &str = "prisma/schema.prisma";
const CONFIG_PATH: &str = "anabasis.toml";
const SKIPPED_DIRS: [&str; 6] = [
    "node_modules",
    "dist",
    "build",
    "coverage",
    ".git",
    ".turbo",
];

impl<'a> Project<'a> {
    pub fn load(allocator: &'a Allocator, root: &Path) -> Result<Project<'a>, Report> {
        Project::load_with(allocator, root, None)
    }

    /// [`Project::load`], with the text of one source file (its path
    /// relative to the root, `/` separators) taken from `replaced` instead
    /// of the disk: a mutant of the project (`mutate`), never written.
    pub fn load_with(
        allocator: &'a Allocator,
        root: &Path,
        replaced: Option<(&str, &str)>,
    ) -> Result<Project<'a>, Report> {
        let root = root
            .canonicalize()
            .into_diagnostic()
            .wrap_err_with(|| format!("cannot open project {}", root.display()))?;

        let schema_path = root.join(SCHEMA_PATH);
        let schema_text = fs::read_to_string(&schema_path)
            .into_diagnostic()
            .wrap_err_with(|| format!("cannot read {}", schema_path.display()))?;
        let schema = schema::parse(&schema_text).map_err(|e| {
            let offset = line_offset(&schema_text, e.line);
            miette!(
                labels = vec![LabeledSpan::at_offset(offset, "here")],
                "{}",
                e.message
            )
            .with_source_code(NamedSource::new(SCHEMA_PATH, schema_text.clone()))
        })?;

        let database = prisma::database(&schema).map_err(|(why, line)| {
            let labels = line
                .map(|l| vec![LabeledSpan::at_offset(line_offset(&schema_text, l), "here")])
                .unwrap_or_default();
            miette!(labels = labels, "{why}")
                .with_source_code(NamedSource::new(SCHEMA_PATH, schema_text.clone()))
        })?;

        // A schema split over several files would hide models from the reader.
        let mut others = Vec::new();
        collect_prisma_files(&root.join("prisma"), &mut others);
        others.retain(|p| p != &schema_path);
        if let Some(other) = others.first() {
            return Err(miette!(
                "{} is part of a multi-file Prisma schema, which anabasis does not read yet: only {SCHEMA_PATH} is supported",
                relative(&root, other)
            ));
        }

        let config_path = root.join(CONFIG_PATH);
        let config = match fs::read_to_string(&config_path) {
            Ok(text) => config::parse(&text).map_err(|e| {
                let labels = e
                    .span()
                    .map(|s| vec![LabeledSpan::at(s, "here")])
                    .unwrap_or_default();
                miette!(labels = labels, "{}", e.message())
                    .with_source_code(NamedSource::new(CONFIG_PATH, text.clone()))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => {
                return Err(e)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("cannot read {}", config_path.display()));
            }
        };

        // The generated Prisma client is not the project's code.
        let skipped: Vec<PathBuf> = schema
            .generator_outputs
            .iter()
            .filter_map(|out| schema_path.parent().map(|p| normalize(&p.join(out))))
            .collect();
        let mut paths = Vec::new();
        collect_sources(&root, &root, &skipped, &mut paths)?;
        let promises_path = root.join(crate::promises::FILE);
        // Neither the promises nor the instrumentation is application code.
        let trace_path = root.join(crate::conform::trace::FILE);
        paths.retain(|(_, p)| *p != promises_path && *p != trace_path);
        if !config.project.exclude.is_empty() {
            for pat in &config.project.exclude {
                if !paths
                    .iter()
                    .any(|(logical_rel, _)| matches_path_glob(pat, logical_rel))
                {
                    return Err(miette!(
                        "anabasis.toml: [project] exclude \"{pat}\" matches no source file"
                    ));
                }
            }
            paths.retain(|(logical_rel, _)| {
                !config
                    .project
                    .exclude
                    .iter()
                    .any(|pat| matches_path_glob(pat, logical_rel))
            });
        }
        paths.sort_by(|a, b| a.1.cmp(&b.1));

        let mut files = Vec::new();
        let mut by_path = HashMap::new();
        for (_, path) in paths {
            let rel = relative(&root, &path);
            let text = match replaced {
                Some((file, text)) if file == rel => text.to_owned(),
                _ => fs::read_to_string(&path)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("cannot read {}", path.display()))?,
            };
            let file = parse_file(allocator, rel, text, &path)?;
            by_path.insert(path, files.len());
            files.push(file);
        }

        let promises = match fs::read_to_string(&promises_path) {
            Ok(text) => Some(parse_file(
                allocator,
                crate::promises::FILE.into(),
                text,
                &promises_path,
            )?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(e)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("cannot read {}", promises_path.display()));
            }
        };

        let resolver = Resolver::new(ResolveOptions {
            extensions: [
                ".ts", ".tsx", ".mts", ".cts", ".js", ".mjs", ".cjs", ".json",
            ]
            .map(String::from)
            .into(),
            extension_alias: vec![
                (
                    ".js".into(),
                    vec![".ts".into(), ".tsx".into(), ".js".into()],
                ),
                (".mjs".into(), vec![".mts".into(), ".mjs".into()]),
                (".cjs".into(), vec![".cts".into(), ".cjs".into()]),
            ],
            condition_names: vec!["node".into(), "import".into()],
            tsconfig: Some(TsconfigDiscovery::Auto),
            ..ResolveOptions::default()
        });
        prime_tsconfigs(&resolver, &root);

        Ok(Project {
            root,
            schema,
            database,
            data: &prisma::PRISMA,
            schema_rel: SCHEMA_PATH.into(),
            config,
            files,
            promises,
            by_path,
            resolver,
            resolved: RefCell::new(HashMap::new()),
            class_dispatch: std::cell::OnceCell::new(),
        })
    }

    /// The project file an import specifier points at, or `None` for a
    /// package or anything outside the project (including the generated
    /// Prisma client).
    pub fn resolve(&self, from: FileId, specifier: &str) -> Option<FileId> {
        let key = (from, specifier.to_owned());
        if let Some(hit) = self.resolved.borrow().get(&key) {
            return *hit;
        }
        let found = self.resolve_at(&self.root.join(&self.files[from].rel), specifier);
        self.resolved.borrow_mut().insert(key, found);
        found
    }

    /// Resolves from a file, not a directory: only then does the resolver
    /// look for the `tsconfig.json` that owns the file (following
    /// `references`, as in a solution-style root, and `extends`, where a
    /// monorepo keeps its `paths`) and apply its aliases. A tsconfig that
    /// does not load (it extends a package that is not installed, say)
    /// costs its aliases, not every import of the file.
    fn resolve_at(&self, file: &Path, specifier: &str) -> Option<FileId> {
        let resolved = if self.resolver.find_tsconfig(file).is_ok() {
            self.resolver.resolve_file(file, specifier)
        } else {
            self.resolver
                .resolve(file.parent().unwrap_or(&self.root), specifier)
        };
        resolved
            .ok()
            .and_then(|r| r.path().canonicalize().ok())
            .and_then(|p| self.by_path.get(&p).copied())
    }

    pub fn loc(&self, file: FileId, offset: u32) -> Loc {
        self.loc_in(&self.files[file], offset)
    }

    /// The project file a specifier in a file at the project root (the
    /// promises file) points at.
    pub fn resolve_from_root(&self, specifier: &str) -> Option<FileId> {
        self.resolve_at(&self.root.join(crate::promises::FILE), specifier)
    }

    pub fn loc_in(&self, f: &SourceFile<'_>, offset: u32) -> Loc {
        let offset = offset as usize;
        let line = f.line_starts.partition_point(|&start| start <= offset);
        let start = f.line_starts[line - 1];
        let column = f.text[start..offset.min(f.text.len())].chars().count() + 1;
        Loc {
            file: f.rel.clone(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    }

    pub fn span_text(&self, file: FileId, span: Span) -> &'a str {
        let text = self.files[file].text;
        &text[span.start as usize..(span.end as usize).min(text.len())]
    }
}

fn parse_file<'a>(
    allocator: &'a Allocator,
    rel: String,
    text: String,
    path: &Path,
) -> Result<SourceFile<'a>, Report> {
    let text: &'a str = allocator.alloc_str(&text);
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(allocator, text, source_type).parse();
    if let Some(error) = parsed.diagnostics.into_iter().next() {
        let rendered = error.render_with_source_code(oxc_diagnostics::NamedSource::new(
            rel.clone(),
            text.to_owned(),
        ));
        return Err(miette!("cannot parse {rel}\n{rendered}"));
    }
    let program: &'a Program<'a> = allocator.alloc(parsed.program);
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(program)
        .semantic;
    let mut line_starts = vec![0];
    line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));

    let mut imports = HashMap::new();
    let mut exports = HashMap::new();
    let mut star_exports = Vec::new();
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                let specifier = decl.source.value.as_str().unwrap_or_default().to_owned();
                for spec in decl.specifiers.iter().flatten() {
                    let (local, name) = match spec {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            (&s.local, ImportName::Named(export_name(&s.imported)))
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                            (&s.local, ImportName::Default)
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                            (&s.local, ImportName::Namespace)
                        }
                    };
                    if let Some(symbol) = local.symbol_id.get() {
                        imports.insert(
                            symbol,
                            Import {
                                specifier: specifier.clone(),
                                name,
                            },
                        );
                    }
                }
            }
            Statement::ExportDeclaration(decl) => {
                for (name, symbol) in declared_symbols(&decl.declaration) {
                    exports.insert(name, Export::Local(symbol));
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                for spec in &decl.specifiers {
                    let local = export_name(&spec.local);
                    let symbol = semantic.scoping().get_root_binding(local.as_str().into());
                    if let Some(symbol) = symbol {
                        exports.insert(export_name(&spec.exported), Export::Local(symbol));
                    }
                }
            }
            Statement::ExportFromDeclaration(decl) => {
                let specifier = decl.source.value.as_str().unwrap_or_default().to_owned();
                for spec in &decl.specifiers {
                    let local = export_name(&spec.local);
                    let name = if local == "default" {
                        ImportName::Default
                    } else {
                        ImportName::Named(local)
                    };
                    exports.insert(
                        export_name(&spec.exported),
                        Export::From {
                            specifier: specifier.clone(),
                            name,
                        },
                    );
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                let specifier = decl.source.value.as_str().unwrap_or_default().to_owned();
                match &decl.exported {
                    Some(name) => {
                        exports.insert(
                            export_name(name),
                            Export::From {
                                specifier,
                                name: ImportName::Namespace,
                            },
                        );
                    }
                    None => star_exports.push(specifier),
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                let symbol = match &decl.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        f.id.as_ref().and_then(|id| id.symbol_id.get())
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                        c.id.as_ref().and_then(|id| id.symbol_id.get())
                    }
                    other => other.as_expression().and_then(|e| {
                        let id = e.get_identifier_reference()?;
                        semantic
                            .scoping()
                            .get_reference(id.reference_id.get()?)
                            .symbol_id()
                    }),
                };
                if let Some(symbol) = symbol {
                    exports.insert("default".into(), Export::Local(symbol));
                }
            }
            _ => {}
        }
    }

    Ok(SourceFile {
        rel,
        text,
        program,
        semantic,
        line_starts,
        imports,
        exports,
        star_exports,
    })
}

fn declared_symbols(decl: &Declaration<'_>) -> Vec<(String, SymbolId)> {
    let mut out = Vec::new();
    let mut push = |id: Option<&oxc_ast::ast::BindingIdentifier<'_>>| {
        if let Some(id) = id
            && let Some(symbol) = id.symbol_id.get()
        {
            out.push((id.name.as_str().to_owned(), symbol));
        }
    };
    match decl {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                for id in d.id.get_binding_identifiers() {
                    push(Some(id));
                }
            }
        }
        Declaration::FunctionDeclaration(f) => push(f.id.as_ref()),
        Declaration::ClassDeclaration(c) => push(c.id.as_ref()),
        Declaration::TSEnumDeclaration(e) => push(Some(&e.id)),
        Declaration::TSInterfaceDeclaration(i) => push(Some(&i.id)),
        Declaration::TSTypeAliasDeclaration(t) => push(Some(&t.id)),
        _ => {}
    }
    out
}

pub fn export_name(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(n) => n.name.as_str().to_owned(),
        ModuleExportName::IdentifierReference(n) => n.name.as_str().to_owned(),
        ModuleExportName::StringLiteral(s) => s.value.as_str().unwrap_or_default().to_owned(),
    }
}

/// Loads every `tsconfig.json` of the project, and of the directories above
/// it up to the repository's root, each after the configs it references.
/// oxc_resolver caches a config first loaded as another's reference without
/// that config's own `references`, and discovery then reuses the copy: a
/// package config would lose the `tsconfig.app.json` that owns its files,
/// depending on which import happened to be resolved first.
fn prime_tsconfigs(resolver: &Resolver, root: &Path) {
    let mut configs = Vec::new();
    collect_tsconfigs(root, &mut configs);
    let mut dir = root;
    while !dir.join(".git").exists() {
        let Some(parent) = dir.parent() else { break };
        dir = parent;
        configs.push(dir.join("tsconfig.json"));
    }
    configs.retain(|c| c.is_file());
    configs.sort();
    let mut done = std::collections::HashSet::new();
    for config in configs {
        prime(resolver, config, &mut done);
    }
}

fn prime(resolver: &Resolver, config: PathBuf, done: &mut std::collections::HashSet<PathBuf>) {
    if !done.insert(config.clone()) {
        return;
    }
    let references = fs::read_to_string(&config)
        .ok()
        .and_then(|text| TsConfig::parse(true, &config, &config, text).ok())
        .map(|t| t.references)
        .unwrap_or_default();
    let dir = config.parent().unwrap_or(Path::new("/")).to_path_buf();
    for reference in references {
        let target = normalize(&dir.join(&reference.path));
        let target = if target.is_dir() {
            target.join("tsconfig.json")
        } else {
            target
        };
        if target.is_file() {
            prime(resolver, target, done);
        }
    }
    // A config that does not load is left out; imports under it resolve
    // without it (`resolve_at`).
    let _ = resolver.resolve_tsconfig(&config);
}

fn collect_tsconfigs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if !SKIPPED_DIRS.contains(&name.to_string_lossy().as_ref()) {
                collect_tsconfigs(&path, out);
            }
        } else if name == "tsconfig.json" {
            out.push(path);
        }
    }
}

fn collect_sources(
    root: &Path,
    dir: &Path,
    skipped: &[PathBuf],
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), Report> {
    let entries = fs::read_dir(dir)
        .into_diagnostic()
        .wrap_err_with(|| format!("cannot list {}", dir.display()))?;
    for entry in entries {
        let path = entry.into_diagnostic()?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if SKIPPED_DIRS.contains(&name) || skipped.contains(&normalize(&path)) {
                continue;
            }
            collect_sources(root, &path, skipped, out)?;
        } else if is_source(name) {
            let logical_rel = relative(root, &path);
            out.push((logical_rel, path.canonicalize().into_diagnostic()?));
        }
    }
    Ok(())
}

/// Glob matcher for `/` relative paths supporting `*` (within one segment),
/// `**` (zero or more segments), and `?` (one non-`/` char).
pub(crate) fn matches_path_glob(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    fn seg_match(pat: &str, text: &str) -> bool {
        let p: Vec<char> = pat.chars().collect();
        let t: Vec<char> = text.chars().collect();
        let (mut pi, mut ti) = (0usize, 0usize);
        let mut star: Option<(usize, usize)> = None;
        while ti < t.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star = Some((pi, ti));
                pi += 1;
            } else if let Some((sp, st)) = star {
                pi = sp + 1;
                ti = st + 1;
                star = Some((sp, ti));
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }
    fn rec(pat: &[&str], path: &[&str], memo: &mut HashMap<(usize, usize), bool>) -> bool {
        let key = (pat.len(), path.len());
        if let Some(&v) = memo.get(&key) {
            return v;
        }
        let res = match (pat.first(), path.first()) {
            (None, None) => true,
            (Some(&"**"), _) => {
                rec(&pat[1..], path, memo) || (!path.is_empty() && rec(pat, &path[1..], memo))
            }
            (Some(p), Some(t)) => seg_match(p, t) && rec(&pat[1..], &path[1..], memo),
            _ => false,
        };
        memo.insert(key, res);
        res
    }
    rec(&pat_segs, &path_segs, &mut HashMap::new())
}

/// The files a load of a project reads, for `watch`.
#[derive(Debug, Default)]
pub struct Inputs {
    /// The generated client's directories, from the last schema that parsed:
    /// a schema broken in the middle of an edit does not bring them back.
    skipped: Vec<PathBuf>,
}

impl Inputs {
    /// The Prisma schema files, `anabasis.toml`, the sources, every `.json`
    /// file in the project (a `tsconfig.json` may extend any of them), and
    /// the `tsconfig*.json` and `package.json` files of the directories above
    /// it up to the repository's root, which import resolution may read. Anything wrong here (an
    /// unreadable directory, a schema that does not parse) only changes the
    /// list; the load that follows reports it.
    pub fn list(&mut self, root: &Path) -> Vec<PathBuf> {
        let schema_path = root.join(SCHEMA_PATH);
        if let Some(schema) = fs::read_to_string(&schema_path)
            .ok()
            .and_then(|text| schema::parse(&text).ok())
        {
            self.skipped = schema
                .generator_outputs
                .iter()
                .filter_map(|out| schema_path.parent().map(|p| normalize(&p.join(out))))
                .collect();
        }
        let excludes = fs::read_to_string(root.join(CONFIG_PATH))
            .ok()
            .and_then(|text| config::parse(&text).ok())
            .map(|c| c.project.exclude)
            .unwrap_or_default();
        let mut out = vec![root.join(CONFIG_PATH)];
        collect_prisma_files(&root.join("prisma"), &mut out);
        collect_inputs(root, root, &self.skipped, &excludes, &mut out);
        // Up to the repository's root, or the file system's when there is
        // none. Entries are told apart by name, so nothing else in those
        // directories is ever `stat`ed.
        let mut dir = root;
        while !dir.join(".git").exists() {
            let Some(parent) = dir.parent() else {
                break;
            };
            dir = parent;
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            out.extend(
                entries
                    .flatten()
                    .filter(|e| {
                        let name = e.file_name();
                        let name = name.to_string_lossy();
                        name == "package.json"
                            || (name.starts_with("tsconfig") && name.ends_with(".json"))
                    })
                    .map(|e| e.path()),
            );
        }
        out.sort();
        out.dedup();
        out
    }
}

fn collect_inputs(
    root: &Path,
    dir: &Path,
    skipped: &[PathBuf],
    excludes: &[String],
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if !SKIPPED_DIRS.contains(&name) && !skipped.contains(&normalize(&path)) {
                collect_inputs(root, &path, skipped, excludes, out);
            }
        } else if is_source(name) {
            let rel = relative(root, &path);
            if !excludes.iter().any(|pat| matches_path_glob(pat, &rel)) {
                out.push(path);
            }
        } else if name.ends_with(".json") {
            out.push(path);
        }
    }
}

fn collect_prisma_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_prisma_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "prisma") {
            out.push(path.canonicalize().unwrap_or(path));
        }
    }
}

/// TypeScript the application runs: not declarations, not tests.
fn is_source(name: &str) -> bool {
    let ts = [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|ext| name.ends_with(ext));
    let declaration =
        name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts");
    let test = [".spec.", ".test.", ".e2e-spec."]
        .iter()
        .any(|marker| name.contains(marker));
    ts && !declaration && !test
}

/// Resolves `.` and `..` without touching the file system (the generated
/// client may not exist yet).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn line_offset(text: &str, line: u32) -> usize {
    text.split_inclusive('\n')
        .take(line.saturating_sub(1) as usize)
        .map(str::len)
        .sum()
}
