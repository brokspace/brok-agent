//! Tool connectors, from the shared contract in `brok-sdk`
//! ([`brok_sdk::agent_execution::connector`]).

pub use brok_sdk::agent_execution::connector::*;
#[cfg(test)]
use futures_util::future::BoxFuture;

/// A connector that answers from memory, for tests and for developing against
/// the slot before brok#87 lands.
#[cfg(test)]
pub(crate) struct FakeConnector {
    pub id: String,
    pub tools: Vec<ToolSpec>,
    pub ready: bool,
}

#[cfg(test)]
impl ToolConnector for FakeConnector {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ConnectorKind {
        ConnectorKind::Mcp
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn required_secrets(&self) -> Vec<String> {
        vec!["FAKE_TOKEN".into()]
    }

    fn mcp_server(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "type": "stdio", "command": "fake", "args": [] }))
    }

    fn availability(&self) -> BoxFuture<'_, ConnectorAvailability> {
        let ready = self.ready;
        Box::pin(async move {
            if ready {
                ConnectorAvailability::Ready
            } else {
                ConnectorAvailability::Unavailable("FAKE_TOKEN is not set".into())
            }
        })
    }

    fn invoke<'a>(&'a self, call: &'a ToolInvocation) -> BoxFuture<'a, Result<ToolOutput, ConnectorError>> {
        Box::pin(async move { Ok(ToolOutput { text: format!("{} ok", call.tool) }) })
    }
}
