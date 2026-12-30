use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::chaos::{ChaosCallback, ChaosFault};
use crate::interleave::InterleaveSpec;

use super::formal::{default_empty_object, default_true_spec};
use super::{Condition, DEFAULT_EXEC_TIMEOUT_S, ObserveSpec, SaveSpec};

// -----------------------------------------------------------------------------
// Steps
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Setup precondition: mismatch yields `Inconclusive`.
    Setup,
    /// Verified behavior: mismatch yields `Fail`.
    #[default]
    Proof,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

/// The method as it is written on the wire.
pub fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Options => "OPTIONS",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    Http(HttpStep),
    HttpConcurrent(HttpConcurrentStep),
    Sql(SqlStep),
    SqlWrite(SqlWriteStep),
    Redis(RedisStep),
    RedisWrite(RedisWriteStep),
    Compute(ComputeStep),
    Log(LogStep),
    Sleep(SleepStep),
    WaitUntil(WaitUntilStep),
    Exec(ExecStep),
    Dynamodb(DynamodbStep),
    Sqs(SqsStep),
    Chaos(ChaosStep),
    Clock(ClockStep),
    /// A look at the service for a flow file. No YAML has it.
    #[serde(skip)]
    Look(LookStep),
    /// The calls of a flow file that answers for a provider. No YAML has it.
    #[serde(skip)]
    Send(SendStep),
    /// What a flow file says of a provider. No YAML has it.
    #[serde(skip)]
    Provider(ProviderStep),
}

/// What a test does at the same moment. A request may be held by a stand-in.
#[derive(Debug, Clone, PartialEq)]
pub struct SendStep {
    pub name: String,
    pub acts: Vec<Act>,
    pub within: std::time::Duration,
}

/// What a test does to make a flow begin.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Request(Box<HttpRequest>),
    /// One statement, with the texts of `$1`, `$2`...
    Sql {
        query: String,
        given: Vec<String>,
    },
    /// A program and its arguments, without a shell, where `{id}` is the row.
    Command {
        all: Vec<String>,
        id: Option<String>,
    },
}

impl SendStep {
    pub fn requests(&self) -> impl Iterator<Item = &HttpRequest> {
        self.acts.iter().filter_map(|a| match a {
            Act::Request(r) => Some(&**r),
            _ => None,
        })
    }
}

/// What a flow file asks of the service, kept by the step that makes the ask. Only the crate that
/// reads a flow file knows its type, and gives it back with [`LookHandle::get`].
#[derive(Clone)]
pub struct LookHandle(std::sync::Arc<dyn Asked>);

trait Asked: std::any::Any + std::fmt::Debug + Send + Sync {
    fn same_look(&self, other: &dyn std::any::Any) -> bool;
    fn as_any_look(&self) -> &dyn std::any::Any;
}

impl<T: std::any::Any + std::fmt::Debug + PartialEq + Send + Sync> Asked for T {
    fn same_look(&self, other: &dyn std::any::Any) -> bool {
        other.downcast_ref::<T>().is_some_and(|o| o == self)
    }
    fn as_any_look(&self) -> &dyn std::any::Any {
        self
    }
}

impl LookHandle {
    pub fn new<T: std::any::Any + std::fmt::Debug + PartialEq + Send + Sync>(look: T) -> Self {
        Self(std::sync::Arc::new(look))
    }

    /// The look this was made of, or `None` when it was made of another type than `T`: the one
    /// given to [`LookHandle::new`].
    pub fn get<T: std::any::Any>(&self) -> Option<&T> {
        self.0.as_any_look().downcast_ref()
    }
}

impl std::fmt::Debug for LookHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl PartialEq for LookHandle {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_look(other.0.as_any_look())
    }
}

/// The service calls a provider, which answers this when there is an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderStep {
    pub name: String,
    pub provider: String,
    pub answer: Option<String>,
    pub within: std::time::Duration,
    /// What to read, to tell when the service stopped changing.
    pub look: LookHandle,
}

/// What a flow file asks of the service at a point of a scenario.
#[derive(Debug, Clone, PartialEq)]
pub struct LookStep {
    pub name: String,
    pub look: LookHandle,
}

impl Step {
    pub fn name(&self) -> &str {
        match self {
            Step::Http(s) => &s.name,
            Step::HttpConcurrent(s) => &s.name,
            Step::Sql(s) => &s.name,
            Step::SqlWrite(s) => &s.name,
            Step::Redis(s) => &s.name,
            Step::RedisWrite(s) => &s.name,
            Step::Compute(s) => &s.name,
            Step::Log(s) => &s.name,
            Step::Sleep(s) => &s.name,
            Step::WaitUntil(s) => &s.name,
            Step::Exec(s) => &s.name,
            Step::Dynamodb(s) => &s.name,
            Step::Sqs(s) => &s.name,
            Step::Chaos(s) => &s.name,
            Step::Clock(s) => &s.name,
            Step::Look(s) => &s.name,
            Step::Send(s) => &s.name,
            Step::Provider(s) => &s.name,
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Step::Http(s) => s.role,
            Step::HttpConcurrent(s) => s.role,
            Step::Sql(s) => s.role,
            Step::SqlWrite(s) => s.role,
            Step::Redis(s) => s.role,
            Step::RedisWrite(s) => s.role,
            Step::Compute(_) => Role::Setup,
            Step::Log(s) => s.role,
            Step::Sleep(_) => Role::Setup,
            Step::WaitUntil(s) => s.role,
            Step::Exec(s) => s.role,
            Step::Dynamodb(s) => s.role,
            Step::Sqs(s) => s.role,
            Step::Chaos(s) => s.effective_role(),
            Step::Clock(s) => s.role,
            Step::Look(_) | Step::Send(_) | Step::Provider(_) => Role::Proof,
        }
    }

    pub fn observe(&self) -> Option<&ObserveSpec> {
        match self {
            Step::Http(s) => s.observe.as_ref(),
            Step::HttpConcurrent(s) => s.observe.as_ref(),
            Step::Sql(s) => s.observe.as_ref(),
            Step::SqlWrite(s) => s.observe.as_ref(),
            Step::Redis(s) => s.observe.as_ref(),
            Step::RedisWrite(s) => s.observe.as_ref(),
            Step::Log(s) => s.observe.as_ref(),
            Step::WaitUntil(s) => s.observe.as_ref(),
            Step::Exec(s) => s.observe.as_ref(),
            Step::Dynamodb(s) => s.observe.as_ref(),
            Step::Sqs(s) => s.observe.as_ref(),
            Step::Chaos(s) => s.observe.as_ref(),
            Step::Clock(s) => s.observe.as_ref(),
            Step::Compute(_)
            | Step::Sleep(_)
            | Step::Look(_)
            | Step::Send(_)
            | Step::Provider(_) => None,
        }
    }

    pub fn observe_mut(&mut self) -> Option<&mut ObserveSpec> {
        self.observe_slot()?.as_mut()
    }

    /// Where the step keeps its `observe`, for the types that have one.
    pub fn observe_slot(&mut self) -> Option<&mut Option<ObserveSpec>> {
        match self {
            Step::Http(s) => Some(&mut s.observe),
            Step::HttpConcurrent(s) => Some(&mut s.observe),
            Step::Sql(s) => Some(&mut s.observe),
            Step::SqlWrite(s) => Some(&mut s.observe),
            Step::Redis(s) => Some(&mut s.observe),
            Step::RedisWrite(s) => Some(&mut s.observe),
            Step::Log(s) => Some(&mut s.observe),
            Step::WaitUntil(s) => Some(&mut s.observe),
            Step::Exec(s) => Some(&mut s.observe),
            Step::Dynamodb(s) => Some(&mut s.observe),
            Step::Sqs(s) => Some(&mut s.observe),
            Step::Chaos(s) => Some(&mut s.observe),
            Step::Clock(s) => Some(&mut s.observe),
            Step::Compute(_)
            | Step::Sleep(_)
            | Step::Look(_)
            | Step::Send(_)
            | Step::Provider(_) => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    pub method: HttpMethod,
    pub path: String,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub body_text: Option<String>,
    #[serde(default)]
    pub multipart: Option<Vec<MultipartPart>>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
    pub expect: HttpExpect,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

impl HttpStep {
    pub fn as_request(&self) -> HttpRequest {
        HttpRequest {
            service: self.service.clone(),
            provider: self.provider.clone(),
            method: self.method,
            path: self.path.clone(),
            persona: self.persona.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
            body_text: self.body_text.clone(),
            multipart: self.multipart.clone(),
            basic: self.basic.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpRequest {
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    pub method: HttpMethod,
    pub path: String,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub body_text: Option<String>,
    #[serde(default)]
    pub multipart: Option<Vec<MultipartPart>>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BasicAuth {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MultipartPart {
    pub field: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub content_base64: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StatusExpect {
    Single(u16),
    OneOf(StatusOneOf),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StatusOneOf {
    /// Status codes. In YAML, `4xx` stands for a whole class.
    #[serde(with = "status_list")]
    pub one_of: Vec<u16>,
}

impl StatusExpect {
    /// Whether only the answer can say if an action happened: a 5xx never tells, and a list may have
    /// a success and something else.
    pub fn leaves_it_open(&self) -> bool {
        self.is_mixed() || (500..600).any(|s| self.accepts(s))
    }

    /// Whether it accepts a 2xx and also something else.
    pub fn is_mixed(&self) -> bool {
        let StatusExpect::OneOf(list) = self else {
            return false;
        };
        let success = |s: &u16| (200..300).contains(s);
        list.one_of.iter().any(success) && !list.one_of.iter().all(success)
    }
}

/// A list of statuses as written in YAML: codes, and classes such as `4xx`.
pub mod status_list {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Item {
        Code(u16),
        Class(String),
    }

    fn class(hundreds: u16) -> std::ops::Range<u16> {
        hundreds * 100..(hundreds + 1) * 100
    }

    fn compact(statuses: &[u16]) -> Vec<Item> {
        let whole = |h: u16| class(h).all(|code| statuses.contains(&code));
        let classes: Vec<u16> = (1..=5).filter(|&h| whole(h)).collect();
        let mut out: Vec<Item> = Vec::new();
        let mut written = Vec::new();
        for &code in statuses {
            let hundreds = code / 100;
            if !classes.contains(&hundreds) {
                out.push(Item::Code(code));
            } else if !written.contains(&hundreds) {
                written.push(hundreds);
                out.push(Item::Class(format!("{hundreds}xx")));
            }
        }
        out
    }

    pub fn describe(statuses: &[u16]) -> String {
        let items = compact(statuses).into_iter().map(|item| match item {
            Item::Code(code) => code.to_string(),
            Item::Class(class) => class,
        });
        items.collect::<Vec<_>>().join(", ")
    }

    pub fn serialize<S: Serializer>(statuses: &[u16], s: S) -> Result<S::Ok, S::Error> {
        compact(statuses).serialize(s)
    }

    /// For a list that may be left out, which is not the same as an empty one.
    pub mod optional {
        use super::*;

        pub fn serialize<S: Serializer>(list: &Option<Vec<u16>>, s: S) -> Result<S::Ok, S::Error> {
            list.as_deref().map(compact).serialize(s)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u16>>, D::Error> {
            super::deserialize(d).map(Some)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u16>, D::Error> {
        let mut out = Vec::new();
        for item in Vec::<Item>::deserialize(d)? {
            match item {
                Item::Code(code) => out.push(code),
                Item::Class(text) => match text.strip_suffix("xx").map(str::parse::<u16>) {
                    Some(Ok(hundreds @ 1..=5)) => out.extend(class(hundreds)),
                    _ => {
                        return Err(D::Error::custom(format!(
                            "'{text}' is not a status: use a code such as 409, or a class such as 4xx"
                        )));
                    }
                },
            }
        }
        Ok(out)
    }
}

impl StatusExpect {
    pub fn accepts(&self, status: u16) -> bool {
        match self {
            StatusExpect::Single(s) => *s == status,
            StatusExpect::OneOf(list) => list.one_of.contains(&status),
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        let statuses: &[u16] = match self {
            StatusExpect::Single(s) => std::slice::from_ref(s),
            StatusExpect::OneOf(l) => &l.one_of,
        };
        if statuses.is_empty() || statuses.iter().any(|s| !(100..=599).contains(s)) {
            bail!("status must be 100..=599 (and one_of must be non-empty)");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpExpect {
    pub status: StatusExpect,
    #[serde(default)]
    pub headers: Vec<Condition>,
    #[serde(default)]
    pub raw: Option<RawExpect>,
    #[serde(default)]
    pub body: Vec<Condition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RawExpect {
    #[serde(default)]
    pub min_bytes: Option<u64>,
    #[serde(default)]
    pub starts_with: Option<String>,
    #[serde(default)]
    pub integrity: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpConcurrentStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub requests: Vec<HttpRequest>,
    pub expect: HttpConcurrentExpect,
    /// Controls the order of the requests in Postgres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleave: Option<InterleaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpConcurrentExpect {
    pub status: StatusExpect,
    #[serde(default, deserialize_with = "deserialize_status_counts")]
    pub counts: BTreeMap<u16, usize>,
    #[serde(default)]
    pub body: Vec<Condition>,
    #[serde(default)]
    pub responses: Vec<ResponseGroup>,
}

struct StatusCodeKey(u16);

impl<'de> Deserialize<'de> for StatusCodeKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        fn status_code<E: serde::de::Error>(v: i128) -> std::result::Result<StatusCodeKey, E> {
            match u16::try_from(v) {
                Ok(code @ 100..=599) => Ok(StatusCodeKey(code)),
                _ => Err(E::custom(format!("status code {v} must be in 100..=599"))),
            }
        }

        struct StatusCodeVisitor;

        impl serde::de::Visitor<'_> for StatusCodeVisitor {
            type Value = StatusCodeKey;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an HTTP status code integer or numeric string in 100..=599")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                status_code(v.into())
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                status_code(v.into())
            }

            fn visit_str<E: serde::de::Error>(
                self,
                s: &str,
            ) -> std::result::Result<Self::Value, E> {
                if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(E::custom(format!(
                        "status code key '{s}' must be an integer or numeric string in 100..=599"
                    )));
                }
                match s.parse() {
                    Ok(code @ 100..=599) => Ok(StatusCodeKey(code)),
                    _ => Err(E::custom(format!(
                        "status code key '{s}' must be in 100..=599"
                    ))),
                }
            }
        }

        deserializer.deserialize_any(StatusCodeVisitor)
    }
}

fn deserialize_status_counts<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u16, usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StatusCountsVisitor;

    impl<'de> serde::de::Visitor<'de> for StatusCountsVisitor {
        type Value = BTreeMap<u16, usize>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(
                "a map from HTTP status code (integer or numeric string 100..=599) to count",
            )
        }

        fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((StatusCodeKey(code), count)) =
                access.next_entry::<StatusCodeKey, usize>()?
            {
                if map.insert(code, count).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate status code '{code}' in expect.counts"
                    )));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(StatusCountsVisitor)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResponseGroup {
    #[serde(default)]
    pub status: Option<StatusExpect>,
    pub body: Vec<Condition>,
    pub count: usize,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub query: String,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlWriteStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub statement: String,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub filter: Vec<Condition>,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisWriteStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub delete: Option<Vec<String>>,
    #[serde(default)]
    pub delete_pattern: Option<String>,
    #[serde(default)]
    pub set: Option<RedisSet>,
    #[serde(default)]
    pub hset: Option<RedisHset>,
    #[serde(default)]
    pub deleted: Option<u64>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisSet {
    pub key: String,
    pub value: serde_json::Value,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisHset {
    pub key: String,
    pub field: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComputeStep {
    pub name: String,
    #[serde(default)]
    pub hmac: Option<HmacSpec>,
    #[serde(default)]
    pub totp: Option<TotpSpec>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
    pub save: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HmacSpec {
    pub algorithm: HmacAlgorithm,
    pub secret: String,
    pub message: String,
    #[serde(default)]
    pub format: BytesFormat,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HmacAlgorithm {
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BytesFormat {
    #[default]
    Hex,
    Base64,
    Base64url,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TotpSpec {
    pub secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LogStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub service: String,
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub not_contains: Option<String>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SleepStep {
    pub name: String,
    pub seconds: u64,
}

impl<'de> Deserialize<'de> for SleepStep {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SleepStepVisitor;

        impl<'de> serde::de::Visitor<'de> for SleepStepVisitor {
            type Value = SleepStep;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sleep step mapping with 'name' and 'seconds'")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut name: Option<String> = None;
                let mut seconds: Option<u64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" => {
                            if name.is_some() {
                                return Err(serde::de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value()?);
                        }
                        "seconds" => {
                            if seconds.is_some() {
                                return Err(serde::de::Error::duplicate_field("seconds"));
                            }
                            seconds = Some(map.next_value()?);
                        }
                        "role" => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            return Err(serde::de::Error::custom(
                                "sleep step does not accept 'role' (sleep is always a setup step; remove the 'role' field)",
                            ));
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["name", "seconds"],
                            ));
                        }
                    }
                }
                let name = name.ok_or_else(|| serde::de::Error::missing_field("name"))?;
                let seconds = seconds.ok_or_else(|| serde::de::Error::missing_field("seconds"))?;
                Ok(SleepStep { name, seconds })
            }
        }

        deserializer.deserialize_map(SleepStepVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WaitUntilStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub timeout_s: u64,
    #[serde(default = "default_wait_interval_s")]
    pub interval_s: u64,
    pub step: Box<Step>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

fn default_wait_interval_s() -> u64 {
    10
}

/// Source for structured JSON parsed by a `type: exec` step.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecJsonSource {
    #[default]
    None,
    Stdout,
    File(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExecExpect {
    #[serde(default = "default_exec_exit_code")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout_contains: Vec<String>,
    #[serde(default)]
    pub stdout_not_contains: Vec<String>,
    #[serde(default)]
    pub json: Vec<Condition>,
}

impl Default for ExecExpect {
    fn default() -> Self {
        Self {
            exit_code: default_exec_exit_code(),
            stdout_contains: Vec::new(),
            stdout_not_contains: Vec::new(),
            json: Vec::new(),
        }
    }
}

fn default_exec_exit_code() -> Option<i32> {
    Some(0)
}

fn default_exec_timeout_s() -> u64 {
    DEFAULT_EXEC_TIMEOUT_S
}

pub fn default_exec_inherit_env() -> Vec<String> {
    vec![
        "PATH".to_string(),
        "HOME".to_string(),
        "TMPDIR".to_string(),
        "USER".to_string(),
    ]
}

/// Local command execution step with cleared environment, dead-proxy enforcement,
/// timeout, and optional JSON report parsing.
///
/// When `args` is non-empty, executes `Command::new(command).args(args)` directly
/// without a shell. When `args` is empty, executes `command` via `sh -c` on Unix
/// or `cmd /C` on Windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExecStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_exec_inherit_env")]
    pub inherit_env: Vec<String>,
    #[serde(default = "default_exec_timeout_s")]
    pub timeout_s: u64,
    #[serde(default)]
    pub parse_json: ExecJsonSource,
    #[serde(default)]
    pub expect: ExecExpect,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// DynamoDB JSON-RPC actions supported by `type: dynamodb` steps.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DynamodbAction {
    GetItem,
    Query,
    Scan,
    PutItem,
    UpdateItem,
    DeleteItem,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DynamodbStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub action: DynamodbAction,
    pub table: String,
    #[serde(default)]
    pub no_prefix: bool,
    #[serde(default = "default_true_spec")]
    pub consistent_read: bool,
    #[serde(default = "default_true_spec")]
    pub unmarshal: bool,
    #[serde(default = "default_empty_object")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// SQS JSON-RPC actions supported by `type: sqs` steps.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SqsAction {
    GetQueueUrl,
    GetQueueAttributes,
    SendMessage,
    ReceiveMessage,
    PurgeQueue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqsStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub action: SqsAction,
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub queue_url: Option<String>,
    #[serde(default = "default_empty_object")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// Control action executed by a `type: chaos` step against a built-in chaos provider.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChaosAction {
    SetFault,
    Reset,
    Flush,
    Deliver,
    Inspect,
}

/// Declarative chaos fault-injection, callback-delivery, or call-inspection step (`type: chaos`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChaosStep {
    pub name: String,
    /// Optional explicit step role. When omitted, defaults to `setup` for
    /// `set_fault`/`reset`/`flush`/`deliver` without `expect`, and `proof` for
    /// `inspect` or whenever `expect` is non-empty.
    #[serde(default)]
    pub role: Option<Role>,
    pub provider: String,
    pub action: ChaosAction,
    #[serde(default)]
    pub fault: Option<ChaosFault>,
    #[serde(default)]
    pub route_path: Option<String>,
    #[serde(default)]
    pub skip_calls: usize,
    #[serde(default)]
    pub for_calls: Option<usize>,
    #[serde(default)]
    pub clear_calls: bool,
    #[serde(default)]
    pub callback: Option<ChaosCallback>,
    #[serde(default)]
    pub callbacks: Vec<ChaosCallback>,
    #[serde(default)]
    pub duplicate: Option<usize>,
    #[serde(default)]
    pub delay_between_ms: Option<u64>,
    #[serde(default)]
    pub reorder: bool,
    #[serde(default)]
    pub order: Option<Vec<usize>>,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

impl ChaosStep {
    /// Returns the effective role: explicit `role` if set; otherwise `Proof` when
    /// `expect` is non-empty or `action == Inspect`, else `Setup`.
    pub fn effective_role(&self) -> Role {
        if let Some(r) = self.role {
            return r;
        }
        if !self.expect.is_empty() || self.action == ChaosAction::Inspect {
            Role::Proof
        } else {
            Role::Setup
        }
    }
}

/// Deterministic virtual clock mutation (`type: clock`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ClockAction {
    Advance { seconds: i64 },
    Set { epoch_ms: i64 },
    Reset,
}

/// Virtual clock control step (`type: clock`). Defaults to `role: setup`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClockStep {
    pub name: String,
    #[serde(default = "default_setup_role")]
    pub role: Role,
    pub action: ClockAction,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

fn default_setup_role() -> Role {
    Role::Setup
}
