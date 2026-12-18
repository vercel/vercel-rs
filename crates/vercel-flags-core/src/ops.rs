//! Request builders.
//!
//! Each is created by a [`FlagsClient`] method, configured with chained
//! setters and finished with `.send().await`, or just `.await`.

use std::fmt;
use std::future::IntoFuture;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use vercel_core::token::BoxFuture;

use crate::{Evaluation, EvaluationError, FlagsClient};

/// Evaluates one flag. Created by [`FlagsClient::evaluate`].
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct EvaluateRequest<T> {
    client: FlagsClient,
    key: String,
    default: T,
    entities: Result<Value, String>,
}

impl<T> fmt::Debug for EvaluateRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Entities and defaults may hold personal data.
        f.debug_struct("EvaluateRequest")
            .field("client", &self.client)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl<T: DeserializeOwned> EvaluateRequest<T> {
    pub(crate) fn new(client: FlagsClient, key: String, default: T) -> Self {
        Self {
            client,
            key,
            default,
            entities: Ok(Value::Null),
        }
    }

    /// Who the flag is evaluated for: any `Serialize` value, typically an
    /// object of entities such as `{"user": {"id": "u1"}}`, matching the
    /// attributes the flag's rules name.
    pub fn entities(mut self, entities: &impl Serialize) -> Self {
        self.entities = serde_json::to_value(entities).map_err(|err| err.to_string());
        self
    }

    /// Evaluates the flag. Never fails: the default is served with
    /// [`Reason::Error`](crate::Reason::Error) and the cause.
    pub async fn send(self) -> Evaluation<T> {
        let entities = match self.entities {
            Ok(entities) => entities,
            Err(message) => {
                let message = format!("entities do not serialize: {message}");
                return Evaluation::from_error(
                    self.default,
                    EvaluationError::InvalidEntities(message.into()),
                );
            }
        };
        let snapshot = self.client.snapshot().await;
        snapshot.evaluate(&self.key, self.default, &entities)
    }
}

impl<T: DeserializeOwned + Send + 'static> IntoFuture for EvaluateRequest<T> {
    type Output = Evaluation<T>;
    type IntoFuture = BoxFuture<'static, Evaluation<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}
