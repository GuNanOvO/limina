include!("../build_support.rs");

fn main() {
    emit_build_info();
    embed_windows_resources("Limina session helper", "limina-helper");
}
