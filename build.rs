//! 构建脚本：Windows 下为程序嵌入图标与版本信息。

#[path = "src/icon.rs"]
#[allow(dead_code)]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/ios/cmio.m");
    println!("cargo:rustc-check-cfg=cfg(has_libde265)");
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
        let de265_dir = std::path::Path::new("third_party/libde265");
        if de265_dir.join("libde265/de265.h").is_file() {
            let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
            let gen_inc = out_dir.join("de265_inc");
            let gen_sub = gen_inc.join("libde265");
            std::fs::create_dir_all(&gen_sub).expect("create de265_inc");
            std::fs::write(
                gen_sub.join("de265-version.h"),
                "#ifndef LIBDE265_VERSION_H\n#define LIBDE265_VERSION_H\n#define LIBDE265_NUMERIC_VERSION 0x01001000\n#define LIBDE265_VERSION \"1.0.16\"\n#endif\n",
            )
            .expect("write de265-version.h");
            std::fs::write(
                gen_inc.join("config.h"),
                "#define HAVE_STDINT_H 1\n#define HAVE_STDBOOL_H 1\n#define HAVE_SSE4_1 1\n",
            )
            .expect("write config.h");

            // Compile win32cond.c as C
            cc::Build::new()
                .file(de265_dir.join("extra/win32cond.c"))
                .include(de265_dir)
                .include(&gen_inc)
                .define("LIBDE265_STATIC_BUILD", None)
                .warnings(false)
                .compile("de265_win32cond");

            let mut cxx = cc::Build::new();
            cxx.cpp(true)
                .include(de265_dir)
                .include(de265_dir.join("libde265"))
                .include(&gen_inc)
                .include(&gen_sub)
                .define("LIBDE265_STATIC_BUILD", None)
                .define("HAVE_CONFIG_H", None)
                .define("HAVE_SSE4_1", "1")
                .define("_CRT_SECURE_NO_WARNINGS", None)
                .warnings(false);

            let sources = [
                "alloc_pool.cc", "bitstream.cc", "cabac.cc", "contextmodel.cc",
                "de265.cc", "deblock.cc", "decctx.cc", "dpb.cc",
                "fallback-dct.cc", "fallback-deblk.cc", "fallback-intrapred.cc",
                "fallback-motion.cc", "fallback.cc", "image-io.cc", "image.cc",
                "intrapred.cc", "md5.cc", "motion.cc", "nal-parser.cc", "nal.cc",
                "pps.cc", "quality.cc", "refpic.cc", "sao.cc", "scan.cc", "sei.cc",
                "slice.cc", "sps.cc", "threads.cc", "transform.cc", "util.cc",
                "visualize.cc", "vps.cc", "vui.cc",
                "x86/sse.cc", "x86/sse-motion.cc", "x86/sse-dct.cc",
                "x86/sse-intrapred.cc", "x86/sse-deblk.cc",
            ];
            for src in sources {
                cxx.file(de265_dir.join("libde265").join(src));
            }
            cxx.compile("de265");
            println!("cargo:rustc-cfg=has_libde265");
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
