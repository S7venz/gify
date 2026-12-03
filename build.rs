include!("src/icon_art.rs");

fn main() {
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    println!("cargo:rerun-if-changed=build.rs");

    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());

    // Multi-resolution .ico for the Windows executable.
    let ico_path = out.join("gify.ico");
    {
        let file = std::fs::File::create(&ico_path).expect("create ico");
        let frames: Vec<image::codecs::ico::IcoFrame> = [16u32, 24, 32, 48, 64, 128, 256]
            .iter()
            .map(|&s| {
                image::codecs::ico::IcoFrame::as_png(
                    &render_icon(s, IconStyle::App),
                    s,
                    s,
                    image::ExtendedColorType::Rgba8,
                )
                .expect("ico frame")
            })
            .collect();
        image::codecs::ico::IcoEncoder::new(file)
            .encode_images(&frames)
            .expect("encode ico");
    }

    // 1024px PNG, used by the macOS packaging script to build the .icns.
    let png = render_icon(1024, IconStyle::App);
    image::save_buffer(out.join("gify-1024.png"), &png, 1024, 1024, image::ExtendedColorType::Rgba8)
        .expect("save png");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        #[cfg(windows)]
        {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(ico_path.to_str().unwrap());
            res.set("FileDescription", "gify");
            res.set("ProductName", "gify");
            res.compile().expect("windows resources");
        }
    }
}
