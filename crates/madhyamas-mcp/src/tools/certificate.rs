//! Certificate information MCP tool.

use reqwest::Client;
use serde_json::{json, Value};

use super::tool_trait::McpTool;
use crate::types::{ContentBlock, McpError, ToolAnnotations};

/// Get the CA certificate information for the proxy.
pub struct GetCertInfoTool;

#[async_trait::async_trait]
impl McpTool for GetCertInfoTool {
    fn name(&self) -> &str {
        "madhyamas_get_cert_info"
    }

    fn description(&self) -> &str {
        "Get the proxy's CA certificate details (subject, issuer, validity, \
         download URL) needed to configure browsers/clients for HTTPS \
         interception."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations::public())
    }

    async fn execute(
        &self,
        client: &Client,
        api_url: &str,
        _arguments: &Value,
    ) -> Result<Vec<ContentBlock>, McpError> {
        let base = api_url.trim_end_matches('/');
        let url = format!("{}/api/cert/ca", base);
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| McpError::Http(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(McpError::Http(format!("HTTP {}: {}", status, body)));
        }

        // GET /api/cert/ca returns raw PEM text (not JSON).
        let pem = resp
            .text()
            .await
            .map_err(|e| McpError::Parse(e.to_string()))?;
        let preview = if pem.len() > 200 {
            let cut: String = pem.chars().take(200).collect();
            format!("{cut}...")
        } else {
            pem
        };

        Ok(vec![ContentBlock::Text {
            text: format!(
                "CA Certificate (PEM):\n  Download: {}/api/cert/ca\n  Format: X.509 PEM\n\n{}",
                base, preview
            ),
        }])
    }
}
