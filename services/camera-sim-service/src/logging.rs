use std::io::IsTerminal;

use clap::ValueEnum;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

use crate::reporting;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum LogFormat {
    Auto,
    Json,
    Compact,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

pub fn init(format: LogFormat, color: ColorChoice, report_errors: bool) {
    let terminal = std::io::stdout().is_terminal();
    let format = match format {
        LogFormat::Auto if terminal => LogFormat::Compact,
        LogFormat::Auto => LogFormat::Json,
        explicit => explicit,
    };
    let ansi = match color {
        ColorChoice::Auto => terminal && std::env::var_os("NO_COLOR").is_none(),
        ColorChoice::Always => true,
        ColorChoice::Never => false,
    };

    let registry = tracing_subscriber::registry().with(report_errors.then(reporting::error_layer));
    match format {
        LogFormat::Json => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .json()
                    .with_filter(env_filter()),
            )
            .init(),
        LogFormat::Compact | LogFormat::Auto => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(ansi)
                    .compact()
                    .with_filter(env_filter()),
            )
            .init(),
    }
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}
