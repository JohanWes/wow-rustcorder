// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiles the Linux backend's C part against the system's PipeWire, EGL,
//! VAAPI and FFmpeg headers. Windows needs none of it.

fn main() {
    println!("cargo:rerun-if-changed=src/linux");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let mut build = cc::Build::new();
    // FFmpeg first: the Flatpak bundles its own next to an older one in the
    // SDK's /usr/include, which the other libraries put on the path.
    for library in [
        "libavcodec",
        "libavutil",
        "libpipewire-0.3",
        "libva",
        "libdrm",
        "egl",
        "glesv2",
        "wayland-client",
        "libpulse",
    ] {
        let found = pkg_config::probe_library(library).unwrap_or_else(|error| panic!("{error}"));
        build.includes(found.include_paths);
    }
    build
        .files(["capture", "video", "pulse", "aac"].map(|name| format!("src/linux/{name}.c")))
        .flag("-std=gnu11")
        .warnings(true)
        .compile("wrc");
}
