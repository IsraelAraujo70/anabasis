//! TLC configuration (.cfg) file parser (port of cfg.ts).
use crate::intern::*;
use crate::value::*;

pub struct ConstDef {
    pub name: String,
    pub value: Option<Value>,
    pub subst: Option<String>,
    pub module: Option<String>,
    pub args: Option<Vec<Value>>,
}

#[derive(Default)]
pub struct Config {
    pub constants: Vec<ConstDef>,
    pub init: Option<String>,
    pub next: Option<String>,
    pub spec: Option<String>,
    pub invariants: Vec<String>,
    pub properties: Vec<String>,
    pub constraints: Vec<String>,
    pub action_constraints: Vec<String>,
    pub symmetry: Option<String>,
    pub view: Option<String>,
    pub alias: Option<String>,
    pub postconditions: Vec<String>,
    pub possible: Vec<String>,
    pub check_deadlock: Option<bool>,
}

fn is_section(s: &str) -> bool {
    matches!(
        s,
        "CONSTANT" | "CONSTANTS" | "INIT" | "NEXT" | "SPECIFICATION" | "INVARIANT" | "INVARIANTS" | "PROPERTY" | "PROPERTIES" | "CONSTRAINT"
            | "CONSTRAINTS" | "ACTION_CONSTRAINT" | "ACTION_CONSTRAINTS" | "SYMMETRY" | "VIEW" | "CHECK_DEADLOCK" | "ALIAS" | "POSTCONDITION"
            | "POSTCONDITIONS" | "_POSSIBLE" | "_PERIODIC" | "_RL_REWARD" | "TYPE" | "TYPE_CONSTRAINT"
    )
}

const OPCHARS: &str = "+-*/^&|%$#?@<>:.~=";
fn opcanon(s: &str) -> &str {
    match s {
        "\\circ" => "\\o",
        "\\leq" | "=<" => "<=",
        "\\geq" => ">=",
        "#" | "\\neq" => "/=",
        "\\union" => "\\cup",
        "\\intersect" => "\\cap",
        _ => s,
    }
}

#[derive(PartialEq, Clone, Copy)]
enum CT {
    Id,
    Num,
    Str,
    Sym,
    Eof,
}
struct CTok {
    t: CT,
    v: String,
    line: u32,
}

fn tokenize(src: &str) -> Vec<CTok> {
    let s: Vec<char> = src.chars().collect();
    let n = s.len();
    let at = |i: usize| -> char { if i < n { s[i] } else { '\0' } };
    let mut out = vec![];
    let (mut i, mut line) = (0usize, 1u32);
    while i < n {
        let c = s[i];
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '\\' && at(i + 1) == '*' {
            while i < n && s[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '(' && at(i + 1) == '*' {
            let mut depth = 1;
            i += 2;
            while i < n && depth > 0 {
                if s[i] == '\n' {
                    line += 1;
                }
                if s[i] == '(' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else if s[i] == '*' && at(i + 1) == ')' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if c == '"' {
            let mut j = i + 1;
            let mut st = String::new();
            while j < n && s[j] != '"' {
                if s[j] == '\\' {
                    j += 1;
                }
                if j < n {
                    st.push(s[j]);
                }
                j += 1;
            }
            out.push(CTok { t: CT::Str, v: st, line });
            i = j + 1;
            continue;
        }
        // /^-?\d+(?![A-Za-z_])/
        {
            let mut j = i;
            if at(j) == '-' {
                j += 1;
            }
            let ds = j;
            while at(j).is_ascii_digit() {
                j += 1;
            }
            if j > ds {
                let follow = at(j);
                if follow.is_ascii_alphabetic() || follow == '_' {
                    j -= 1; // backtrack one digit: the lookahead then sees a digit
                }
                if j > ds {
                    out.push(CTok { t: CT::Num, v: s[i..j].iter().collect(), line });
                    i = j;
                    continue;
                }
            }
        }
        if c.is_ascii_alphanumeric() || c == '_' || c == '!' {
            let mut j = i;
            while at(j).is_ascii_alphanumeric() || at(j) == '_' || at(j) == '!' {
                j += 1;
            }
            out.push(CTok { t: CT::Id, v: s[i..j].iter().collect(), line });
            i = j;
            continue;
        }
        if c == '<' && at(i + 1) == '-' {
            out.push(CTok { t: CT::Sym, v: "<-".into(), line });
            i += 2;
            continue;
        }
        // operator symbols (e.g. `++ <- PlusPlus`, `\o <- +`)
        if c == '\\' && at(i + 1).is_ascii_alphabetic() {
            let mut j = i + 1;
            while at(j).is_ascii_alphabetic() {
                j += 1;
            }
            let w: String = s[i..j].iter().collect();
            out.push(CTok { t: CT::Id, v: opcanon(&w).to_string(), line });
            i = j;
            continue;
        }
        if c != '=' && OPCHARS.contains(c) {
            let mut j = i;
            while j < n && OPCHARS.contains(s[j]) && !(s[j] == '<' && at(j + 1) == '-' && j > i) {
                j += 1;
            }
            let sym: String = s[i..j].iter().collect();
            if sym != "<" || at(j) != '-' {
                out.push(CTok { t: CT::Id, v: opcanon(&sym).to_string(), line });
                i = j;
                continue;
            }
        }
        out.push(CTok { t: CT::Sym, v: c.to_string(), line });
        i += 1;
    }
    out.push(CTok { t: CT::Eof, v: "<EOF>".into(), line });
    out
}

struct P {
    toks: Vec<CTok>,
    p: usize,
}
impl P {
    fn fail<T>(&self, msg: String) -> R<T> {
        err("config", format!("TLC found an error in the configuration file at line {}\n{}", self.toks[self.p.min(self.toks.len() - 1)].line, msg))
    }
    fn t(&self) -> &CTok {
        &self.toks[self.p.min(self.toks.len() - 1)]
    }
    fn is_sym(&self, v: &str) -> bool {
        self.t().t == CT::Sym && self.t().v == v
    }
    fn is_id(&self, v: &str) -> bool {
        self.t().t == CT::Id && self.t().v == v
    }
    fn is_sec(&self) -> bool {
        self.t().t == CT::Id && is_section(&self.t().v)
    }
    fn parse_value(&mut self) -> R<Value> {
        let (t, v) = (self.t().t, self.t().v.clone());
        self.p += 1;
        match t {
            // (TLC reads it with Integer.parseInt, before it reads the modules)
            CT::Num => {
                return match v.parse::<i32>() {
                    Ok(n) => Ok(Value::Int(n as i64)),
                    Err(_) => err(
                        "number",
                        format!("TLC threw an unexpected exception.\nThis was probably caused by an error in the spec or model.\nSee the User Output or TLC Console for clues to what happened.\nThe exception was a java.lang.NumberFormatException\n: For input string: \"{}\"", v),
                    ),
                }
            }
            CT::Str => return Ok(Value::Str(str_id(&v))),
            CT::Id => {
                return Ok(match v.as_str() {
                    "TRUE" => Value::Bool(true),
                    "FALSE" => Value::Bool(false),
                    _ => Value::Model(model_value(&v)),
                })
            }
            CT::Sym if v == "{" => {
                let mut items = vec![];
                if self.is_sym("}") {
                    self.p += 1;
                    return mk_set(items);
                }
                loop {
                    items.push(self.parse_value()?);
                    if self.is_sym("}") {
                        self.p += 1;
                        break;
                    }
                    if !self.is_sym(",") {
                        return self.fail(format!("Expected ',' or '}}' but found '{}'", self.t().v));
                    }
                    self.p += 1;
                }
                return mk_set(items);
            }
            _ => {}
        }
        self.p -= 1;
        self.fail(format!("Unexpected token '{}' in a constant value", v))
    }
    fn names(&mut self, into: &mut Vec<String>) {
        while self.t().t == CT::Id && !self.is_sec() {
            into.push(self.t().v.clone());
            self.p += 1;
        }
    }
    fn one(&mut self, what: &str) -> R<String> {
        if self.t().t != CT::Id || self.is_sec() {
            return self.fail(format!("Expected an identifier after {}", what));
        }
        let v = self.t().v.clone();
        self.p += 1;
        Ok(v)
    }
    /// The name after a keyword that may be given once (ModelConfig.parse; the line is the keyword's).
    fn once(&mut self, slot: &mut Option<String>, kw: &str) -> R<()> {
        let at = self.p - 1;
        if slot.replace(self.one(kw)?).is_some() {
            self.p = at;
            return self.fail(format!("The keyword {} appeared twice.", kw));
        }
        Ok(())
    }
    fn module_opt(&mut self) -> R<Option<String>> {
        if self.is_sym("[") {
            self.p += 1;
            let m = self.t().v.clone();
            self.p += 1;
            if !self.is_sym("]") {
                return self.fail("It was expecting ], but did not find it.".into());
            }
            self.p += 1;
            return Ok(Some(m));
        }
        Ok(None)
    }
}

pub fn parse_config(src: &str) -> R<Config> {
    let mut p = P { toks: tokenize(src), p: 0 };
    let mut cfg = Config::default();
    while p.t().t != CT::Eof {
        let kw = p.t().v.clone();
        if !p.is_sec() {
            return p.fail(format!("Unexpected token '{}'; expected a configuration keyword", kw));
        }
        p.p += 1;
        match kw.as_str() {
            "CONSTANT" | "CONSTANTS" => {
                while p.t().t == CT::Id && !p.is_sec() {
                    let name = p.t().v.clone();
                    p.p += 1;
                    let mut args = None;
                    if p.is_sym("(") {
                        p.p += 1;
                        let mut a = vec![];
                        loop {
                            a.push(p.parse_value()?);
                            if p.is_sym(")") {
                                p.p += 1;
                                break;
                            }
                            if !p.is_sym(",") {
                                return p.fail(format!("Expected ',' or ')' but found '{}'", p.t().v));
                            }
                            p.p += 1;
                        }
                        args = Some(a);
                    }
                    if p.is_sym("=") {
                        p.p += 1;
                        let module = p.module_opt()?;
                        let value = p.parse_value()?;
                        cfg.constants.push(ConstDef { name, value: Some(value), subst: None, module, args });
                    } else if p.is_sym("<-") {
                        p.p += 1;
                        let module = p.module_opt()?;
                        let subst = p.t().v.clone();
                        p.p += 1;
                        cfg.constants.push(ConstDef { name, value: None, subst: Some(subst), module, args: None });
                    } else {
                        return p.fail(format!("Expected '=' or '<-' after constant {} but found '{}'", name, p.t().v));
                    }
                }
            }
            "INIT" => p.once(&mut cfg.init, "INIT")?,
            "NEXT" => p.once(&mut cfg.next, "NEXT")?,
            "SPECIFICATION" => p.once(&mut cfg.spec, "SPECIFICATION")?,
            "INVARIANT" | "INVARIANTS" => p.names(&mut cfg.invariants),
            "PROPERTY" | "PROPERTIES" => p.names(&mut cfg.properties),
            "CONSTRAINT" | "CONSTRAINTS" => p.names(&mut cfg.constraints),
            "ACTION_CONSTRAINT" | "ACTION_CONSTRAINTS" => p.names(&mut cfg.action_constraints),
            "SYMMETRY" => p.once(&mut cfg.symmetry, "SYMMETRY")?,
            "VIEW" => p.once(&mut cfg.view, "VIEW")?,
            "ALIAS" => p.once(&mut cfg.alias, "ALIAS")?,
            "POSTCONDITION" | "POSTCONDITIONS" => p.names(&mut cfg.postconditions),
            "_POSSIBLE" => p.names(&mut cfg.possible),
            "CHECK_DEADLOCK" => {
                let at = p.p - 1;
                let on = p.is_id("TRUE");
                if !on && !p.is_id("FALSE") && p.t().t != CT::Eof {
                    return p.fail("It was expecting TRUE or FALSE, but did not find it.".into());
                }
                p.one("CHECK_DEADLOCK")?;
                if cfg.check_deadlock.replace(on).is_some() {
                    p.p = at;
                    return p.fail("The keyword CHECK_DEADLOCK appeared twice.".into());
                }
            }
            _ => p.names(&mut vec![]),
        }
    }
    Ok(cfg)
}
