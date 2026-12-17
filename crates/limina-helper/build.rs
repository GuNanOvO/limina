include!("../build_support.rs");

fn main() {
    emit_build_info();
    embed_windows_resources("Limina Input Helper", "Limina 输入引擎", "limina-helper");
}
