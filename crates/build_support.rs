// Shared build-time metadata and Windows resource embedding for Limina binaries.
// Included by each binary crate's build.rs so version metadata, resource
// scripts, and the generated application manifest cannot drift between the
// five binaries.

fn build_git_metadata(workspace: &std::path::Path) -> (String, String) {
    let build = std::env::var("LIMINA_BUILD_NUMBER")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if !workspace.join(".git").exists() {
                return "unknown".to_owned();
            }
            std::process::Command::new("git")
                .current_dir(workspace)
                .args(["rev-list", "--count", "HEAD"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".to_owned())
        });
    let sha = std::env::var("LIMINA_GIT_SHA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if !workspace.join(".git").exists() {
                return "unknown".to_owned();
            }
            std::process::Command::new("git")
                .current_dir(workspace)
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".to_owned())
        });
    (build, sha)
}

fn emit_build_info() {
    let workspace = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crate lives under <workspace>/crates")
        .to_path_buf();
    let package_version = std::env::var("CARGO_PKG_VERSION").expect("package version");
    let (build_number, git_sha) = build_git_metadata(&workspace);
    let display = format!("v{package_version} (build {build_number} · {git_sha})");
    println!("cargo:rustc-env=LIMINA_BUILD_NUMBER={build_number}");
    println!("cargo:rustc-env=LIMINA_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=LIMINA_VERSION_DISPLAY={display}");
    println!("cargo:rerun-if-env-changed=LIMINA_BUILD_NUMBER");
    println!("cargo:rerun-if-env-changed=LIMINA_GIT_SHA");
    println!("cargo:rerun-if-changed={}", workspace.join("Cargo.toml").display());
    println!(
        "cargo:rerun-if-changed={}",
        std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
            .join("build.rs")
            .display()
    );
    let shared = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
        .join("../build_support.rs");
    println!("cargo:rerun-if-changed={}", shared.display());
    for path in [
        workspace.join(".git/HEAD"),
        workspace.join(".git/logs/HEAD"),
        workspace.join(".git/packed-refs"),
        workspace.join(".git/index"),
    ] {
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn numeric_version(version: &str) -> (u32, u32, u32, u32) {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        0,
    )
}

fn manifest_version(version: &str) -> String {
    let (major, minor, patch, _) = numeric_version(version);
    format!("{major}.{minor}.{patch}.0")
}

/// Embed the shared Windows manifest, icon, and VERSIONINFO resources.
///
/// The manifest is generated into OUT_DIR from the template so changing
/// `Cargo.toml` cannot leave a stale hardcoded assembly version embedded.
fn embed_windows_resources(description_en: &str, description_zh: &str, internal: &str) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let crate_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let workspace = crate_dir
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crate lives under <workspace>/crates");
    let icon = workspace.join("assets/limina.ico");
    let manifest_template = workspace.join("packaging/windows/app.manifest");
    let version = std::env::var("CARGO_PKG_VERSION").expect("package version");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", manifest_template.display());
    println!("cargo:rerun-if-changed={}", workspace.join("Cargo.toml").display());

    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("out dir"));
    let template = std::fs::read_to_string(&manifest_template).expect("read app.manifest template");
    let manifest = template.replace("__VERSION__", &manifest_version(&version));
    assert!(
        !manifest.contains("__VERSION__"),
        "app.manifest template contains an unresolved version placeholder"
    );
    let manifest_path = out_dir.join("app.manifest");
    std::fs::write(&manifest_path, manifest).expect("write generated app.manifest");
    let rc = out_dir.join("limina.rc");
    std::fs::write(
        &rc,
        resource_script(
            &icon,
            &manifest_path,
            &version,
            description_en,
            description_zh,
            internal,
        ),
    )
    .expect("write resource script");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows resources");
}

fn resource_script(
    icon: &std::path::Path,
    manifest: &std::path::Path,
    version: &str,
    description_en: &str,
    description_zh: &str,
    internal: &str,
) -> String {
    use std::fmt::Write as _;
    fn write_strings(
        rc: &mut String,
        language: &str,
        description: &str,
        version: &str,
        internal: &str,
    ) {
        let _ = writeln!(rc, "    BLOCK \"{language}\"");
        rc.push_str("    BEGIN\n");
        rc.push_str("      VALUE \"CompanyName\", \"Limina\"\n");
        let _ = writeln!(rc, "      VALUE \"FileDescription\", \"{description}\"");
        let _ = writeln!(rc, "      VALUE \"FileVersion\", \"{version}\"");
        let _ = writeln!(rc, "      VALUE \"InternalName\", \"{internal}\"");
        rc.push_str("      VALUE \"LegalCopyright\", \"Copyright (c) 2026 Limina contributors; MIT OR Apache-2.0\"\n");
        let _ = writeln!(rc, "      VALUE \"OriginalFilename\", \"{internal}.exe\"");
        rc.push_str("      VALUE \"ProductName\", \"Limina\"\n");
        let _ = writeln!(rc, "      VALUE \"ProductVersion\", \"{version}\"");
        rc.push_str("    END\n");
    }

    let (major, minor, patch, build) = numeric_version(version);
    let numeric = format!("{major},{minor},{patch},{build}");
    let escape = |path: &std::path::Path| path.display().to_string().replace('\\', "\\\\");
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
    rc.push_str("BEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n");
    write_strings(
        &mut rc,
        "040904b0",
        description_en,
        version,
        internal,
    );
    write_strings(
        &mut rc,
        "080404b0",
        description_zh,
        version,
        internal,
    );
    rc.push_str("  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x0409, 1200, 0x0804, 1200\n  END\nEND\n");
    rc
}
