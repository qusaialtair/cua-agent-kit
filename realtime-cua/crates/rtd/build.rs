// SPDX-License-Identifier: MIT

// ScreenCaptureKit's Swift bridge links libswift_Concurrency through @rpath.
// Transitive dependency link arguments do not reliably reach the final binary,
// so emit the macOS Swift runtime rpaths here. This mirrors cua-driver's own
// macOS build setup.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    let mut dirs = Vec::new();
    if let Ok(out) = std::process::Command::new("xcode-select")
        .arg("-p")
        .output()
    {
        if out.status.success() {
            let developer_dir =
                std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            for sub in [
                "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/macosx",
                "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.5/macosx",
                "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-6.2/macosx",
                "usr/lib/swift/macosx",
                "usr/lib/swift-5.5/macosx",
                "usr/lib/swift-6.2/macosx",
            ] {
                dirs.push(developer_dir.join(sub));
            }
        }
    }
    if let Ok(out) = std::process::Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
    {
        if out.status.success() {
            let swiftc = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if let Some(usr_dir) = swiftc.parent().and_then(std::path::Path::parent) {
                for sub in [
                    "lib/swift/macosx",
                    "lib/swift-5.5/macosx",
                    "lib/swift-6.2/macosx",
                ] {
                    dirs.push(usr_dir.join(sub));
                }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        if dir.is_dir() {
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        }
    }
}
