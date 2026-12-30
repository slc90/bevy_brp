mod inspection;

use rmcp::ErrorData as McpError;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::model::CacheScope;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResponse;
use rmcp::model::GetPromptRequestParams;
use rmcp::model::GetPromptResponse;
use rmcp::model::ListPromptsResult;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesResult;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResponse;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerConfig;
use rmcp::service::RequestContext;

use super::tool::ToolDef;
use super::tool::ToolRegistry;
use crate::constants::TOOL_LIST_CACHE_TTL_MS;

/// MCP service implementation for Bevy Remote Protocol integration.
///
/// The service exposes BRP tools, inspection resources, and an inspection prompt.
pub(crate) struct McpService {
    registry: ToolRegistry,
}

impl McpService {
    pub(crate) fn new() -> Self {
        Self {
            registry: ToolRegistry::new(),
        }
    }

    /// Get tool definition by name with O(1) lookup
    fn get_tool_def(&self, name: &str) -> Option<&ToolDef> {
        self.registry.get(name)
    }

    /// List all MCP tools using pre-converted and sorted tools
    ///
    /// `ListToolsResult::with_all_items` sets `result_type` to `ResultType::COMPLETE` but leaves
    /// `ttl_ms` and `cache_scope` as `None`, so rmcp drops both from the wire response. Protocol
    /// version `2026-07-28` makes them required on every `CacheableResult`, and clients that
    /// validate against that schema reject the response and load no tools at all. Set them here.
    fn list_mcp_tools(&self) -> ListToolsResult {
        ListToolsResult::with_all_items(self.registry.tools().to_vec())
            .with_ttl_ms(TOOL_LIST_CACHE_TTL_MS)
            .with_cache_scope(CacheScope::Private)
    }
}

impl ServerHandler for McpService {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();
        info
    }

    fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> {
        std::future::ready(Ok(self.list_mcp_tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool_def = self.get_tool_def(&request.name).ok_or_else(|| {
            McpError::invalid_params(format!("unknown tool: {}", request.name), None)
        })?;

        // Every BRP tool completes in one round trip, so the MRTR response is always `Complete`.
        let call = tool_def.call_tool(request);
        if tool_def.name() == "brp_launch" {
            tokio::select! {
                biased;
                () = context.ct.cancelled() => Err(McpError::internal_error("Launch cancelled", None)),
                response = call => response.map(Into::into),
            }
        } else {
            call.await.map(Into::into)
        }
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        inspection::list_resources(request)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        inspection::list_resource_templates(request)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        tokio::select! {
            biased;
            () = context.ct.cancelled() => Err(McpError::internal_error("Resource read cancelled", None)),
            result = inspection::read_resource(request.uri) => result.map(Into::into),
        }
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        inspection::list_prompts(request)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        inspection::get_prompt(request).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::Value;

    use super::McpService;

    fn has_schema_annotation(value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                object.contains_key("title")
                    || object.contains_key("description")
                    || object.values().any(has_schema_annotation)
            }
            Value::Array(items) => items.iter().any(has_schema_annotation),
            _ => false,
        }
    }

    #[test]
    fn output_schemas_keep_constraints_without_repeating_annotations() {
        let service = McpService::new();
        let listing = serde_json::to_value(service.list_mcp_tools()).expect("serialize tool list");
        let tools = listing["tools"].as_array().expect("tool array");
        let first_schema = &tools[0]["outputSchema"];

        assert_eq!(first_schema["type"], "object");
        assert_eq!(
            first_schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(
            first_schema["required"],
            serde_json::json!(["status", "message", "call_info"])
        );
        assert_eq!(
            first_schema["properties"]["status"]["enum"],
            serde_json::json!(["success", "error"])
        );
        assert!(first_schema["properties"]["call_info"]["anyOf"].is_array());
        for tool in tools {
            assert_eq!(&tool["outputSchema"], first_schema, "{}", tool["name"]);
            assert!(
                !has_schema_annotation(&tool["outputSchema"]),
                "{}",
                tool["name"]
            );
        }
    }

    #[test]
    fn listed_tools_are_routable_and_publish_cache_contract() {
        let service = McpService::new();
        let listing = serde_json::to_value(service.list_mcp_tools()).expect("serialize tool list");
        let tools = listing["tools"].as_array().expect("tool array");
        let names: HashSet<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();

        assert_eq!(listing["ttlMs"], Value::from(0));
        assert_eq!(listing["cacheScope"], Value::from("private"));
        assert_eq!(names.len(), tools.len());
        assert_eq!(names.len(), service.registry.len());
        assert!(
            names
                .iter()
                .all(|name| service.get_tool_def(name).is_some())
        );
        for expected in [
            "brp_launch",
            "brp_status",
            "rpc_discover",
            "world_get_components",
            "world_mutate_components",
            "world_get_components_watch",
            "brp_stop_watch",
            "brp_extras_type_text",
            "brp_extras_screenshot",
            "brp_read_log",
            "brp_shutdown",
        ] {
            assert!(names.contains(expected), "missing {expected}");
        }
        assert!(service.get_tool_def("unknown_tool").is_none());
        #[cfg(not(feature = "mcp-debug"))]
        {
            assert_eq!(names.len(), 47);
            for diagnostic in ["brp_get_trace_log_path", "brp_set_tracing_level"] {
                assert!(!names.contains(diagnostic));
                assert!(service.get_tool_def(diagnostic).is_none());
            }
        }
        #[cfg(feature = "mcp-debug")]
        {
            assert_eq!(names.len(), 49);
            for diagnostic in ["brp_get_trace_log_path", "brp_set_tracing_level"] {
                assert!(names.contains(diagnostic));
                assert!(service.get_tool_def(diagnostic).is_some());
            }
        }
    }

    #[test]
    fn launch_publishes_optional_headless_discovery() {
        let listing = serde_json::to_value(McpService::new().list_mcp_tools()).unwrap();
        let launch = listing["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "brp_launch")
            .unwrap();
        let schema = &launch["inputSchema"];
        assert_eq!(schema["properties"]["headless"]["type"], "boolean");
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("headless"))
        );
        assert!(launch["description"].as_str().unwrap().contains("headless"));
    }

    #[test]
    fn keyboard_tools_publish_optional_window_target() {
        let service = McpService::new();
        let listing = serde_json::to_value(service.list_mcp_tools()).unwrap();
        for name in ["brp_extras_send_keys", "brp_extras_type_text"] {
            let tool = listing["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap();
            let schema = &tool["inputSchema"];
            assert!(schema["properties"]["window"].is_object(), "{name}");
            assert!(
                !schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("window"))
            );
            assert!(tool["description"].as_str().unwrap().contains("window"));
        }
    }

    #[test]
    fn pointer_tools_publish_only_supported_button_choices() {
        let listing = serde_json::to_value(McpService::new().list_mcp_tools()).unwrap();
        for name in [
            "brp_extras_click_mouse",
            "brp_extras_double_click_mouse",
            "brp_extras_drag_mouse",
            "brp_extras_send_mouse_button",
        ] {
            let tool = listing["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap();
            let choices: Vec<_> = tool["inputSchema"]["properties"]["button"]["oneOf"]
                .as_array()
                .expect("published button choices")
                .iter()
                .map(|variant| variant["const"].clone())
                .collect();
            assert_eq!(
                choices,
                vec![
                    serde_json::json!("Left"),
                    serde_json::json!("Right"),
                    serde_json::json!("Middle")
                ]
            );
        }
    }
}
