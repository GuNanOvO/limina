include!("../build_support.rs");

fn main() {
    emit_build_info();
    embed_windows_resources("Limina CLI", "Limina 命令行工具", "limina");
}
