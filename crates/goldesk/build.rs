fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=goldesk.rc");
        println!("cargo:rerun-if-changed=assets/goldesk.ico");
        embed_resource::compile("goldesk.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("无法嵌入 Goldesk 应用图标");
    }
}
