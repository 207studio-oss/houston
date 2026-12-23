use std::env;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=RUSTC");
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());

    let sysroot_out = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .expect("failed to query rustc --print sysroot");
    assert!(sysroot_out.status.success(), "rustc --print sysroot failed");
    let sysroot = String::from_utf8(sysroot_out.stdout)
        .expect("non-UTF-8 sysroot")
        .trim()
        .to_string();

    let vv_out = Command::new(&rustc)
        .arg("-vV")
        .output()
        .expect("failed to query rustc -vV");
    assert!(vv_out.status.success(), "rustc -vV failed");

    let mut hash = [0u8; 32];
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for (idx, &b) in vv_out.stdout.iter().enumerate() {
        state ^= b as u64;
        state = state.wrapping_mul(0x0100_0000_01b3);
        hash[idx % 32] ^= (state >> 24) as u8;
    }
    let mut hex = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in hash {
        hex.push(HEX[(b >> 4) as usize] as char);
        hex.push(HEX[(b & 0x0f) as usize] as char);
    }

    println!("cargo:rustc-env=HSTN_PINNED_SYSROOT={sysroot}");
    println!("cargo:rustc-env=HSTN_BUNDLE_HEX={hex}");

    #[cfg(target_os = "macos")]
    {
        let driver = std::fs::read_dir(format!("{sysroot}/lib"))
            .expect("read rustc library directory")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .find(|name| name.starts_with("librustc_driver-") && name.ends_with(".dylib"))
            .expect("missing librustc_driver dylib");
        println!("cargo:rustc-env=HSTN_DRIVER_DYLIB={driver}");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    println!("cargo:rustc-link-arg=-Wl,-rpath,{sysroot}/lib");
}
