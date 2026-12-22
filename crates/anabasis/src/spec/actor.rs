//! Who acts in a step: what decides whether an action observed there is something the service did.

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_yaml::Value as Yaml;

use super::{ChaosAction, DynamodbAction, HttpMethod, SqsAction, Step};

/// What a step has to do with the service under test. An action of the model observed at the step
/// is exercised by the service, seen by a read, or done by the test itself.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// Asks the service to do something: a request that is not a `GET`, a command, a message, a
    /// webhook of a chaos provider.
    Service,
    /// Only reads, so whatever it sees was done before by someone else.
    Reader,
    /// Stands in for something outside the service: writes the database or Redis, moves the
    /// clock, drives a fake provider.
    Test,
}

fn of_http(method: HttpMethod, to_provider: bool) -> Actor {
    match (method, to_provider) {
        (HttpMethod::Get | HttpMethod::Options, _) => Actor::Reader,
        (_, true) => Actor::Test,
        (_, false) => Actor::Service,
    }
}

impl Actor {
    /// Who acts in a step written as YAML, whose other fields may still be placeholders. `None` for
    /// the ones that only prepare or wait.
    pub(crate) fn of_yaml(step: &Yaml) -> Result<Option<Actor>> {
        fn field<T: DeserializeOwned>(step: &Yaml, key: &str) -> Result<T> {
            let value = step.get(key).cloned().unwrap_or_default();
            serde_yaml::from_value(value).with_context(|| format!("'{key}' of the step"))
        }
        let kind: String = field(step, "type")?;
        Ok(Some(match kind.as_str() {
            "http" => {
                let provider: Option<Yaml> = field(step, "provider")?;
                of_http(field(step, "method")?, provider.is_some())
            }
            "sql" | "redis" | "log" | "wait_until" => Actor::Reader,
            "sql_write" | "redis_write" | "clock" => Actor::Test,
            "exec" => Actor::Service,
            "dynamodb" => match field(step, "action")? {
                DynamodbAction::GetItem | DynamodbAction::Query | DynamodbAction::Scan => {
                    Actor::Reader
                }
                DynamodbAction::PutItem
                | DynamodbAction::UpdateItem
                | DynamodbAction::DeleteItem => Actor::Test,
            },
            "sqs" => match field(step, "action")? {
                SqsAction::SendMessage => Actor::Service,
                SqsAction::PurgeQueue => Actor::Test,
                SqsAction::GetQueueUrl
                | SqsAction::GetQueueAttributes
                | SqsAction::ReceiveMessage => Actor::Reader,
            },
            "chaos" => match field(step, "action")? {
                ChaosAction::Deliver | ChaosAction::Flush => Actor::Service,
                ChaosAction::SetFault | ChaosAction::Reset => Actor::Test,
                ChaosAction::Inspect => Actor::Reader,
            },
            "compute" | "sleep" => return Ok(None),
            "http_concurrent" => bail!(
                "http_concurrent does not go in an action map: an action is one request, and \
                 explore and synthesize send several at once"
            ),
            other => bail!("unknown step type '{other}'"),
        }))
    }
}

impl Step {
    /// Who acts for each action this step observes: one per request of an `http_concurrent` step,
    /// one for any other, and none for a step that only prepares or waits.
    pub fn actors(&self) -> Vec<Actor> {
        if let Step::HttpConcurrent(step) = self {
            let of = |r: &super::HttpRequest| of_http(r.method, r.provider.is_some());
            return step.requests.iter().map(of).collect();
        }
        let yaml = serde_yaml::to_value(self).unwrap_or_default();
        let actor = Actor::of_yaml(&yaml).expect("a step has a type, and its action is valid");
        actor.into_iter().collect()
    }
}
