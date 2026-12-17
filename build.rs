//! 构建脚本：Windows 下为程序嵌入图标与版本信息。

#[path = "src/icon.rs"]
#[allow(dead_code)]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/ios/cmio.m");
    println!("cargo:rerun-if-changed=web/index.html");
    println!("cargo:rerun-if-changed=web/app.css");
    for entry in std::fs::read_dir("web/js").into_iter().flatten().flatten() {
        println!("cargo:rerun-if-changed={}", entry.path().display());
    }
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("droidbridge.ico");
        std::fs::write(&out, icon::ico()).expect("write ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(out.to_str().unwrap());
        res.set("ProductName", "DroidBridge");
        res.set("FileDescription", "DroidBridge");
        if let Err(e) = res.compile() {
            // 缺少资源编译器时不阻断构建，只是没有图标
            println!("cargo:warning=failed to embed Windows icon: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/ios/cmio.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("droidbridge_ios_cmio");
        for fw in [
            "AVFoundation",
            "CoreFoundation",
            "CoreMedia",
            "CoreMediaIO",
            "CoreVideo",
            "VideoToolbox",
            "Foundation",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
        // Standalone `droidbridge` server binary needs an embedded Info.plist with
        // NSCameraUsageDescription so macOS TCC never aborts on CoreMediaIO access.
        let plist_path = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap())
            .join("droidbridge-server-Info.plist");
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
        let plist = format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n<dict>\n",
                "  <key>CFBundleIdentifier</key><string>io.github.dmxzxy.droidbridge.server</string>\n",
                "  <key>CFBundleName</key><string>DroidBridge</string>\n",
                "  <key>CFBundleShortVersionString</key><string>{v}</string>\n",
                "  <key>CFBundleVersion</key><string>{v}</string>\n",
                "  <key>NSCameraUsageDescription</key><string>DroidBridge captures USB-connected iPhone and iPad screens via macOS CoreMediaIO.</string>\n",
                "  <key>NSLocalNetworkUsageDescription</key><string>DroidBridge connects to other computers on your local network to share devices.</string>\n",
                "</dict>\n</plist>\n"
            ),
            v = version
        );
        std::fs::write(&plist_path, plist).expect("write server Info.plist");
        println!(
            "cargo:rustc-link-arg-bin=droidbridge=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist_path.display()
        );
    }
}
