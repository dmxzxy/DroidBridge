//! 生成测试用的最小 APK：只有清单和资源表，不能真的安装。
//! 应用名称写在资源表里，命令行上给出的第一个名称就是它（默认是“计算器”）。
//! 用法：cargo run --example mini_apk -- <输出的 .apk> [应用名称]
//! tests/harmony_mirror.rs 里安装 APK 的测试用它：自动安装要读出安装包里的应用名称，和手机上安装确认页核对。

use std::io::Write;

fn u16le(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

fn u32le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

/// 字符串池：`words` 依次排在一起（UTF-16）
fn pool(words: &[&str]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for word in words {
        offsets.extend(u32le(data.len() as u32));
        data.extend(u16le(word.encode_utf16().count() as u16));
        data.extend(word.encode_utf16().flat_map(u16le));
        data.push(0);
    }
    let mut out = Vec::new();
    out.extend(u16le(0x0001));
    out.extend(u16le(28));
    out.extend(u32le((28 + offsets.len() + data.len()) as u32));
    out.extend(u32le(words.len() as u32));
    out.extend(u32le(0));
    out.extend(u32le(0));
    out.extend(u32le((28 + offsets.len()) as u32));
    out.extend(u32le(0));
    out.extend(offsets);
    out.extend(data);
    out
}

/// 清单（编译后的二进制 XML）：一个字符串池、manifest 元素、application 元素
fn manifest(label: &str) -> Vec<u8> {
    let strings = ["manifest", "package", "versionName", "application", "label", "org.example.mini", "1.0", label];
    let id = |word: &str| strings.iter().position(|s| *s == word).unwrap() as u32;
    let element = |name: &str, attrs: &[(&str, u8, u32)]| {
        let mut out = Vec::new();
        out.extend(u16le(0x0102));
        out.extend(u16le(16));
        out.extend(u32le((36 + attrs.len() * 20) as u32));
        out.extend(u32le(0));
        out.extend(u32le(0));
        out.extend(u32le(0));
        out.extend(u32le(id(name)));
        out.extend(u16le(20));
        out.extend(u16le(20));
        out.extend(u16le(attrs.len() as u16));
        out.extend([0; 6]);
        for (name, kind, data) in attrs {
            out.extend(u32le(0));
            out.extend(u32le(id(name)));
            out.extend(u32le(!0));
            out.extend(u16le(8));
            out.push(0);
            out.push(*kind);
            out.extend(u32le(*data));
        }
        out
    };
    let mut xml = Vec::new();
    xml.extend(u16le(0x0003));
    xml.extend(u16le(8));
    xml.extend(u32le(0));
    xml.extend(pool(&strings));
    xml.extend(element("manifest", &[("package", 0x03, 5), ("versionName", 0x03, 6)]));
    // 应用名称指向资源表里编号 0x7f110000 的资源
    xml.extend(element("application", &[("label", 0x01, 0x7f11_0000)]));
    let size = xml.len() as u32;
    xml[4..8].copy_from_slice(&u32le(size));
    xml
}

/// 资源表：开头一个字符串池放着应用名称，一个包，包里一种资源类型，类型的第 0 项就是应用名称
fn resources(label: &str) -> Vec<u8> {
    // 资源类型块：头 20 字节、64 字节的配置、一项的偏移、这一项（8 字节的头 + 8 字节的值）
    let mut ty = Vec::new();
    ty.extend(u16le(0x0201));
    ty.extend(u16le(84));
    ty.extend(u32le(0));
    ty.extend([0x11, 0]);
    ty.extend([0; 2]);
    ty.extend(u32le(1));
    ty.extend(u32le(88));
    ty.extend([0; 64]);
    ty.extend(u32le(0));
    ty.extend(u16le(8));
    ty.extend(u16le(0));
    ty.extend(u32le(0));
    ty.extend(u16le(8));
    ty.push(0);
    ty.push(0x03);
    ty.extend(u32le(0));
    let size = ty.len() as u32;
    ty[4..8].copy_from_slice(&u32le(size));

    let (type_names, key_names) = (pool(&["string"]), pool(&["app_name"]));
    let mut package = vec![0; 288];
    package[0..2].copy_from_slice(&u16le(0x0200));
    package[2..4].copy_from_slice(&u16le(288));
    package[8..12].copy_from_slice(&u32le(0x7f));
    package[268..272].copy_from_slice(&u32le(288));
    package[276..280].copy_from_slice(&u32le((288 + type_names.len()) as u32));
    package.extend(type_names);
    package.extend(key_names);
    package.extend(ty);
    let size = package.len() as u32;
    package[4..8].copy_from_slice(&u32le(size));

    let mut table = vec![0; 12];
    table[0..2].copy_from_slice(&u16le(0x0002));
    table[2..4].copy_from_slice(&u16le(12));
    table[8..12].copy_from_slice(&u32le(1));
    table.extend(pool(&[label]));
    table.extend(package);
    let size = table.len() as u32;
    table[4..8].copy_from_slice(&u32le(size));
    table
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(out), label) = (args.first(), args.get(1).map(String::as_str).unwrap_or("计算器")) else {
        eprintln!("用法：mini_apk <输出的 .apk> [应用名称]");
        std::process::exit(2);
    };
    let mut zip = zip::ZipWriter::new(std::fs::File::create(out)?);
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("AndroidManifest.xml", stored)?;
    zip.write_all(&manifest(label))?;
    zip.start_file("resources.arsc", stored)?;
    zip.write_all(&resources(label))?;
    zip.finish()?;
    Ok(())
}
