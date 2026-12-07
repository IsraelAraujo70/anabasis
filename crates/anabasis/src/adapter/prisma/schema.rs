//! A reader for the part of the Prisma schema language anabasis needs:
//! `enum` and `model` blocks, their fields, and the attributes that say how a
//! row is identified (`@id`, `@unique`), what a field defaults to
//! (`@default`) and what the table and columns are called (`@map`, `@@map`).
//! Everything else (`generator` options, `datasource`, `view`, `type`) is
//! skipped, except the client generator's `output`, which tells the project
//! loader where the generated client lives so it can leave it out, and the
//! datasource's `provider`, which says which database adapter applies.
//!
//! Prisma's own parser lives inside the `prisma-engines` monorepo, and `psl`
//! on crates.io is the Public Suffix List, hence this small one.

use std::fmt;

/// 1-based line and column (in characters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    pub enums: Vec<EnumDef>,
    pub models: Vec<ModelDef>,
    /// `output` of each `generator` block, as written.
    pub generator_outputs: Vec<String>,
    /// `provider` of each `datasource` block, with its line.
    pub datasource_providers: Vec<(String, u32)>,
    /// `relationMode = "prisma"`: the database has no foreign keys, so a
    /// required relation does not prove the related row exists.
    pub emulated_relations: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDef {
    pub name: String,
    pub values: Vec<(String, Pos)>,
    /// True if any enum member carries `@map(...)`, changing its raw database
    /// string representation from its Prisma enum member name.
    pub has_mapped_values: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDef {
    pub name: String,
    /// The table name: `@@map("...")`, or the model name.
    pub table: String,
    pub fields: Vec<FieldDef>,
    /// Keys declared on the model, `@@id([...])` and `@@unique([...])`, in
    /// the order written: the fields of each.
    pub block_keys: Vec<Vec<String>>,
}

/// The explicit relation name on a `@relation(...)` attribute, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationName {
    /// No explicit relation name (`@relation(fields: [...], references: [...])` or no `@relation`).
    Unnamed,
    /// An explicit relation name (`@relation("Billing", ...)` or `@relation(name: "Billing", ...)`).
    Named(String),
    /// A `@relation(...)` attribute whose name argument could not be parsed cleanly.
    /// Callers must fail closed and treat the relation's inverse as unknown.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDef {
    pub name: String,
    pub at: Pos,
    /// The type name without `?` or `[]`.
    pub ty: String,
    pub optional: bool,
    pub list: bool,
    pub id: bool,
    pub unique: bool,
    /// The argument of `@default(...)`, as written.
    pub default: Option<String>,
    /// The column name: `@map("...")`, or the field name.
    pub column: String,
    /// For a `Decimal`, the number of decimal places the column keeps:
    /// `@db.Decimal(p, s)` says `s`, `@db.Money` 2, and Prisma's default
    /// on Postgres is `Decimal(65, 30)`. `None` for any other type, and for
    /// `@db.Decimal` with no arguments: a `numeric` that keeps every place.
    pub scale: Option<u32>,
    /// `@relation(fields: [...], references: [...])`: the foreign-key fields
    /// of this model and the fields of `ty` they reference.
    pub relation: Option<(Vec<String>, Vec<String>)>,
    /// For a relation field, the scalar fields of this model it stores in
    /// (`@relation(fields: [...])`): a write through the relation sets them.
    pub relation_fields: Vec<String>,
    /// The explicit name of `@relation("Name", ...)` / `@relation(name: "Name", ...)`.
    pub relation_name: RelationName,
    /// `@updatedAt`: the client sets it to the clock on every create and
    /// update that does not set it.
    pub updated_at: bool,
}

impl Schema {
    pub fn model(&self, name: &str) -> Option<&ModelDef> {
        self.models.iter().find(|m| m.name == name)
    }

    pub fn enum_def(&self, name: &str) -> Option<&EnumDef> {
        self.enums.iter().find(|e| e.name == name)
    }

    /// The unique unambiguous inverse relation field on the target model of
    /// `(model_idx, field_name)` — returning `(target_model_idx, inverse_field_idx)`.
    ///
    /// Returns `None` (fail-closed) whenever the relation cannot be paired
    /// uniquely: non-relation field, unparseable `@relation` name on any edge
    /// between the two models, unnamed self-relation, missing or duplicate
    /// opposite field, or both sides declaring foreign-key `fields: [...]`.
    pub fn inverse_relation(&self, model_idx: usize, field_name: &str) -> Option<(usize, usize)> {
        let model = self.models.get(model_idx)?;
        let field = model.field(field_name)?;
        if field.relation_name == RelationName::Unknown {
            return None;
        }
        let target_idx = self.models.iter().position(|m| m.name == field.ty)?;
        let target = &self.models[target_idx];

        let owns_fk = |f: &FieldDef| f.relation.is_some() || !f.relation_fields.is_empty();

        if target_idx == model_idx {
            // Prisma requires an explicit `@relation("Name")` on self-relations.
            if !matches!(field.relation_name, RelationName::Named(_)) {
                return None;
            }
            // Fail closed if any self-relation field on this model has an unknown name.
            if model
                .fields
                .iter()
                .any(|f| f.ty == model.name && f.relation_name == RelationName::Unknown)
            {
                return None;
            }
            let matching: Vec<(usize, &FieldDef)> = model
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| f.ty == model.name && f.relation_name == field.relation_name)
                .collect();
            if matching.len() != 2 {
                return None;
            }
            let (other_idx, other) = matching.into_iter().find(|(_, f)| f.name != field.name)?;
            if owns_fk(field) && owns_fk(other) {
                return None;
            }
            if !owns_fk(field) && !owns_fk(other) && !(field.list && other.list) {
                return None;
            }
            return Some((target_idx, other_idx));
        }

        // Distinct models: fail closed if any relation field between them has an unknown name.
        if model
            .fields
            .iter()
            .any(|f| f.ty == target.name && f.relation_name == RelationName::Unknown)
            || target
                .fields
                .iter()
                .any(|f| f.ty == model.name && f.relation_name == RelationName::Unknown)
        {
            return None;
        }

        let same_side_count = model
            .fields
            .iter()
            .filter(|f| f.ty == target.name && f.relation_name == field.relation_name)
            .count();
        if same_side_count != 1 {
            return None;
        }

        let opposite: Vec<(usize, &FieldDef)> = target
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| f.ty == model.name && f.relation_name == field.relation_name)
            .collect();
        if opposite.len() != 1 {
            return None;
        }
        let (other_idx, other) = opposite[0];
        if owns_fk(field) && owns_fk(other) {
            return None;
        }
        if !owns_fk(field) && !owns_fk(other) && !(field.list && other.list) {
            return None;
        }
        Some((target_idx, other_idx))
    }
}

impl ModelDef {
    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Single-field foreign keys, in schema order: the field (its position
    /// is the foreign-key field's), the model it references and the
    /// referenced field.
    pub fn relations(&self) -> Vec<(&FieldDef, &str, &str)> {
        let mut out = Vec::new();
        for f in &self.fields {
            if let Some((fields, refs)) = &f.relation
                && let ([fk], [target]) = (fields.as_slice(), refs.as_slice())
                && let Some(fk) = self.field(fk)
            {
                out.push((fk, f.ty.as_str(), target.as_str()));
            }
        }
        out.sort_by_key(|(fk, ..)| (fk.at.line, fk.at.column));
        out
    }

    /// The relation field (`seat Seat @relation(fields: [seatId], ...)`)
    /// whose foreign key is `fk`.
    pub fn relation_field(&self, fk: &str) -> Option<&str> {
        self.fields.iter().find_map(|f| match &f.relation {
            Some((fields, _)) if fields.len() == 1 && fields[0] == fk => Some(f.name.as_str()),
            _ => None,
        })
    }

    /// Fields that identify one row on their own: `@id` first, then
    /// `@unique` (or a `@@unique` / `@@id` of that field alone).
    pub fn unique_fields(&self) -> impl Iterator<Item = &FieldDef> {
        let alone = |f: &FieldDef| {
            self.block_keys
                .iter()
                .any(|k| k.len() == 1 && k[0] == f.name)
        };
        let ids = self.fields.iter().filter(|f| f.id);
        ids.chain(
            self.fields
                .iter()
                .filter(move |f| (f.unique || alone(f)) && !f.id),
        )
    }

    /// Every unique key of the model, as the fields it is made of: `@id` and
    /// `@unique` fields in field order, then `@@id` and `@@unique` in the
    /// order written (a key written twice is listed once).
    pub fn keys(&self) -> Vec<Vec<String>> {
        let mut keys: Vec<Vec<String>> = Vec::new();
        let fields = self.fields.iter().filter(|f| f.id || f.unique);
        for k in fields
            .map(|f| vec![f.name.clone()])
            .chain(self.block_keys.iter().cloned())
        {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        keys
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    pub line: u32,
    pub message: String,
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for SchemaError {}

enum Block {
    Enum(EnumDef),
    Model(ModelDef),
    Generator,
    Datasource,
    Other,
}

pub fn parse(text: &str) -> Result<Schema, SchemaError> {
    let mut schema = Schema {
        enums: Vec::new(),
        models: Vec::new(),
        generator_outputs: Vec::new(),
        datasource_providers: Vec::new(),
        emulated_relations: false,
    };
    let text = blank_block_comments(text)?;
    let mut open: Option<(Block, u32)> = None;
    for (index, raw) in text.lines().enumerate() {
        let line_no = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let line = strip_comment(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((block, _)) = &mut open else {
            let Some(header) = trimmed.strip_suffix('{') else {
                return Err(SchemaError {
                    line: line_no,
                    message: format!(
                        "expected a block header like `model Name {{`, found `{trimmed}`"
                    ),
                });
            };
            let mut words = header.split_whitespace();
            let (keyword, name) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            if name.is_empty() || words.next().is_some() {
                return Err(SchemaError {
                    line: line_no,
                    message: format!("expected `<keyword> <Name> {{`, found `{trimmed}`"),
                });
            }
            let block = match keyword {
                "enum" => Block::Enum(EnumDef {
                    name: name.into(),
                    values: Vec::new(),
                    has_mapped_values: false,
                }),
                "model" => Block::Model(ModelDef {
                    name: name.into(),
                    table: name.into(),
                    fields: Vec::new(),
                    block_keys: Vec::new(),
                }),
                "generator" => Block::Generator,
                "datasource" => Block::Datasource,
                _ => Block::Other,
            };
            open = Some((block, line_no));
            continue;
        };
        if trimmed == "}" {
            if let Some((block, _)) = open.take() {
                match block {
                    Block::Enum(e) => schema.enums.push(e),
                    Block::Model(m) => schema.models.push(m),
                    Block::Generator | Block::Datasource | Block::Other => {}
                }
            }
            continue;
        }
        match block {
            Block::Enum(e) => {
                if trimmed.starts_with("@@") {
                    continue;
                }
                let name = first_word(trimmed);
                if trimmed[name.len()..].contains("@map") {
                    e.has_mapped_values = true;
                }
                e.values.push((name.into(), pos_of(raw, name, line_no)));
            }
            Block::Model(m) => {
                if let Some(attr) = trimmed.strip_prefix("@@") {
                    if let Some(table) = attr.strip_prefix("map").and_then(string_arg) {
                        m.table = table;
                    }
                    let name = &attr[..attr
                        .find(|c: char| !c.is_ascii_alphanumeric())
                        .unwrap_or(attr.len())];
                    if name == "unique" || name == "id" {
                        let key = key_fields(&attr[name.len()..]).ok_or_else(|| SchemaError {
                            line: line_no,
                            message: format!("`@@{name}` whose fields cannot be read"),
                        })?;
                        // A key with an argument we do not know is no key: the
                        // model then lets more rows in, never fewer.
                        m.block_keys.extend(key);
                    }
                    continue;
                }
                m.fields.push(parse_field(raw, trimmed, line_no)?);
            }
            Block::Generator => {
                let mut kv = trimmed.splitn(2, '=');
                if let (Some(key), Some(value)) = (kv.next(), kv.next())
                    && key.trim() == "output"
                    && let Some(output) = unquote(value.trim())
                {
                    schema.generator_outputs.push(output);
                }
            }
            Block::Datasource => {
                let mut kv = trimmed.splitn(2, '=');
                if let (Some(key), Some(value)) = (kv.next(), kv.next()) {
                    let value = value.trim();
                    let value = unquote(value).unwrap_or_else(|| value.to_owned());
                    match key.trim() {
                        "provider" => schema.datasource_providers.push((value, line_no)),
                        "relationMode" => schema.emulated_relations |= value == "prisma",
                        _ => {}
                    }
                }
            }
            Block::Other => {}
        }
    }
    if let Some((_, line)) = open {
        return Err(SchemaError {
            line,
            message: "block is never closed".into(),
        });
    }
    Ok(schema)
}

fn parse_field(raw: &str, trimmed: &str, line: u32) -> Result<FieldDef, SchemaError> {
    let mut rest = trimmed;
    let name = first_word(rest);
    rest = rest[name.len()..].trim_start();
    let ty_word = first_word(rest);
    if ty_word.is_empty() {
        return Err(SchemaError {
            line,
            message: format!("field `{name}` has no type"),
        });
    }
    rest = rest[ty_word.len()..].trim_start();
    let (ty, optional, list) = if let Some(t) = ty_word.strip_suffix('?') {
        (t, true, false)
    } else if let Some(t) = ty_word.strip_suffix("[]") {
        (t, false, true)
    } else {
        (ty_word, false, false)
    };
    let mut field = FieldDef {
        name: name.into(),
        at: pos_of(raw, name, line),
        ty: ty.into(),
        optional,
        list,
        id: false,
        unique: false,
        default: None,
        column: name.into(),
        scale: (ty == "Decimal").then_some(30),
        relation: None,
        relation_fields: Vec::new(),
        relation_name: RelationName::Unnamed,
        updated_at: false,
    };
    let mut saw_relation = false;
    for (attr, args) in attributes(rest) {
        match attr {
            "id" => field.id = true,
            "unique" => field.unique = true,
            "default" => field.default = args.map(|a| a.trim().to_owned()),
            "relation" => {
                if saw_relation {
                    field.relation_name = RelationName::Unknown;
                } else {
                    saw_relation = true;
                    match args {
                        Some(a) => {
                            let parsed = parse_relation_attr(a);
                            field.relation = parsed.relation;
                            field.relation_fields = parsed.fields;
                            field.relation_name = parsed.name;
                        }
                        None => {
                            field.relation = None;
                            field.relation_fields = Vec::new();
                            field.relation_name = RelationName::Unnamed;
                        }
                    }
                }
            }
            "updatedAt" => field.updated_at = true,
            "map" => {
                if let Some(column) = args.and_then(|a| unquote(a.trim())) {
                    field.column = column;
                }
            }
            "db.Decimal" if field.scale.is_some() => {
                // `Decimal(p)` is `Decimal(p, 0)`; no arguments, a `numeric`
                // that keeps every place (`None`).
                field.scale = args.map(str::trim).filter(|a| !a.is_empty()).map(|a| {
                    a.split(',')
                        .nth(1)
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0)
                });
            }
            "db.Money" if field.scale.is_some() => field.scale = Some(2),
            _ => {}
        }
    }
    Ok(field)
}

struct RelationAttr {
    relation: Option<(Vec<String>, Vec<String>)>,
    fields: Vec<String>,
    name: RelationName,
}

/// Parses all `@relation(...)` arguments using a single token-aware splitter
/// (handling whitespace before `:`, strings containing `:` or `,`, and
/// bracketed identifier lists). Fails closed to [`RelationName::Unknown`] on
/// any syntax it cannot read unambiguously.
fn parse_relation_attr(args: &str) -> RelationAttr {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return RelationAttr {
            relation: None,
            fields: Vec::new(),
            name: RelationName::Unnamed,
        };
    }
    let Some(parts) = split_top_level_args(trimmed) else {
        return RelationAttr {
            relation: None,
            fields: Vec::new(),
            name: RelationName::Unknown,
        };
    };
    let mut name: Option<String> = None;
    let mut fields: Option<Vec<String>> = None;
    let mut references: Option<Vec<String>> = None;
    let mut unknown = false;
    for (idx, part) in parts.iter().enumerate() {
        let part = part.trim();
        if part.is_empty() {
            unknown = true;
            continue;
        }
        if let Some(colon) = find_top_level_colon(part) {
            let key = part[..colon].trim();
            let val = part[colon + 1..].trim();
            match key {
                "name" => match unquote_plain(val) {
                    Some(s) if name.is_none() => name = Some(s),
                    _ => unknown = true,
                },
                "fields" => match parse_ident_list(val) {
                    Some(list) if fields.is_none() => fields = Some(list),
                    _ => unknown = true,
                },
                "references" => match parse_ident_list(val) {
                    Some(list) if references.is_none() => references = Some(list),
                    _ => unknown = true,
                },
                "map" | "onDelete" | "onUpdate" => {}
                _ => unknown = true,
            }
        } else if idx == 0 {
            match unquote_plain(part) {
                Some(s) => name = Some(s),
                None => unknown = true,
            }
        } else {
            unknown = true;
        }
    }
    let relation_fields = fields.clone().unwrap_or_default();
    let relation = match (fields, references) {
        (Some(f), Some(r)) => Some((f, r)),
        _ => None,
    };
    let relation_name = if unknown {
        RelationName::Unknown
    } else {
        match name {
            Some(s) => RelationName::Named(s),
            None => RelationName::Unnamed,
        }
    };
    RelationAttr {
        relation,
        fields: relation_fields,
        name: relation_name,
    }
}

/// Parses `[a, b]` into non-empty trimmed identifier names.
fn parse_ident_list(val: &str) -> Option<Vec<String>> {
    let inner = val.strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return None;
        }
        out.push(item.to_owned());
    }
    (!out.is_empty()).then_some(out)
}

/// Splits comma-separated attribute arguments at bracket/paren depth 0 outside
/// string literals. Returns `None` on unbalanced quotes or brackets.
fn split_top_level_args(text: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_string || depth != 0 {
        return None;
    }
    out.push(&text[start..]);
    Some(out)
}

/// Position of the first `:` outside string literals and brackets.
fn find_top_level_colon(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Unquotes a plain double-quoted string with no backslash escapes or inner
/// quotes. Returns `None` on anything else so callers fail closed.
fn unquote_plain(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains('\\') || inner.contains('"') {
        return None;
    }
    Some(inner.to_owned())
}

/// `@name` or `@name(args)` attributes on a field line, with balanced
/// parentheses and string literals inside the arguments.
fn attributes(mut rest: &str) -> Vec<(&str, Option<&str>)> {
    let mut out = Vec::new();
    while let Some(start) = rest.find('@') {
        rest = &rest[start + 1..];
        let name_len = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(rest.len());
        let name = &rest[..name_len];
        rest = &rest[name_len..];
        // `@default (x)` and `@default/* c */(x)` take arguments too.
        let args = rest.trim_start();
        if args.starts_with('(') {
            rest = args;
            let close = matching_paren(rest).unwrap_or(rest.len() - 1);
            out.push((name, Some(&rest[1..close])));
            rest = &rest[(close + 1).min(rest.len())..];
        } else {
            out.push((name, None));
        }
    }
    out
}

fn matching_paren(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// `("x")` → `x`.
fn string_arg(text: &str) -> Option<String> {
    let inner = text.trim().strip_prefix('(')?.strip_suffix(')')?;
    let first = inner.split(',').next()?.trim();
    let first = first.strip_prefix("name:").map_or(first, str::trim);
    unquote(first)
}

/// The fields of `([a, b], name: "x")` or `(fields: [a, b])`; a field may
/// carry arguments (`a(sort: Desc)`). `None` when the fields cannot be read;
/// `Some(None)` when an argument after the list is not one that leaves the
/// key whole (`name`, `map`, `clustered`): an argument we do not know may
/// narrow it (a partial index), and a key the model trusts too far hides a
/// second row.
fn key_fields(text: &str) -> Option<Option<Vec<String>>> {
    let inner = text.trim().strip_prefix('(')?.strip_suffix(')')?.trim();
    let inner = inner.strip_prefix("fields:").map_or(inner, str::trim);
    let list = inner.strip_prefix('[')?;
    let close = list.find(']')?;
    let rest = list[close + 1..].trim();
    let known = rest
        .split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .all(|a| {
            let name = a.split(':').next().unwrap_or("").trim();
            matches!(name, "name" | "map" | "clustered") && a.contains(':')
        });
    if !known {
        return Some(None);
    }
    let list = &list[..close];
    let fields: Vec<String> = list
        .split(',')
        .map(|f| {
            let f = f.trim();
            f[..f.find('(').unwrap_or(f.len())].trim().to_owned()
        })
        .filter(|f| !f.is_empty())
        .collect();
    (!fields.is_empty()).then_some(Some(fields))
}

fn unquote(text: &str) -> Option<String> {
    text.strip_prefix('"')?.strip_suffix('"').map(str::to_owned)
}

fn first_word(text: &str) -> &str {
    let end = text
        .find(|c: char| c.is_whitespace() || c == '@')
        .unwrap_or(text.len());
    &text[..end]
}

/// Replaces every `/* ... */` comment (Prisma accepts them, and `/** */`
/// doc comments are common) with spaces, keeping its line breaks, so every
/// line, and every column counted in characters, stays where it was. A `/*`
/// inside a string literal or after `//` opens nothing; one never closed is
/// an error, as it is for Prisma.
fn blank_block_comments(text: &str) -> Result<String, SchemaError> {
    let mut out = String::with_capacity(text.len());
    let (mut line, mut opened) = (1u32, 0u32);
    let mut chars = text.chars().peekable();
    let (mut in_string, mut in_line_comment, mut in_block) = (false, false, false);
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                out.push_str("  ");
                in_block = false;
            } else {
                line += u32::from(c == '\n');
                out.push(if c == '\n' || c == '\r' { c } else { ' ' });
            }
            continue;
        }
        match c {
            '\n' => {
                line += 1;
                (in_string, in_line_comment, escaped) = (false, false, false);
            }
            _ if in_line_comment => {}
            _ if in_string => match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            },
            '"' => in_string = true,
            '/' if chars.peek() == Some(&'/') => in_line_comment = true,
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push_str("  ");
                (in_block, opened) = (true, line);
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    if in_block {
        return Err(SchemaError {
            line: opened,
            message: "comment is never closed".into(),
        });
    }
    Ok(out)
}

/// Drops a `//` comment that is not inside a string literal.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut prev = '\0';
    for (i, c) in line.char_indices() {
        match c {
            '"' if prev != '\\' => in_string = !in_string,
            '/' if !in_string && prev == '/' => return &line[..i - 1],
            _ => {}
        }
        prev = c;
    }
    line
}

fn pos_of(raw: &str, word: &str, line: u32) -> Pos {
    let byte = raw.find(word).unwrap_or(0);
    let column = raw[..byte].chars().count() + 1;
    Pos {
        line,
        column: u32::try_from(column).unwrap_or(u32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"
generator client {
  provider = "prisma-client"
  output   = "../src/generated/prisma" // generated code
}

datasource db {
  provider = "postgresql"
}

/// Where an order is.
enum OrderStatus {
  PENDING
  PAID   @map("paid")
  @@map("order_status")
}

model Order {
  id         String      @id @default(uuid())
  ref        String      @unique @map("order_ref")
  status     OrderStatus @default(PENDING)
  note       String?     @default("a // b")
  items      Item[]
  @@map("orders")
}
"#;

    #[test]
    fn reads_enums_models_and_the_attributes_that_matter() {
        let schema = parse(SCHEMA).unwrap();
        assert_eq!(schema.generator_outputs, ["../src/generated/prisma"]);
        assert_eq!(schema.datasource_providers, [("postgresql".to_owned(), 8)]);
        let status = schema.enum_def("OrderStatus").unwrap();
        let values: Vec<_> = status.values.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(values, ["PENDING", "PAID"]);
        assert_eq!(
            status.values[1].1,
            Pos {
                line: 14,
                column: 3
            }
        );

        let order = schema.model("Order").unwrap();
        assert_eq!(order.table, "orders");
        let field = order.field("status").unwrap();
        assert_eq!(
            (field.ty.as_str(), field.default.as_deref()),
            ("OrderStatus", Some("PENDING"))
        );
        assert_eq!(
            field.at,
            Pos {
                line: 21,
                column: 3
            }
        );
        let ref_field = order.field("ref").unwrap();
        assert!(ref_field.unique && !ref_field.id);
        assert_eq!(ref_field.column, "order_ref");
        assert_eq!(
            order.field("note").unwrap().default.as_deref(),
            Some("\"a // b\"")
        );
        assert!(order.field("note").unwrap().optional);
        assert!(order.field("items").unwrap().list);
        let unique: Vec<_> = order.unique_fields().map(|f| f.name.as_str()).collect();
        assert_eq!(unique, ["id", "ref"]);
    }

    #[test]
    fn reads_every_unique_key_composite_ones_included() {
        let schema = parse(
            r#"
model Seat {
  id      String @id @default(uuid())
  code    String @unique
  showId  String
  row     Int
  number  Int
  orderId String
  @@unique([showId, row(sort: Desc), number], name: "place")
  @@unique(fields: [orderId])
  @@unique([code])
  @@index([showId])
  @@unique([row], where: { number: 1 })
}
"#,
        )
        .unwrap();
        let seat = schema.model("Seat").unwrap();
        assert_eq!(
            seat.keys(),
            [
                vec!["id"],
                vec!["code"],
                vec!["showId", "row", "number"],
                vec!["orderId"]
            ]
        );
        // A key of one field identifies a row, however it is written.
        let unique: Vec<_> = seat.unique_fields().map(|f| f.name.as_str()).collect();
        assert_eq!(unique, ["id", "code", "orderId"]);
        assert!(parse("model A {\n  id String @id\n  @@unique()\n}\n").is_err());
    }

    #[test]
    fn block_comments_change_nothing_and_move_nothing() {
        let with = r#"
/** The datasource. */
datasource db {
  provider = "postgresql" /* inline */
}

/**
 * Where an order is.
 */
enum OrderStatus {
  /** New. */
  PENDING
  PAID /** Paid. */ @map("paid")
}

/** An order. */ model Order {
  id     String      @id /* the key */ @default(uuid())
  /**
   * A note, with a "quote" and a // inside.
   */
  note   String?     @default("a /* b */ c")
  ref    String      // see /* not a comment
  status OrderStatus @default(PENDING) /**/
}
"#;
        let without = r#"

datasource db {
  provider = "postgresql"
}




enum OrderStatus {

  PENDING
  PAID @map("paid")
}

model Order {
  id     String      @id @default(uuid())



  note   String?     @default("a /* b */ c")
  ref    String
  status OrderStatus @default(PENDING)
}
"#;
        let (with, without) = (parse(with).unwrap(), parse(without).unwrap());
        // Positions too: a field keeps its line and column.
        let order = with.model("Order").unwrap();
        assert_eq!(
            order.field("note").unwrap().at,
            Pos {
                line: 21,
                column: 3
            }
        );
        assert_eq!(
            order.field("note").unwrap().default.as_deref(),
            Some("\"a /* b */ c\"")
        );
        assert_eq!(with.models, without.models);
        assert_eq!(with.enums[0].values.len(), 2);
        assert_eq!(
            with.enums[0]
                .values
                .iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>(),
            without.enums[0]
                .values
                .iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        );
        assert_eq!(with.datasource_providers, without.datasource_providers);
        // A comment that never closes is an error at its start, inside a
        // block or after the last one.
        assert_eq!(
            parse("model A {\n  id String @id /* open\n}\n")
                .unwrap_err()
                .line,
            2
        );
        let err = parse("model A {\n  id String @id\n}\n/* open\nmodel B {\n  id String @id\n}\n");
        assert_eq!(err.unwrap_err().line, 4);
        // A comment between an attribute and its arguments hides nothing.
        let s = parse("model A {\n  id String @id @default/* c */(uuid())\n}\n").unwrap();
        assert_eq!(s.models[0].fields[0].default.as_deref(), Some("uuid()"));
    }

    #[test]
    fn an_unclosed_block_is_an_error_at_its_header() {
        let err = parse("model A {\n  id String @id\n").unwrap_err();
        assert_eq!(err.line, 1);
    }
}
