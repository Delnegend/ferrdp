// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Generates Rust FFI type and constant bindings for the H.264 encoding subset of `libva`.

use std::env;
use std::error::Error;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=wrapper.h");

    let mut builder = bindgen::Builder::default()
        .header("wrapper.h")
        // Only generate types and constants; functions are loaded dynamically via dlopen
        // so the binary runs cleanly even on systems without libva.so.2 installed.
        .ignore_functions()
        .allowlist_type("VA.*")
        .allowlist_type("_VA.*")
        .allowlist_var("VA_.*")
        .allowlist_var("H264_.*")
        .allowlist_var("HEVC_.*")
        .derive_default(true)
        .prepend_enum_name(false)
        .layout_tests(false);

    if let Ok(libva) = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("libva")
    {
        for path in libva.include_paths {
            builder = builder.clang_arg(format!("-I{}", path.display()));
        }
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let bindings = builder.generate()?;
    bindings.write_to_file(out_dir.join("va_bindings.rs"))?;
    Ok(())
}
