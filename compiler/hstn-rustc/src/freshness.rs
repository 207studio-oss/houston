use std::fs::{self, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

use hstn_sys::unique_staging_path;

pub fn start_marker(dir: &Path) -> io::Result<SystemTime> {
    fs::create_dir_all(dir)?;
    let path = unique_staging_path(dir);
    let stamp = fs::File::create(&path)?.metadata()?.modified();
    fs::remove_file(&path)?;
    stamp
}

pub fn modified_since(meta: &Metadata, marker: SystemTime) -> io::Result<bool> {
    Ok(meta.modified()? >= marker)
}

pub fn changed_since(meta: &Metadata, marker: SystemTime) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let since = marker
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let marker = (since.as_secs() as i64, i64::from(since.subsec_nanos()));
        if (meta.ctime(), meta.ctime_nsec()) >= marker {
            return Ok(true);
        }
    }
    modified_since(meta, marker)
}
