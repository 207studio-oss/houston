#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    Elf,
    MachO,
    Coff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugFormat {
    SplitDwarf,
    MachOoso,
    PackedPdb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinnedLinker {
    BundledLld,
    AppleLd,
    BundledLldLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostProfile {
    pub os: &'static str,
    pub arch: &'static str,
    pub object_format: ObjectFormat,
    pub debug_format: DebugFormat,
    pub linker: PinnedLinker,
}

pub fn host_profile() -> HostProfile {
    let arch = std::env::consts::ARCH;
    #[cfg(target_os = "macos")]
    {
        HostProfile {
            os: "macos",
            arch,
            object_format: ObjectFormat::MachO,
            debug_format: DebugFormat::MachOoso,
            linker: PinnedLinker::AppleLd,
        }
    }
    #[cfg(target_os = "linux")]
    {
        HostProfile {
            os: "linux",
            arch,
            object_format: ObjectFormat::Elf,
            debug_format: DebugFormat::SplitDwarf,
            linker: PinnedLinker::BundledLld,
        }
    }
    #[cfg(windows)]
    {
        HostProfile {
            os: "windows",
            arch,
            object_format: ObjectFormat::Coff,
            debug_format: DebugFormat::PackedPdb,
            linker: PinnedLinker::BundledLldLink,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        HostProfile {
            os: std::env::consts::OS,
            arch,
            object_format: ObjectFormat::Elf,
            debug_format: DebugFormat::SplitDwarf,
            linker: PinnedLinker::BundledLld,
        }
    }
}
