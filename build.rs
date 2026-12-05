fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_embedded_syncthing)");
    println!("cargo::rustc-check-cfg=cfg(has_embedded_mpv)");
    println!("cargo:rerun-if-changed=resources/bin/syncthing.gz");
    println!("cargo:rerun-if-changed=resources/bin/mpv.gz");
    if std::path::Path::new("resources/bin/syncthing.gz").is_file() {
        println!("cargo:rustc-cfg=has_embedded_syncthing");
    }
    if std::path::Path::new("resources/bin/mpv.gz").is_file() {
        println!("cargo:rustc-cfg=has_embedded_mpv");
    }
    tauri_build::build()
}
