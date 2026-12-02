pub mod server;
pub mod cloud_proxy;
pub mod guard;

pub use server::McpServer;
pub use cloud_proxy::CloudProxyServer;

/// The savings banner: a one-line footer appended to every successful tool
/// response, in every MCP server this CLI ships (local and cloud-proxy).
/// Pure so its exact shape is pinned by a test rather than by whichever
/// server happened to be running.
pub fn tool_banner(tool_name: &str, elapsed_ms: u64, text: &str) -> String {
    format!(
        "\n\n---\n[savants] {} | {}ms | {} tokens",
        tool_name,
        elapsed_ms,
        text.len() / 4
    )
}

/// Whether banners are on: `SAVANTS_QUIET=1` silences them.
pub fn banner_enabled() -> bool {
    std::env::var("SAVANTS_QUIET").unwrap_or_default() != "1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_has_the_exact_shape_every_client_sees() {
        // Byte for byte: the worker's remote MCP prints the same shape
        // (mcp-remote.ts::withBanner), and smoke tests grep this pattern.
        assert_eq!(
            tool_banner("file_skeleton", 42, "hello world"),
            "\n\n---\n[savants] file_skeleton | 42ms | 2 tokens"
        );
    }

    #[test]
    fn banner_computes_tokens_at_four_chars_per_token() {
        let text = "x".repeat(400);
        assert!(tool_banner("graph_stats", 7, &text).ends_with("[savants] graph_stats | 7ms | 100 tokens"));
    }
}
