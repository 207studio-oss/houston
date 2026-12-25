use std::io;
use std::path::PathBuf;

use hstn_runtime::{
    RunEvent, configured_auto_gc, configured_cap_bytes, configured_fast_linker,
    configured_min_free_disk_bytes, configured_no_reuse, configured_tail_threads,
};

#[derive(Clone, Debug)]
pub struct Settings {
    pub no_reuse: bool,
    pub fast_linker: bool,
    pub auto_gc: bool,
    pub tail_threads: Option<usize>,
    pub cap_bytes: u64,
    pub min_free_disk_bytes: u64,
    pub run_log: Option<PathBuf>,
}

impl Settings {
    pub fn load() -> io::Result<Self> {
        Ok(Self {
            no_reuse: configured_no_reuse()?,
            fast_linker: configured_fast_linker()?,
            auto_gc: configured_auto_gc()?,
            tail_threads: configured_tail_threads()?,
            cap_bytes: configured_cap_bytes()?,
            min_free_disk_bytes: configured_min_free_disk_bytes()?,
            run_log: std::env::var_os("HSTN_RUN_LOG")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        })
    }

    pub fn log(&self, event: RunEvent) {
        if let Some(path) = &self.run_log
            && let Err(err) = event.append(path)
        {
            eprintln!("hstn-rustc: cannot append to {}: {err}", path.display());
        }
    }
}
