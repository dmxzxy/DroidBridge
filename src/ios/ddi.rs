//! Pinned DDI payloads. Only these names are written, never archive paths.
use super::{Result, err};
use idevice::cryptexd::Cryptex1Assets;
use ring::digest::{SHA256, digest};
use std::{
    fs,
    io::{Cursor, Read},
    path::Path,
    time::Duration,
};

pub const BUILD: &str = "27B52";
pub const CRYPTEX_VERSION: &str = "27.2.52.0";
const ROOT: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/a9ae4c1c47105d195d860badf04c0e2a835b99d8/PersonalizedImages";
type FileSpec = (&'static str, usize, &'static str);
const PERSONALIZED: &[FileSpec] = &[
    (
        "BuildManifest.plist",
        800656,
        "3C4EEE2BE4A0A853044DC32DBBD62699302B1DFD317AAF4F1CF36368B7639BB0",
    ),
    (
        "Image.dmg",
        17084416,
        "0DE55B0CCDE9D5790C9C9F4E1A413225443FCE7EA75ACB503ACA11E7D8156646",
    ),
    (
        "Image.dmg.trustcache",
        1851,
        "F0FB56DA2829F69B8AAE113584349635738E68D77C82A726ED72040890F16BF4",
    ),
];
const CRYPTEX: &[FileSpec] = &[
    (
        "BuildManifest.plist",
        804097,
        "537391EB2F37E604FC693F422C1568AF97220067853E663391BA3E8258569D6E",
    ),
    (
        "Image.dmg",
        17239040,
        "500D4139F7963650E6C796D950267ED38909E7D183AD26BBA073257529BFE173",
    ),
    (
        "Image.dmg.trustcache",
        1851,
        "2719AA3F1C99245432512116FB8A56D55EC224C706E545772D4C17C1233AC475",
    ),
    (
        "Image.dmg.cryptex_info",
        428,
        "0180EE20CE5DAA7978FE38F24C742361726789EA6AF82C3C1D2AFC480734A531",
    ),
    (
        "Image.dmg.root_hash",
        229,
        "5F3281961396BE5FE008E11641FFC25C7DB24C11D3789FF0C4FF0FA6D47B94CA",
    ),
];

pub enum Bundle {
    Dmg {
        manifest: Vec<u8>,
        image: Vec<u8>,
        trust: Vec<u8>,
    },
    Cryptex(Cryptex1Assets),
}

fn verified(reader: impl Read, (name, size, expected): FileSpec) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(size);
    reader
        .take(size as u64 + 1)
        .read_to_end(&mut data)
        .map_err(err)?;
    let hash: String = digest(&SHA256, &data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    if data.len() != size || hash != expected {
        return Err(format!("DDI {BUILD} SHA-256 mismatch: {name}"));
    }
    Ok(data)
}

fn unpack(body: &[u8], specs: &[FileSpec]) -> Result<Vec<Vec<u8>>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(body)).map_err(err)?;
    if zip.len() > 128 {
        return Err("Too many DDI zip entries".into());
    }
    let mut result: Vec<_> = specs.iter().map(|_| None).collect();
    for i in 0..zip.len() {
        let f = zip.by_index(i).map_err(err)?;
        let path = f
            .enclosed_name()
            .filter(|_| !f.is_symlink())
            .ok_or("Invalid DDI zip path")?;
        if f.is_dir() {
            continue;
        }
        if let Some(index) = specs
            .iter()
            .position(|s| path.file_name().is_some_and(|n| n == s.0))
        {
            if result[index].is_some() {
                return Err("Duplicate DDI payload".into());
            }
            result[index] = Some(verified(f, specs[index])?);
        }
    }
    result
        .into_iter()
        .enumerate()
        .map(|(i, v)| v.ok_or_else(|| format!("Missing DDI file: {}", specs[i].0)))
        .collect()
}

pub fn prepare(data: &Path, cryptex: bool, body: &[u8]) -> Result<Bundle> {
    let (folder, specs) = if cryptex {
        ("Xcode_iOS_DDI_Cryptex", CRYPTEX)
    } else {
        ("Xcode_iOS_DDI_Personalized", PERSONALIZED)
    };
    let dir = data.join("ios-ddi").join(BUILD).join(folder);
    let mut files = if !body.is_empty() {
        unpack(body, specs)?
    } else {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(90)))
            .max_redirects(0)
            .build()
            .into();
        let mut files = Vec::new();
        for &spec in specs {
            let name = spec.0;
            let file = match fs::File::open(dir.join(name)) {
                Ok(f) => verified(f, spec)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let mut resp = agent
                        .get(format!("{ROOT}/{folder}/{name}"))
                        .call()
                        .map_err(|e| format!("DDI download {name}: {e}"))?;
                    verified(resp.body_mut().as_reader(), spec)?
                }
                Err(e) => return Err(err(e)),
            };
            files.push(file);
        }
        files
    };
    fs::create_dir_all(&dir).map_err(err)?;
    for (&spec, bytes) in specs.iter().zip(&files) {
        let path = dir.join(spec.0);
        if body.is_empty() && path.exists() {
            continue;
        }
        let temp = dir.join(uuid::Uuid::new_v4().to_string());
        if let Err(e) = fs::write(&temp, bytes).and_then(|_| fs::rename(&temp, &path)) {
            let _ = fs::remove_file(temp);
            return Err(err(e));
        }
    }
    let mut parts = files.drain(..);
    let manifest = parts.next().unwrap();
    let image = parts.next().unwrap();
    let trust = parts.next().unwrap();
    if cryptex {
        let dict = plist::from_bytes(&manifest).map_err(err)?;
        let identity = idevice::tss::select_cryptex_build_identity(&dict)
            .map_err(err)?
            .clone();
        Ok(Bundle::Cryptex(Cryptex1Assets::from_parts(
            image,
            trust,
            parts.next().unwrap(),
            parts.next().unwrap(),
            identity,
        )))
    } else {
        Ok(Bundle::Dmg {
            manifest,
            image,
            trust,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zip_paths_and_content_are_checked() {
        use std::io::Write;
        let pin = (
            "Image.dmg",
            3,
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
        );
        let archive = |names: &[&str]| {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for name in names {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"abc").unwrap();
            }
            zip.finish().unwrap().into_inner()
        };
        assert!(unpack(&archive(&["ddi/Image.dmg"]), &[pin]).is_ok());
        for names in [
            vec!["../Image.dmg"],
            vec!["Image.dmg", "ddi/Image.dmg"],
            vec!["unrelated"],
        ] {
            assert!(unpack(&archive(&names), &[pin]).is_err());
        }
    }
    #[test]
    #[ignore = "requires both pinned DDI bundles in DROIDBRIDGE_TEST_DDI/ios-ddi/27B52"]
    fn real_ddi_payloads() {
        let dir = std::path::PathBuf::from(std::env::var_os("DROIDBRIDGE_TEST_DDI").unwrap());
        let Bundle::Dmg { manifest, .. } = prepare(&dir, false, &[]).unwrap() else {
            panic!()
        };
        let dict: plist::Dictionary = plist::from_bytes(&manifest).unwrap();
        assert_eq!(dict["ProductBuildVersion"].as_string(), Some(BUILD));
        let Bundle::Cryptex(c) = prepare(&dir, true, &[]).unwrap() else {
            panic!()
        };
        c.cryptex1_properties().unwrap();
        let dict: plist::Dictionary = plist::from_bytes(&c.info).unwrap();
        assert_eq!(dict["CFBundleVersion"].as_string(), Some(CRYPTEX_VERSION));
    }
    #[test]
    fn pin_checks_bytes_and_length() {
        let pin = (
            "Image.dmg",
            3,
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
        );
        assert!(verified(&b"abc"[..], pin).is_ok());
        for data in [&b"ab"[..], b"abd", b"abcd"] {
            assert!(verified(data, pin).is_err());
        }
        assert!(unpack(b"not a zip", PERSONALIZED).is_err());
    }
}
