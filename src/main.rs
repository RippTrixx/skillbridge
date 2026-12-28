//! `skillbridge`: mine programs into proven, sandboxed agent skills and serve
//! them to your own agent over MCP. See `skillbridge --help`.

fn main() {
    std::process::exit(skillbridge::cli::main());
}
