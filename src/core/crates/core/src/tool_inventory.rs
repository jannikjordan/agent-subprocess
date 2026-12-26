//! Provider-reported tool names and MCP metadata. Never export server config.

use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ToolInventory {
    pub(crate) native_tools: Option<Vec<String>>,
    pub(crate) mcp_servers: Vec<McpServer>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct McpServer {
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) source: Option<String>,
    pub(crate) tools: Option<Vec<String>>,
}

pub(crate) fn label(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
}

pub(crate) fn names<'a>(
    items: &'a Value,
    name: impl Fn(&'a Value) -> Option<&'a str>,
) -> Option<Vec<String>> {
    let items = items.as_array().filter(|items| items.len() <= 1024)?;
    let mut seen = HashSet::new();
    items
        .iter()
        .map(|item| {
            let name = name(item)?;
            seen.insert(name).then(|| name.to_owned())
        })
        .collect()
}

fn servers(items: &Value) -> Option<Vec<McpServer>> {
    let mut seen = HashSet::new();
    items
        .as_array()?
        .iter()
        .map(|item| {
            let name = label(&item["name"])?;
            if seen.len() >= 128 || !seen.insert(name) {
                return None;
            }
            let source = match item.get("source") {
                Some(source) if !source.is_null() => Some(label(source)?.to_owned()),
                _ => None,
            };
            let tools = match item.get("tools") {
                Some(tools) if !tools.is_null() => Some(names(tools, |tool| label(&tool["name"]))?),
                _ => None,
            };
            Some(McpServer {
                name: name.to_owned(),
                status: label(&item["status"])?.to_owned(),
                source,
                tools,
            })
        })
        .collect()
}

impl ToolInventory {
    pub(crate) fn from_status(body: &Value) -> Option<Self> {
        Some(Self {
            native_tools: None,
            mcp_servers: servers(&body["mcpServers"])?,
        })
    }

    pub(crate) fn from_init(frame: &Value) -> Option<Self> {
        let mut mcp_servers = servers(&frame["mcp_servers"])?;
        let mut native_tools = Vec::new();
        for server in &mut mcp_servers {
            // Init lists model-visible names. An empty list is authoritative
            // only for a connected server.
            server.tools = (server.status == "connected").then(Vec::new);
        }
        for tool in names(&frame["tools"], label)? {
            if let Some(qualified) = tool.strip_prefix("mcp__") {
                let mut matches = mcp_servers.iter_mut().filter_map(|server| {
                    let suffix = qualified.strip_prefix(&server.name)?.strip_prefix("__")?;
                    Some((server, suffix))
                });
                let (server, name) = matches.next()?;
                if name.is_empty() || matches.next().is_some() {
                    return None;
                }
                server.tools.as_mut()?.push(name.to_owned());
            } else {
                native_tools.push(tool);
            }
        }
        Some(Self {
            native_tools: Some(native_tools),
            mcp_servers,
        })
    }
}
