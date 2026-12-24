//! Codex's web search under a name the Responses API accepts.
//!
//! As a direct tool, Nanocode's `web__run` reaches the API as `web.run`, a name OpenAI
//! reserves, and every request is rejected
//! (https://github.com/nanocodexyz/nanocode/issues/1584). Nanocode now leaves its search out
//! of direct mode for that reason, so Armada offers the same handler as [`NAME`]. Drop this
//! module once Nanocode has a web search that works as a direct tool.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nanocode::codex_tools::web_search::WebSearchHandler;
use nanocode::codex_tools::{Tool, ToolContext, ToolInput, ToolResult, WebSearchConfig};
use nanocode::tool_contract::ToolDefinition;
use nanocode::{Model, OpenAi};

use crate::openrouter;

/// The tool's name: one word, so it stays a plain function rather than a namespace.
pub(crate) const NAME: &str = "web_search";

/// The model a search is said to be for when the agent's isn't OpenAI's: OpenAI rejects a
/// search that names one it doesn't have.
const STAND_IN: Model = Model::Luna;

/// Nanocode's standalone web search, renamed.
pub(crate) struct WebSearch {
    inner: WebSearchHandler,
    definition: ToolDefinition,
}

impl WebSearch {
    /// Searches with `client`'s account, as Nanocode's own `web__run` would.
    pub(crate) fn new(client: &OpenAi) -> Self {
        let config = client.config();
        let inner = WebSearchHandler::with_client(
            WebSearchConfig {
                endpoint: config.search_endpoint(),
                auth: config.auth.clone(),
                http_layer: config.http_layer.clone(),
            },
            nanocode_http::client(),
        );
        let mut definition = inner.definition();
        if let ToolDefinition::Function {
            name, description, ..
        } = &mut definition
        {
            *name = NAME.into();
            *description = Arc::from(description.replace("`web.run`", &format!("`{NAME}`")));
        }
        Self { inner, definition }
    }
}

impl Tool for WebSearch {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.inner.supports_parallel_tool_calls()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let context = if openrouter::serves(context.model()) {
            ToolContext::new(
                STAND_IN.as_str(),
                context.session_id(),
                context.call_id(),
                context.history(),
                context.output_token_budget(),
            )
        } else {
            context
        };
        self.inner.execute(input, context)
    }
}
