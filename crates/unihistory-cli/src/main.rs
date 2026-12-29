//! The `unihistory` command: keeps the conversations of coding agents in one append-only history and continues them in any agent..

#![cfg_attr(not(windows), forbid(unsafe_code))]

mod cli;
mod commands;
mod error;
mod render;
mod resolve;

use std::process::ExitCode;

use clap::Parser;

use self::cli::Cli;

fn main() -> ExitCode {
    match Cli::parse().run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("unihistory: {}", error::format_error(&error));
            ExitCode::FAILURE
        }
    }
}
