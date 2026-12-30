use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

// -----------------------------------------------------------------------------
// Conditions & Save specs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub path: String,
    /// `equals: null` deserializes as `Some(Value::Null)` (present and null),
    /// whereas an omitted `equals` field deserializes as `None`.
    #[serde(
        default,
        deserialize_with = "deserialize_present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub equals: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exists: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<Occurrences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gt: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gte: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lt: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lte: Option<serde_json::Number>,
    /// One of these, compared as TypeScript does: `10` and `10.0` are the same number. Only a file of
    /// `test(...)` gives it, and no YAML has it.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub same: Option<Vec<serde_json::Value>>,
    /// The field is not there, and what would have it is an object, or a list. Also only of a file of
    /// `test(...)`.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub undefined: Option<bool>,
    /// `toContain` of a file of `test(...)`, which looks at a text and at a list each in its way.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub includes: Option<Includes>,
}

/// A piece of a text, or an item of a list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Includes {
    pub item: serde_json::Value,
    /// How many times, or at least once.
    pub times: Option<usize>,
    pub not: bool,
    /// Looks in the JSON of the value, as one text: `JSON.stringify(...)`.
    pub in_json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Occurrences {
    pub needle: String,
    pub count: usize,
}

fn deserialize_present_value<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operator<'a> {
    Equals(&'a serde_json::Value),
    OneOf(&'a [serde_json::Value]),
    Contains(&'a str),
    NotContains(&'a str),
    Exists(bool),
    Length(usize),
    Occurrences(&'a str, usize),
    Gt(&'a serde_json::Number),
    Gte(&'a serde_json::Number),
    Lt(&'a serde_json::Number),
    Lte(&'a serde_json::Number),
    Same(&'a [serde_json::Value]),
    Undefined,
    Includes(&'a Includes),
}

impl Condition {
    pub fn operator(&self) -> Result<Operator<'_>> {
        let mut ops = Vec::new();
        if let Some(v) = &self.equals {
            ops.push(Operator::Equals(v));
        }
        if let Some(list) = &self.one_of {
            if list.is_empty() {
                bail!("condition at '{}': one_of must be non-empty", self.path);
            }
            ops.push(Operator::OneOf(list));
        }
        if let Some(t) = &self.contains {
            ops.push(Operator::Contains(t));
        }
        if let Some(t) = &self.not_contains {
            ops.push(Operator::NotContains(t));
        }
        if let Some(e) = self.exists {
            ops.push(Operator::Exists(e));
        }
        if let Some(n) = self.length {
            ops.push(Operator::Length(n));
        }
        if let Some(o) = &self.occurrences {
            ops.push(Operator::Occurrences(&o.needle, o.count));
        }
        if let Some(n) = &self.gt {
            ops.push(Operator::Gt(n));
        }
        if let Some(n) = &self.gte {
            ops.push(Operator::Gte(n));
        }
        if let Some(n) = &self.lt {
            ops.push(Operator::Lt(n));
        }
        if let Some(n) = &self.lte {
            ops.push(Operator::Lte(n));
        }
        if let Some(list) = &self.same {
            ops.push(Operator::Same(list));
        }
        if self.undefined == Some(true) {
            ops.push(Operator::Undefined);
        }
        if let Some(i) = &self.includes {
            if i.item == "" {
                bail!(
                    "condition at '{}': every text contains an empty one",
                    self.path
                );
            }
            ops.push(Operator::Includes(i));
        }
        if matches!(
            ops.as_slice(),
            [Operator::Contains("") | Operator::NotContains("") | Operator::Occurrences("", _)]
        ) {
            bail!(
                "condition at '{}': substring/needle cannot be empty",
                self.path
            );
        }
        match ops.len() {
            1 => Ok(ops.remove(0)),
            0 => bail!(
                "condition at '{}' must declare an operator (equals, one_of, contains, not_contains, exists, length, occurrences, gt, gte, lt, lte)",
                self.path
            ),
            _ => bail!(
                "condition at '{}' must declare only one operator",
                self.path
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum SaveSpec {
    Path(String),
    Extract(ExtractSave),
    Integrity(IntegritySave),
    /// The value whole, with its type. Only a file of `test(...)` gives it, and no YAML has it.
    #[serde(skip_deserializing)]
    Whole(WholeSave),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WholeSave {
    pub whole: String,
    /// For the middle of a text, as a [`SaveSpec::Path`]. What is secret in it is told apart too.
    pub as_text: bool,
    /// Only what the group of this pattern has, of something that is a text.
    pub piece: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExtractSave {
    pub path: String,
    pub regex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IntegritySave {
    pub integrity: SriAlgorithm,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SriAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}
