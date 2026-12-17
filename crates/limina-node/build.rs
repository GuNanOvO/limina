include!("../build_support.rs");

fn main() {
    emit_build_info();
    embed_windows_resources("Limina Service", "Limina 后台服务", "limina-node");
}
