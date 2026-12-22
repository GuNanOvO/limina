#![expect(
    clippy::panic,
    reason = "build script aborts compilation on invalid locale or icon assets"
)]

include!("../build_support.rs");

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    emit_build_info();
    embed_windows_resources("Limina Desktop", "Limina 桌面应用", "limina-agent");
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    write_tray_icon_data(&manifest, &out_dir);
    let en_path = manifest.join("locales/en.toml");
    let zh_path = manifest.join("locales/zh-CN.toml");
    println!("cargo:rerun-if-changed={}", en_path.display());
    println!("cargo:rerun-if-changed={}", zh_path.display());

    let en = parse_locale(&en_path);
    let zh = parse_locale(&zh_path);
    if let Err(errors) = compare_locales(&en, &zh) {
        panic!("locale catalogs disagree:\n{}", errors.join("\n"));
    }

    let mut variants = BTreeMap::new();
    for key in en.keys() {
        let variant = variant_name(key);
        if let Some(previous) = variants.insert(variant.clone(), key.clone()) {
            panic!("locale keys `{previous}` and `{key}` both map to variant `{variant}`");
        }
    }

    let generated = generate(&en, &zh, &variants);
    fs::write(out_dir.join("i18n_generated.rs"), generated).expect("write generated locales");
}

/// Extract the 32px tray and 64px window bitmaps from the committed ICO so
/// runtime tray variants are generated from the same pixels as the embedded
/// Windows icon resource. The committed ICO stores smaller sizes as 32-bit
/// DIB entries; the 256px entry is PNG and is not needed for runtime bitmaps.
fn write_tray_icon_data(manifest: &Path, out_dir: &Path) {
    let workspace = manifest
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <workspace>/crates");
    let path = workspace.join("assets/limina.ico");
    println!("cargo:rerun-if-changed={}", path.display());
    let bytes = fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    for (name, size) in [
        ("tray_icon_32.rgba", 32usize),
        ("window_icon_64.rgba", 64usize),
    ] {
        let rgba = extract_ico_bmp(&bytes, size);
        fs::write(out_dir.join(name), rgba).expect("write extracted icon bitmap");
    }
}

fn extract_ico_bmp(bytes: &[u8], expected_size: usize) -> Vec<u8> {
    assert!(bytes.len() >= 6, "limina.ico is truncated");
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]);
    assert_eq!((reserved, kind), (0, 1), "limina.ico header is invalid");
    for index in 0..usize::from(count) {
        let entry = 6 + index * 16;
        assert!(
            entry + 16 <= bytes.len(),
            "limina.ico directory is truncated"
        );
        let width = if bytes[entry] == 0 {
            256
        } else {
            usize::from(bytes[entry])
        };
        let height = if bytes[entry + 1] == 0 {
            256
        } else {
            usize::from(bytes[entry + 1])
        };
        if width != expected_size || height != expected_size {
            continue;
        }
        let size = u32::from_le_bytes(
            bytes[entry + 8..entry + 12]
                .try_into()
                .expect("4-byte ICO entry size"),
        ) as usize;
        let offset = u32::from_le_bytes(
            bytes[entry + 12..entry + 16]
                .try_into()
                .expect("4-byte ICO entry offset"),
        ) as usize;
        let end = offset
            .checked_add(size)
            .expect("icon entry offset overflow");
        assert!(end <= bytes.len(), "limina.ico image entry is truncated");
        let data = &bytes[offset..end];
        assert!(
            !data.starts_with(b"\x89PNG\r\n\x1a\n"),
            "limina.ico {expected_size}px entry must be a 32-bit DIB for build extraction"
        );
        assert!(data.len() >= 40, "limina.ico DIB header is truncated");
        let header_size =
            u32::from_le_bytes(data[0..4].try_into().expect("DIB header size")) as usize;
        let width = i32::from_le_bytes(data[4..8].try_into().expect("DIB width"));
        let height_and_mask = i32::from_le_bytes(data[8..12].try_into().expect("DIB height"));
        let bit_count = u16::from_le_bytes(data[14..16].try_into().expect("DIB bit count"));
        let compression = u32::from_le_bytes(data[16..20].try_into().expect("DIB compression"));
        let size = expected_size as i32;
        assert_eq!(
            (width, height_and_mask),
            (size, size * 2),
            "unexpected ICO DIB dimensions"
        );
        assert_eq!(
            (bit_count, compression),
            (32, 0),
            "ICO DIB must be 32-bit BI_RGB"
        );
        let pixels_offset = header_size;
        let row_bytes = expected_size * 4;
        assert!(
            pixels_offset + row_bytes * expected_size <= data.len(),
            "ICO DIB pixels are truncated"
        );
        let mut rgba = Vec::with_capacity(row_bytes * expected_size);
        for y in 0..expected_size {
            let source_y = expected_size - 1 - y;
            let row = pixels_offset + source_y * row_bytes;
            for x in 0..expected_size {
                let pixel = row + x * 4;
                rgba.extend_from_slice(&[
                    data[pixel + 2],
                    data[pixel + 1],
                    data[pixel],
                    data[pixel + 3],
                ]);
            }
        }
        return rgba;
    }
    panic!("limina.ico has no {expected_size}px bitmap entry");
}

fn parse_locale(path: &Path) -> BTreeMap<String, String> {
    let text =
        fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let value: toml::Value = text
        .parse()
        .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()));
    let mut flat = BTreeMap::new();
    flatten("", &value, &mut flat);
    flat
}

fn flatten(prefix: &str, value: &toml::Value, out: &mut BTreeMap<String, String>) {
    match value {
        toml::Value::Table(table) => {
            for (name, child) in table {
                let key = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                flatten(&key, child, out);
            }
        }
        toml::Value::String(text) => {
            out.insert(prefix.to_owned(), text.clone());
        }
        _ => panic!("locale key `{prefix}` must be a string"),
    }
}

fn placeholders(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        names.insert(after[..close].to_owned());
        rest = &after[close + 1..];
    }
    names
}

fn compare_locales(
    en: &BTreeMap<String, String>,
    zh: &BTreeMap<String, String>,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for key in en.keys() {
        if !zh.contains_key(key) {
            errors.push(format!("missing in zh-CN: {key}"));
        }
    }
    for key in zh.keys() {
        if !en.contains_key(key) {
            errors.push(format!("extra in zh-CN: {key}"));
        }
    }
    for (key, en_text) in en {
        let Some(zh_text) = zh.get(key) else {
            continue;
        };
        let en_placeholders = placeholders(en_text);
        let zh_placeholders = placeholders(zh_text);
        if en_placeholders != zh_placeholders {
            errors.push(format!(
                "placeholder mismatch for {key}: en={en_placeholders:?} zh-CN={zh_placeholders:?}"
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn variant_name(key: &str) -> String {
    let mut variant = String::new();
    for segment in key.split('.').flat_map(|segment| segment.split('_')) {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            variant.extend(first.to_uppercase());
            variant.push_str(chars.as_str());
        }
    }
    variant
}

fn generate(
    en: &BTreeMap<String, String>,
    zh: &BTreeMap<String, String>,
    variants: &BTreeMap<String, String>,
) -> String {
    let mut out = String::new();
    out.push_str("// @generated by build.rs from locales/en.toml and locales/zh-CN.toml.\n");
    out.push_str("// Do not edit by hand.\n\n");
    out.push_str("use super::Lang;\n\n");
    out.push_str("#[allow(dead_code)]\n");
    out.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\n");
    out.push_str("pub enum Key {\n");
    for variant in variants.keys() {
        let _ = writeln!(out, "    {variant},");
    }
    out.push_str("}\n\n");
    out.push_str("#[cfg(test)]\n");
    out.push_str("impl Key {\n");
    out.push_str("    pub const ALL: &'static [Key] = &[\n");
    for variant in variants.keys() {
        let _ = writeln!(out, "        Key::{variant},");
    }
    out.push_str("    ];\n");
    out.push_str("}\n\n");
    out.push_str("pub fn text(lang: Lang, key: Key) -> &'static str {\n");
    out.push_str("    match key {\n");
    for (variant, key) in variants {
        let _ = writeln!(out, "        Key::{variant} => match lang {{");
        let _ = writeln!(out, "            Lang::En => {:?},", en[key]);
        let _ = writeln!(out, "            Lang::Zh => {:?},", zh[key]);
        out.push_str("        },\n");
    }
    out.push_str("    }\n");
    out.push_str("}\n\n");
    out.push_str(
        "pub fn format(lang: Lang, key: Key, args: &[(&str, &str)]) -> String {\n\
         \x20   super::replace_named(text(lang, key), args)\n\
         }\n",
    );
    out
}
