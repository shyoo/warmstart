//! Binary entry point for the native `warmstart-mcp` stdio MCP server.

fn main() {
    if let Err(err) = warmstart_mcp::run_stdio() {
        eprintln!("warmstart-mcp fatal error: {err}");
        std::process::exit(1);
    }
}
