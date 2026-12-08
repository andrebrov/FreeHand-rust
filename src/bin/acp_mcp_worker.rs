fn main() {
    std::process::exit(if freehand::acp_mcp::worker().is_ok() { 0 } else { 1 });
}
