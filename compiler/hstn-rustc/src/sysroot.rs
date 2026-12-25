use std::io;
use std::path::{Path, PathBuf};

const DRIVER_LIB: &str = env!("HSTN_DRIVER_LIB");

pub fn pinned_sysroot() -> io::Result<PathBuf> {
    let compiled = Path::new(env!("HSTN_PINNED_SYSROOT"));
    let root = env_dir("HSTN_SYSROOT")
        .or_else(|| rustup_toolchain(compiled))
        .unwrap_or_else(|| compiled.to_owned());
    let lib = root.join(DRIVER_LIB);
    if !lib.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "missing {}. Set HSTN_SYSROOT to the matching nightly",
                lib.display()
            ),
        ));
    }
    Ok(root)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn rustup_toolchain(compiled: &Path) -> Option<PathBuf> {
    if compiled.parent()?.file_name()? != "toolchains" {
        return None;
    }
    let home =
        env_dir("RUSTUP_HOME").or_else(|| std::env::home_dir().map(|p| p.join(".rustup")))?;
    Some(home.join("toolchains").join(compiled.file_name()?))
}
