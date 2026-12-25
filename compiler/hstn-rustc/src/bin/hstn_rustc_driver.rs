#![feature(rustc_private)]

extern crate rustc_attr_parsing;
extern crate rustc_driver;
extern crate rustc_interface;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_structures;

#[path = "../driver.rs"]
mod driver;
#[path = "../trace.rs"]
mod trace;

use std::path::Path;
use std::process::ExitCode;

const INTERNAL_TRACE_ENV: &str = "HSTN_INTERNAL_TRACE";
const INTERNAL_ARGS_FILE_ENV: &str = "HSTN_INTERNAL_ARGS_FILE";

fn load_driver_args() -> Result<Vec<String>, ExitCode> {
    if let Some(args_path) = std::env::var_os(INTERNAL_ARGS_FILE_ENV)
        && !args_path.is_empty()
    {
        let bytes = std::fs::read(&args_path).map_err(|err| {
            eprintln!("hstn-rustc-driver: failed to read args file: {err}");
            ExitCode::FAILURE
        })?;
        let decoded = trace::decode_args(&bytes).map_err(|err| {
            eprintln!("hstn-rustc-driver: failed to decode args file: {err}");
            ExitCode::FAILURE
        })?;
        return Ok(decoded);
    }
    Ok(std::env::args().collect())
}

fn main() -> ExitCode {
    rustc_driver::install_ice_hook("hstn-rustc-driver", |_| ());
    let args = match load_driver_args() {
        Ok(args) => args,
        Err(code) => return code,
    };
    if let Some(trace_path) = std::env::var_os(INTERNAL_TRACE_ENV)
        && !trace_path.is_empty()
    {
        return driver::run_traced_in_process(&args, Path::new(&trace_path));
    }
    driver::run_plain_in_process(&args)
}
