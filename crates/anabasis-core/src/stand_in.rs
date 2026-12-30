//! What a file of `providers/` says: the routes of a service that is stood in for and its answers.
//! `anabasis::stand_in` serves them.

use serde_json::Value;

/// What a file of `providers/` says.
#[derive(Debug, Clone, PartialEq)]
pub struct StandIn {
    pub name: String,
    /// The variable of the service with its address.
    pub env_var: String,
    pub routes: Vec<Route>,
    /// The scenario chooses its answers. Otherwise each route gives its first one.
    pub holds: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub method: String,
    /// `/charges/{id}`
    pub path: String,
    pub answers: Answers,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answers {
    Always(Reply),
    /// By name, in the order of the file.
    OneOf(Vec<(String, Reply)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    /// With `{id}` of the path and `{body.x}` of the request.
    pub body: Value,
}
