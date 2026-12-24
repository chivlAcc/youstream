// Embed fpgstream when scripts/fetch-fpgstream.sh has placed it in src/.
fn main() {
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let file = if windows { "src/ffmpeg.exe" } else { "src/ffmpeg_bin" };
    println!("cargo:rerun-if-changed={file}");
    println!("cargo:rustc-check-cfg=cfg(embed_ffmpeg)");
    if std::path::Path::new(file).is_file() {
        println!("cargo:rustc-cfg=embed_ffmpeg");
    }
}
