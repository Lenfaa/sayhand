//! What the requests to the model are authorised with: an API key, or the user's ChatGPT plan.
use crate::chatgpt::Plan;
use crate::key::Key;
use anyhow::Result;
use reqwest::header::HeaderValue;
use std::sync::Arc;

#[derive(Clone)]
pub enum Auth {
    Key(Key),
    Plan(Arc<Plan>),
}

impl Auth {
    /// The value of the Authorization header for the next request. A token of the plan is renewed when it is due.
    pub async fn header(&self) -> Result<HeaderValue> {
        match self {
            Self::Key(k) => Ok(k.bearer()),
            Self::Plan(p) => p.bearer().await,
        }
    }

    pub fn plan(&self) -> Option<&Arc<Plan>> {
        if let Self::Plan(p) = self { Some(p) } else { None }
    }

    /// Strip credentials from text that came back from outside.
    pub fn redact(&self, s: &str) -> String {
        match self {
            Self::Key(k) => k.redact(s),
            Self::Plan(p) => p.redact(s),
        }
    }
}
