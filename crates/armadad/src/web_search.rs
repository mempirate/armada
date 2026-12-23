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

use nanocode::OpenAi;
use nanocode::codex_tools::web_search::WebSearchHandler;
use nanocode::codex_tools::{Tool, ToolContext, ToolInput, ToolResult, WebSearchConfig};
use nanocode::tool_contract::ToolDefinition;

/// The tool's name: one word, so it stays a plain function rather than a namespace.
pub(crate) const NAME: &str = "web_search";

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
        self.inner.execute(input, context)
    }
}
