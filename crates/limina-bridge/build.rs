include!("../build_support.rs");

fn main() {
    emit_build_info();
    embed_windows_resources(
        "Limina Desktop Edge Bridge",
        "Limina 桌面边缘桥接",
        "limina-bridge",
    );
}
