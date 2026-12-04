//! 读取 APK 里的应用信息。
//!
//! 手机上的安装确认页只写着应用名称，自动点“继续安装”之前要拿它和安装包里的名称核对，
//! 所以要从 APK 的清单（编译后的二进制 XML）和资源表里读出应用名称。各个语言下的名称都读出来，
//! 因为不知道手机用的是哪一种语言。

use std::io::Read;
use std::path::Path;

/// 块的类型：字符串池、整份 XML、XML 里的起始元素、资源表里的一个包、资源表里的一种资源类型
const STRING_POOL: u16 = 0x0001;
const XML: u16 = 0x0003;
const START_ELEMENT: u16 = 0x0102;
const TABLE_PACKAGE: u16 = 0x0200;
const TABLE_TYPE: u16 = 0x0201;
/// 值的类型：对另一个资源的引用、一段文字
const VALUE_REFERENCE: u8 = 0x01;
const VALUE_STRING: u8 = 0x03;
/// 字符串池的头有 28 字节，偏移表从这后面开始
const POOL_HEAD: usize = 28;

/// APK 的应用信息
#[derive(Debug)]
pub(crate) struct Info {
    pub(crate) package: String,
    pub(crate) version: String,
    /// 应用名称：清单里直接写的是文字时只有这一个；写的是资源引用时是各个语言下的名称
    pub(crate) labels: Vec<String>,
}

/// 读出 APK 的包名、版本号和应用名称；文件不是 APK 或者内容读不懂时为 None
pub(crate) fn read(path: &Path) -> Option<Info> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let manifest = entry(&mut zip, "AndroidManifest.xml")?;
    let table = entry(&mut zip, "resources.arsc");
    parse(&manifest, table.as_deref())
}

fn entry(zip: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    // 清单和资源表再大也用不到 64 MB，超过说明这个文件不是 APK
    zip.by_name(name).ok()?.take(64 << 20).read_to_end(&mut out).ok()?;
    Some(out)
}

fn u16at(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).and_then(|s| s.try_into().ok()).map(u16::from_le_bytes)
}

fn u32at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes)
}

/// 依次取出文件里的块：(类型, 头长度, 整块的内容)。块里的各种位置都是相对块的起始位置说的；长度对不上的地方起到此为止
fn chunks(buf: &[u8]) -> impl Iterator<Item = (u16, usize, &[u8])> {
    let mut rest = buf;
    std::iter::from_fn(move || {
        let (kind, head, size) = (u16at(rest, 0)?, u16at(rest, 2)? as usize, u32at(rest, 4)? as usize);
        let (chunk, tail) = rest.split_at_checked(size)?;
        chunk.get(head..)?;
        rest = tail;
        Some((kind, head, chunk))
    })
}

/// 字符串池里的全部字符串
fn string_pool(pool: &[u8], head: usize) -> Option<Vec<String>> {
    let count = u32at(pool, 8)? as usize;
    let utf8 = u32at(pool, 16)? & 0x100 != 0;
    let start = u32at(pool, 20)? as usize;
    (0..count).map(|i| string_at(pool, start + u32at(pool, head + i * 4)? as usize, utf8)).collect()
}

/// 字符串池里从 `at` 开始的一个字符串；UTF-8 和 UTF-16 两种编码的长度写法不同
fn string_at(b: &[u8], at: usize, utf8: bool) -> Option<String> {
    if utf8 {
        // 先是字符数，再是用到的字节数
        let (_, at) = utf8_len(b, at)?;
        let (len, at) = utf8_len(b, at)?;
        let bytes = b.get(at..at + len)?;
        let end = bytes.iter().position(|&c| c == 0).unwrap_or(len);
        return Some(String::from_utf8_lossy(&bytes[..end]).into_owned());
    }
    let mut len = u16at(b, at)? as usize;
    let mut at = at + 2;
    if len & 0x8000 != 0 {
        len = ((len & 0x7fff) << 16) | u16at(b, at)? as usize;
        at += 2;
    }
    let units: Vec<u16> = (0..len).map(|i| u16at(b, at + i * 2)).collect::<Option<_>>()?;
    Some(String::from_utf16_lossy(&units))
}

/// UTF-8 字符串的一个长度：不到 128 时占 1 个字节，否则占 2 个字节。返回 (长度, 下一个位置)
fn utf8_len(b: &[u8], at: usize) -> Option<(usize, usize)> {
    let first = *b.get(at)? as usize;
    if first & 0x80 == 0 {
        return Some((first, at + 1));
    }
    Some((((first & 0x7f) << 8) | *b.get(at + 1)? as usize, at + 2))
}

/// 从清单里取包名、版本号和应用名称；应用名称是资源引用时到资源表里查
fn parse(xml: &[u8], table: Option<&[u8]>) -> Option<Info> {
    let mut strings: Vec<String> = Vec::new();
    let (mut package, mut version, mut label) = (None, None, None);
    // 清单整体是一块 XML，字符串池和各个元素在它的头后面
    let Some((XML, head, _)) = chunks(xml).next() else { return None };
    for (kind, head, chunk) in chunks(xml.get(head..)?) {
        if kind == STRING_POOL {
            strings = string_pool(chunk, head)?;
        } else if kind == START_ELEMENT {
            // 头之后依次是：命名空间、元素名、属性从哪里开始（相对这里）、每个属性多大、有几个属性
            let text = |at: usize| u32at(chunk, at).and_then(|i| strings.get(i as usize).cloned());
            let Some(element) = text(head + 4) else { continue };
            let (start, size, count) = (u16at(chunk, head + 8)? as usize, u16at(chunk, head + 10)? as usize, u16at(chunk, head + 12)? as usize);
            if size < 20 {
                return None;
            }
            for i in 0..count {
                let at = head + start + i * size;
                // 每个属性：命名空间、名字、原始文字、值（大小、保留、类型、数据）
                let (Some(name), Some(data_type), Some(data)) = (text(at + 4), chunk.get(at + 15).copied(), u32at(chunk, at + 16)) else {
                    continue;
                };
                match (element.as_str(), name.as_str()) {
                    ("manifest", "package") if data_type == VALUE_STRING => package = strings.get(data as usize).cloned(),
                    ("manifest", "versionName") if data_type == VALUE_STRING => version = strings.get(data as usize).cloned(),
                    ("application", "label") => label = Some((data_type, data)),
                    _ => {}
                }
            }
        }
    }
    let labels = match label? {
        (VALUE_STRING, data) => vec![strings.get(data as usize).cloned()?],
        (VALUE_REFERENCE, id) => {
            let found = table.map(|t| resource_strings(t, id)).unwrap_or_default();
            (!found.is_empty()).then_some(found)?
        }
        _ => return None,
    };
    Some(Info { package: package?, version: version.unwrap_or_default(), labels })
}

/// 资源表里编号为 `id` 的字符串资源在各个配置下的文字
fn resource_strings(table: &[u8], id: u32) -> Vec<String> {
    let mut out = Vec::new();
    reference_strings(table, id, 0, &mut out);
    out.sort();
    out.dedup();
    out
}

fn reference_strings(table: &[u8], id: u32, depth: usize, out: &mut Vec<String>) {
    // 引用不会套很多层，超过说明资源表写坏了
    if depth > 4 {
        return;
    }
    // 资源表开头是它自己的头（类型、长度、有几个包）
    let Some((_, head, _)) = chunks(table).next() else { return };
    let Some(rest) = table.get(head..) else { return };
    // 取值用的字符串有两种放法：早一些的资源表放在每个资源类型块自己的末尾，
    // 新一些的集中放在表开头的一个字符串池里，各个包共用
    let global = chunks(rest).next().filter(|(kind, _, _)| *kind == STRING_POOL).and_then(|(_, head, pool)| string_pool(pool, head));
    for (kind, head, package) in chunks(rest) {
        // 包在资源编号里占最高的 8 位
        if kind != TABLE_PACKAGE || u32at(package, 8).is_none_or(|x| x != id >> 24) {
            continue;
        }
        let Some(body) = package.get(head..) else { continue };
        for (kind, head, ty) in chunks(body) {
            // 资源编号由三段组成：包、资源类型、这一类里的序号
            if kind != TABLE_TYPE || ty[8] != ((id >> 16) & 0xff) as u8 {
                continue;
            }
            let Some(offsets) = offsets(ty, head) else { continue };
            match entry_value(ty, &offsets, (id & 0xffff) as usize) {
                Some((VALUE_STRING, at)) => {
                    let own = type_strings(ty, &offsets);
                    let strings = own.as_deref().or(global.as_deref());
                    out.extend(strings.and_then(|strings| strings.get(at).cloned()));
                }
                Some((VALUE_REFERENCE, to)) => reference_strings(table, to as u32, depth + 1, out),
                _ => {}
            }
        }
    }
}

/// 资源类型块的偏移表展开成每一项相对取值区起点的偏移；没有的项是 u32::MAX
fn offsets(ty: &[u8], head: usize) -> Option<Vec<u32>> {
    // 偏移表有三种写法：每项 4 字节；每项 2 字节（数值要乘 4）；稀疏表，每项是（序号, 偏移 ÷ 4）
    let (layout, count) = (*ty.get(9)? & 3, u32at(ty, 12)? as usize);
    let mut out = vec![u32::MAX; count];
    for i in 0..count {
        let (index, offset) = match layout {
            0 => (i, u32at(ty, head + i * 4)?),
            1 => (u16at(ty, head + i * 4)? as usize, u32::from(u16at(ty, head + i * 4 + 2)?) * 4),
            _ => (i, u32::from(u16at(ty, head + i * 2)?) * 4),
        };
        *out.get_mut(index)? = offset;
    }
    Some(out)
}

/// 资源类型块里第 `index` 项的取值：(类型, 数据)。没有这一项，或者它的取值是一组键值时为 None
fn entry_value(ty: &[u8], offsets: &[u32], index: usize) -> Option<(u8, usize)> {
    let offset = *offsets.get(index)?;
    if offset == u32::MAX {
        return None;
    }
    let at = u32at(ty, 16)? as usize + offset as usize;
    let value = at + u16at(ty, at)? as usize;
    if u16at(ty, at + 2)? & 1 != 0 {
        return None;
    }
    Some((*ty.get(value + 3)?, u32at(ty, value + 4)? as usize))
}

/// 资源类型块自己的字符串池，排在最后一项取值的后面；这个块没有自己的字符串池时为 None
fn type_strings(ty: &[u8], offsets: &[u32]) -> Option<Vec<String>> {
    let start = u32at(ty, 16)? as usize;
    let last = offsets.iter().filter(|offset| **offset != u32::MAX).map(|offset| start + *offset as usize).max()?;
    // 一项取值占多少：简单的项是头加一个值，复杂的项是头加若干组（父引用、名称、值）
    let mut end = last + u16at(ty, last)? as usize;
    end += if u16at(ty, last + 2)? & 1 != 0 { u32at(ty, end - 4)? as usize * 12 } else { u16at(ty, end)? as usize };
    let at = (end + 3) & !3;
    if u16at(ty, at)? != STRING_POOL {
        return None;
    }
    let size = u32at(ty, at + 4)? as usize;
    string_pool(ty.get(at..at + size)?, POOL_HEAD)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16le(v: u16) -> [u8; 2] {
        v.to_le_bytes()
    }
    fn u32le(v: u32) -> [u8; 4] {
        v.to_le_bytes()
    }
    fn words<'a>(list: &[&'a str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// 字符串池：`list` 依次排在一起
    fn pool(utf8: bool, list: &[&str]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for w in list {
            offsets.extend(u32le(data.len() as u32));
            if utf8 {
                data.extend([w.chars().count() as u8, w.len() as u8]);
                data.extend(w.bytes());
            } else {
                data.extend(u16le(w.encode_utf16().count() as u16));
                data.extend(w.encode_utf16().flat_map(u16le));
            }
            data.push(0);
        }
        let mut out = Vec::new();
        out.extend(u16le(STRING_POOL));
        out.extend(u16le(POOL_HEAD as u16));
        out.extend(u32le((POOL_HEAD + offsets.len() + data.len()) as u32));
        out.extend(u32le(list.len() as u32));
        out.extend(u32le(0));
        out.extend(u32le(if utf8 { 0x100 } else { 0 }));
        out.extend(u32le((POOL_HEAD + offsets.len()) as u32));
        out.extend(u32le(0));
        out.extend(offsets);
        out.extend(data);
        out
    }

    /// XML 里的一个元素，带着这些属性；名字都是 `strings` 里有的词
    fn element(strings: &[&str], name: &str, attrs: &[(&str, u8, u32)]) -> Vec<u8> {
        let id = |w: &str| strings.iter().position(|s| *s == w).unwrap() as u32;
        let mut out = Vec::new();
        out.extend(u16le(START_ELEMENT));
        out.extend(u16le(16));
        out.extend(u32le((36 + attrs.len() * 20) as u32));
        // 头部的其余部分：行号、注释
        out.extend(u32le(0));
        out.extend(u32le(0));
        // 命名空间、元素名、属性从哪里开始、每个属性多大、有几个属性、三个用不到的序号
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
    }

    /// 整份 XML：头 8 字节，后面是字符串池和各个元素
    fn document(strings: &[&str], parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(u16le(XML));
        out.extend(u16le(8));
        out.extend(u32le(0));
        out.extend(pool(false, strings));
        for part in parts {
            out.extend(part);
        }
        let size = out.len() as u32;
        out[4..8].copy_from_slice(&u32le(size));
        out
    }

    /// 一个包的资源表，里面有一种资源类型，两项：第 0 项是一段文字，第 1 项没有。
    /// `shared`：取值用的字符串放在表开头的字符串池里；否则放在资源类型块自己的末尾
    fn table(shared: bool) -> Vec<u8> {
        // 资源类型块：头 20 字节 + 64 字节的配置 + 两项的偏移 + 第 0 项的取值，最后可以跟一个字符串池
        let mut ty = Vec::new();
        ty.extend(u16le(TABLE_TYPE));
        ty.extend(u16le(84));
        ty.extend(u32le(0));
        ty.extend([0x11, 0]);
        ty.extend([0; 2]);
        ty.extend(u32le(2));
        ty.extend(u32le(92));
        ty.extend([0; 64]);
        ty.extend(u32le(0));
        ty.extend(u32le(!0));
        // 第 0 项：8 字节的头（大小、标志、资源名）和 8 字节的值（大小、保留、类型、数据）
        ty.extend(u16le(8));
        ty.extend(u16le(0));
        ty.extend(u32le(0));
        ty.extend(u16le(8));
        ty.push(0);
        ty.push(VALUE_STRING);
        ty.extend(u32le(u32::from(shared)));
        if !shared {
            ty.extend(pool(false, &["计算器"]));
        }
        let size = ty.len() as u32;
        ty[4..8].copy_from_slice(&u32le(size));

        // 包：头 288 字节，后面是类型名、资源名两个字符串池，再是资源类型块
        let type_names = pool(false, &["string"]);
        let key_names = pool(false, &["app_name"]);
        let mut package = vec![0; 288];
        package[0..2].copy_from_slice(&u16le(TABLE_PACKAGE));
        package[2..4].copy_from_slice(&u16le(288));
        package[8..12].copy_from_slice(&u32le(0x7f));
        package[268..272].copy_from_slice(&u32le(288));
        package[276..280].copy_from_slice(&u32le((288 + type_names.len()) as u32));
        package.extend(type_names);
        package.extend(key_names);
        package.extend(ty);
        let size = package.len() as u32;
        package[4..8].copy_from_slice(&u32le(size));

        let mut out = vec![0; 12];
        out[0..2].copy_from_slice(&u16le(0x0002));
        out[2..4].copy_from_slice(&u16le(12));
        out[8..12].copy_from_slice(&u32le(1));
        if shared {
            out.extend(pool(true, &["别的", "Calculator"]));
        }
        out.extend(package);
        let size = out.len() as u32;
        out[4..8].copy_from_slice(&u32le(size));
        out
    }

    #[test]
    fn reads_both_string_encodings() {
        let list = ["下载", "Calculator", "a\u{7f}\u{80}"];
        assert_eq!(string_pool(&pool(false, &list), POOL_HEAD).unwrap(), words(&list));
        assert_eq!(string_pool(&pool(true, &list), POOL_HEAD).unwrap(), words(&list));
        // 数据不完整时读不出来，不会 panic
        assert!(string_pool(&pool(false, &list)[..26], POOL_HEAD).is_none());
        assert!(string_at(&[0x05], 0, false).is_none());
    }

    #[test]
    fn stops_at_a_broken_chunk() {
        let mut all = pool(false, &["下载"]);
        all.extend(u32le(0x7fff_ffff));
        assert_eq!(chunks(&all).count(), 1);
        assert!(chunks(&[0, 1]).next().is_none());
    }

    #[test]
    fn reads_the_manifest() {
        let strings = ["manifest", "package", "versionName", "application", "label", "org.example.app", "1.2.3", "示例应用"];
        let package = ("package", VALUE_STRING, 5);
        let version = ("versionName", VALUE_STRING, 6);
        let app = |label: (&str, u8, u32)| element(&strings, "application", &[label]);
        // 名称直接写成文字
        let parts = [element(&strings, "manifest", &[package, version]), app(("label", VALUE_STRING, 7))];
        let info = parse(&document(&strings, &parts), None).unwrap();
        assert_eq!((info.package.as_str(), info.version.as_str(), info.labels.as_slice()), ("org.example.app", "1.2.3", ["示例应用".to_string()].as_slice()));
        // 名称是资源引用：到资源表里查，两种存放位置都能查到
        let label = ("label", VALUE_REFERENCE, 0x7f11_0000);
        let parts = [element(&strings, "manifest", &[package]), app(label)];
        assert!(parse(&document(&strings, &parts), None).is_none(), "没有资源表时读不出名称");
        assert_eq!(parse(&document(&strings, &parts), Some(&table(false))).unwrap().labels, words(&["计算器"]));
        assert_eq!(parse(&document(&strings, &parts), Some(&table(true))).unwrap().labels, words(&["Calculator"]));
        // 没有应用名称、引用的资源不存在、文件根本不是清单
        let parts = [element(&strings, "manifest", &[package]), element(&strings, "application", &[])];
        assert!(parse(&document(&strings, &parts), Some(&table(true))).is_none());
        let parts = [element(&strings, "manifest", &[package]), app(("label", VALUE_REFERENCE, 0x7f11_0001))];
        assert!(parse(&document(&strings, &parts), Some(&table(true))).is_none());
        assert!(parse(b"not a manifest", None).is_none());
    }

    /// 用一个真实的 APK 验证：`DROIDBRIDGE_TEST_APK=<APK 路径> cargo test --lib harmony::apk -- --ignored`
    #[test]
    #[ignore]
    fn reads_a_real_apk() {
        let Ok(path) = std::env::var("DROIDBRIDGE_TEST_APK") else { return };
        let info = read(Path::new(&path)).unwrap();
        assert!(!info.package.is_empty() && !info.labels.is_empty(), "{info:?}");
        println!("{info:?}");
    }
}
