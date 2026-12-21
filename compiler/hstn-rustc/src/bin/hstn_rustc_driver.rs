#![feature(rustc_private)]

extern crate rustc_driver;
extern crate rustc_interface;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

#[path = "../driver.rs"]
mod driver;
#[path = "../trace.rs"]
mod trace;

use std::path::Path;
use std::process::ExitCode;

const INTERNAL_TRACE_ENV: &str = "HSTN_INTERNAL_TRACE";

fn main() -> ExitCode {
    rustc_driver::install_ice_hook("hstn-rustc-driver", |_| ());
    let args: Vec<String> = std::env::args().collect();
    if let Some(trace_path) = std::env::var_os(INTERNAL_TRACE_ENV)
        && !trace_path.is_empty()
    {
        return driver::run_traced_in_process(&args, Path::new(&trace_path));
    }
    driver::run_plain_in_process(&args)
}
