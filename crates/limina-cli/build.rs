//! Embed the shared Windows manifest, icon, and VERSIONINFO resources.
//!
//! Resources are compiled only when the build target is Windows, so a native
//! Linux build never invokes `rc`/`windres`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    embed_windows_resources("Limina command line interface", "limina");
}

fn embed_windows_resources(description: &str, internal: &str) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let workspace = crate_dir
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under <workspace>/crates");
    let icon = workspace.join("assets/limina.ico");
    let manifest = workspace.join("packaging/windows/app.manifest");
    let version = env::var("CARGO_PKG_VERSION").expect("package version");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", manifest.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    let rc = out_dir.join("limina.rc");
    fs::write(
        &rc,
        resource_script(&icon, &manifest, &version, description, internal),
    )
    .expect("write resource script");
    // `embed-resource` resolves the target's resource compiler: MinGW
    // `windres` for `*-windows-gnu` (including Linux cross builds) and
    // `llvm-rc`/`rc.exe` for MSVC. Missing tooling is a build failure because
    // an executable without its manifest and version information ships broken.
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows resources");
}

fn resource_script(
    icon: &Path,
    manifest: &Path,
    version: &str,
    description: &str,
    internal: &str,
) -> String {
    let numeric_version = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts: Vec<&str> = numeric_version.split('.').take(4).collect();
    while parts.len() < 4 {
        parts.push("0");
    }
    let numeric = parts.join(",");
    let escape = |path: &Path| path.display().to_string().replace('\\', "\\\\");
    let mut rc = String::new();
    rc.push_str("#pragma code_page(65001)\n");
    let _ = writeln!(rc, "1 ICON \"{}\"", escape(icon));
    // RT_MANIFEST is resource type 24; id 1 is CREATEPROCESS_MANIFEST_RESOURCE_ID.
    let _ = writeln!(rc, "1 24 \"{}\"", escape(manifest));
    let _ = writeln!(rc, "1 VERSIONINFO");
    let _ = writeln!(rc, "FILEVERSION {numeric}");
    let _ = writeln!(rc, "PRODUCTVERSION {numeric}");
    rc.push_str("FILEFLAGSMASK 0x3fL\n");
    rc.push_str("FILEFLAGS 0x0L\n");
    rc.push_str("FILEOS 0x40004L\n");
    rc.push_str("FILETYPE 0x1L\n");
    rc.push_str("FILESUBTYPE 0x0L\n");
    rc.push_str("BEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n    BLOCK \"040904b0\"\n    BEGIN\n");
    let _ = writeln!(rc, "      VALUE \"CompanyName\", \"Limina\"");
    let _ = writeln!(rc, "      VALUE \"FileDescription\", \"{description}\"");
    let _ = writeln!(rc, "      VALUE \"FileVersion\", \"{version}\"");
    let _ = writeln!(rc, "      VALUE \"InternalName\", \"{internal}\"");
    rc.push_str("      VALUE \"LegalCopyright\", \"MIT OR Apache-2.0\"\n");
    let _ = writeln!(rc, "      VALUE \"OriginalFilename\", \"{internal}.exe\"");
    rc.push_str("      VALUE \"ProductName\", \"Limina\"\n");
    let _ = writeln!(rc, "      VALUE \"ProductVersion\", \"{version}\"");
    rc.push_str("    END\n  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x409, 1200\n  END\nEND\n");
    rc
}
