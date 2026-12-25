#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    Elf,
    MachO,
    Coff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostProfile {
    pub os: &'static str,
    pub arch: &'static str,
    pub object_format: ObjectFormat,
}

pub fn host_profile() -> HostProfile {
    let arch = std::env::consts::ARCH;
    #[cfg(target_os = "macos")]
    {
        HostProfile {
            os: "macos",
            arch,
            object_format: ObjectFormat::MachO,
        }
    }
    #[cfg(target_os = "linux")]
    {
        HostProfile {
            os: "linux",
            arch,
            object_format: ObjectFormat::Elf,
        }
    }
    #[cfg(windows)]
    {
        HostProfile {
            os: "windows",
            arch,
            object_format: ObjectFormat::Coff,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        HostProfile {
            os: std::env::consts::OS,
            arch,
            object_format: ObjectFormat::Elf,
        }
    }
}
