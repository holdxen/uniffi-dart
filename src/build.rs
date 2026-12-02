use std::env;

use anyhow::{Context, Result};
use camino::Utf8Path;

pub fn generate_scaffolding(udl_file: &Utf8Path) -> Result<()> {
    uniffi_build::generate_scaffolding(udl_file)?;
    let out_dir = env::var("OUT_DIR").context("$OUT_DIR missing?!")?;
    // uniffi-bindgen 0.33 removed `generate_external_bindings`; the loader
    // accepts a UDL source directly and resolves its config via cargo metadata.
    crate::gen::generate_from_source(udl_file, None, None, Utf8Path::new(&out_dir), true)
}
