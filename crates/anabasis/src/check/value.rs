//! TLA+ values as both model checkers print them (`"PAID"`, `<<1, 2>>`,
//! `{"a"}`, `[pc |-> "idle"]`), parsed back so traces can be read.
//!
//! Only the shapes the generated models produce are accepted: strings,
//! integers, booleans, tuples, sets and records.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    Seq(Vec<Value>),
    Set(Vec<Value>),
    Rec(Vec<(String, Value)>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn field(&self, name: &str) -> Option<&Value> {
        match self {
            Value::Rec(fields) => fields.iter().find(|(k, _)| k == name).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn items(&self) -> &[Value] {
        match self {
            Value::Seq(items) | Value::Set(items) => items,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub at: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at byte {}: {}", self.at, self.message)
    }
}

#[cfg(test)]
fn parse(text: &str) -> Result<Value, ParseError> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(p.err("trailing text"));
    }
    Ok(v)
}

/// The value `text` starts with, and the length of its text.
pub fn parse_prefix(text: &str) -> Result<(Value, usize), ParseError> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    let v = p.value()?;
    Ok((v, p.i))
}

struct Parser<'s> {
    s: &'s [u8],
    i: usize,
}

impl Parser<'_> {
    fn err(&self, message: &str) -> ParseError {
        ParseError {
            at: self.i,
            message: message.into(),
        }
    }

    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn eat(&mut self, token: &str) -> bool {
        self.ws();
        if self.s[self.i..].starts_with(token.as_bytes()) {
            self.i += token.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &str) -> Result<(), ParseError> {
        if self.eat(token) {
            Ok(())
        } else {
            Err(self.err(&format!("expected `{token}`")))
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        self.ws();
        match self.s.get(self.i) {
            Some(b'"') => self.string().map(Value::Str),
            Some(b'<') => {
                self.expect("<<")?;
                Ok(Value::Seq(self.list(">>")?))
            }
            Some(b'{') => {
                self.expect("{")?;
                Ok(Value::Set(self.list("}")?))
            }
            Some(b'[') => {
                self.expect("[")?;
                self.record()
            }
            Some(b'-' | b'0'..=b'9') => self.int(),
            Some(b'(') => {
                self.expect("(")?;
                self.function()
            }
            _ if self.eat("TRUE") => Ok(Value::Bool(true)),
            _ if self.eat("FALSE") => Ok(Value::Bool(false)),
            // A model value (`s1`, `k1_2`).
            Some(c) if c.is_ascii_alphabetic() => Ok(Value::Str(self.ident())),
            _ => Err(self.err("expected a value")),
        }
    }

    fn ident(&mut self) -> String {
        let start = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
        {
            self.i += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.i]).into_owned()
    }

    /// `(k1 :> v1 @@ k2 :> v2)`, a function on model values or numbers: a
    /// record with the keys as field names.
    fn function(&mut self) -> Result<Value, ParseError> {
        let mut fields = Vec::new();
        loop {
            let key = match self.value()? {
                Value::Str(k) => k,
                Value::Int(n) => n.to_string(),
                _ => return Err(self.err("expected a key")),
            };
            self.expect(":>")?;
            fields.push((key, self.value()?));
            if self.eat(")") {
                return Ok(Value::Rec(fields));
            }
            self.expect("@@")?;
        }
    }

    fn list(&mut self, close: &str) -> Result<Vec<Value>, ParseError> {
        let mut items = Vec::new();
        if self.eat(close) {
            return Ok(items);
        }
        loop {
            items.push(self.value()?);
            if self.eat(close) {
                return Ok(items);
            }
            self.expect(",")?;
        }
    }

    fn record(&mut self) -> Result<Value, ParseError> {
        let mut fields = Vec::new();
        loop {
            self.ws();
            let start = self.i;
            while self.i < self.s.len()
                && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
            {
                self.i += 1;
            }
            if start == self.i {
                return Err(self.err("expected a field name"));
            }
            let name = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
            self.expect("|->")?;
            fields.push((name, self.value()?));
            if self.eat("]") {
                return Ok(Value::Rec(fields));
            }
            self.expect(",")?;
        }
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1;
        let mut out = Vec::new();
        while let Some(&c) = self.s.get(self.i) {
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|_| self.err("invalid UTF-8")),
                b'\\' => {
                    let escaped = *self.s.get(self.i).ok_or_else(|| self.err("open escape"))?;
                    self.i += 1;
                    out.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        b'f' => 0x0c,
                        other => other,
                    });
                }
                other => out.push(other),
            }
        }
        Err(self.err("unterminated string"))
    }

    fn int(&mut self) -> Result<Value, ParseError> {
        let start = self.i;
        if self.s[self.i] == b'-' {
            self.i += 1;
        }
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i])
            .ok()
            .and_then(|t| t.parse().ok())
            .map(Value::Int)
            .ok_or_else(|| self.err("expected an integer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_the_checkers_print() {
        let v = parse(
            r#"<< [pc |-> "idle", known |-> {"A", "B"}, n |-> -3],
                 [pc |-> "n2", known |-> {}, ok |-> TRUE] >>"#,
        )
        .unwrap();
        let items = v.items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].field("pc"), Some(&Value::Str("idle".into())));
        assert_eq!(items[0].field("known").unwrap().items().len(), 2);
        assert_eq!(items[0].field("n"), Some(&Value::Int(-3)));
        assert_eq!(items[1].field("known"), Some(&Value::Set(vec![])));
        assert_eq!(items[1].field("ok"), Some(&Value::Bool(true)));
        assert_eq!(
            parse(r#""a \"quoted\" one""#).unwrap(),
            Value::Str("a \"quoted\" one".into())
        );
        assert!(parse("<<1, 2").is_err());
        assert!(parse("1 2").is_err());
    }
}
