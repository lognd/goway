//! goway binary entry point; all logic lives in the library.

use std::process::ExitCode;

use clap::Parser as _;

fn main() -> ExitCode {
    let renderer = goway::render::Renderer::new(goway::render::ColorWhen::default());
    if goway::doubleclick::handle(renderer) {
        return ExitCode::SUCCESS;
    }
    goway::main_with(&goway::cli::Cli::parse())
}
