mod cli;
mod context;
mod daemon;
mod fs_util;
mod mcp;
mod mcp_binding;
mod model;
mod oauth;
mod patch;
mod protocol;
mod store;
mod tools;
mod tree_view;
mod tui;

type Result<T> = std::result::Result<T, String>;

#[cfg(test)]
mod formal_tests;

fn main() -> std::process::ExitCode {
    let result = cli::run();
    mcp::close_sessions();
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("teamagents: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
