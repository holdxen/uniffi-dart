use std::collections::{HashMap, HashSet};
use std::process::Command;

use anyhow::{bail, Context, Result};
use camino::Utf8Path;
use genco::fmt;
use genco::prelude::*;
use serde::{Deserialize, Serialize};
use toml;
use uniffi_bindgen::{
    BindgenLoader, BindgenPaths, CargoMetadataOptions, Component, ComponentInterface, GlobalConfig,
};

// use uniffi_bindgen::MergeWith;
use self::render::Renderer;
use self::types::TypeHelpersRenderer;
use crate::gen::oracle::DartCodeOracle;

mod callback_interface;
mod code_type;
mod compounds;
mod custom;
mod defaults;
mod dispatch;
mod enums;
mod functions;
mod objects;
mod oracle;
mod primitives;
mod records;
mod render;
pub mod stream;
mod types;

pub use code_type::CodeType;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    package_name: Option<String>,
    cdylib_name: Option<String>,
    #[serde(default)]
    external_packages: HashMap<String, String>,
    asset_id: Option<String>,
    #[serde(default)]
    callback_dispatch: bool,
}

impl From<&ComponentInterface> for Config {
    fn from(ci: &ComponentInterface) -> Self {
        Config {
            package_name: Some(ci.namespace().to_owned()),
            cdylib_name: Some(ci.namespace().to_owned()),
            external_packages: HashMap::new(),
            asset_id: None,
            callback_dispatch: false,
        }
    }
}

impl Config {
    pub fn package_name(&self) -> String {
        if let Some(package_name) = &self.package_name {
            package_name.clone()
        } else {
            "uniffi".into()
        }
    }

    pub fn cdylib_name(&self) -> String {
        if let Some(cdylib_name) = &self.cdylib_name {
            cdylib_name.clone()
        } else {
            "uniffi".into()
        }
    }

    pub fn asset_id(&self) -> String {
        if let Some(asset_id) = &self.asset_id {
            asset_id.clone()
        } else {
            // Default: uniffi:{cdylib_name}
            // Dart's Native Assets system automatically prefixes this with package:{dart_package_name}/
            // so the full ID becomes package:{dart_package_name}/uniffi:{cdylib_name}
            format!("uniffi:{}", self.cdylib_name())
        }
    }
}

/// The `RustBuffer` alloc/free/reserve helpers, which `RustBuffer`'s own methods
/// call. They live alongside `RustBuffer` in the shared runtime rather than being
/// repeated in every component file.
fn is_rustbuffer_fn(ci: &ComponentInterface, name: &str) -> bool {
    ci.iter_rust_buffer_ffi_function_definitions().any(|f| f.name() == name)
}

/// Emit the `@Native` extern declarations for `ci`'s FFI functions.
///
/// `include` partitions them: the shared runtime file takes the `rustbuffer_*`
/// helpers it calls from `RustBuffer`, and each component file takes the rest.
/// Declaring a symbol in both places would be a duplicate definition.
fn uniffi_function_definitions(
    ci: &ComponentInterface,
    asset_id: &str,
    include: impl Fn(&str) -> bool,
    callback_dispatch: bool,
) -> dart::Tokens {
    let mut definitions = quote!();
    let mut defined_functions = HashSet::new(); // Track defined function names

    for fun in ci.iter_ffi_function_definitions() {
        let fun_name = fun.name().to_owned();

        if !include(&fun_name) {
            continue;
        }

        // Check for duplicate function names
        if !defined_functions.insert(fun_name.clone()) {
            // Function name already exists, skip to prevent duplicate definition
            continue;
        }

        if callback_dispatch && dispatch::is_adapter(&fun) {
            definitions.append(dispatch::declaration(&fun, asset_id));
            continue;
        }

        // For @Native, we need both native types (for the annotation) and Dart types (for the external declaration)
        let native_return_type = match fun.return_type() {
            Some(return_type) => {
                quote! { $(DartCodeOracle::ffi_native_type_label(Some(return_type))) }
            }
            None => quote! { Void },
        };

        let dart_return_type = match fun.return_type() {
            Some(return_type) => {
                quote! { $(DartCodeOracle::ffi_dart_type_label(Some(return_type))) }
            }
            None => quote! { void },
        };

        let (native_args, dart_args) = {
            let mut native_arg_vec = vec![];
            let mut dart_arg_with_names_vec = vec![];

            for arg in fun.arguments() {
                let arg_name = arg.name();
                let native_type = DartCodeOracle::ffi_native_type_label(Some(&arg.type_()));
                let dart_type = DartCodeOracle::ffi_dart_type_label(Some(&arg.type_()));

                native_arg_vec.push(native_type);
                dart_arg_with_names_vec.push(quote!($dart_type $arg_name));
            }

            if fun.has_rust_call_status_arg() {
                native_arg_vec.push(quote!(Pointer<RustCallStatus>));
                dart_arg_with_names_vec.push(quote!(Pointer<RustCallStatus> uniffiStatus));
            }

            let native_args = quote!($(for (i, arg) in native_arg_vec.iter().enumerate() => $(if i > 0 => , )$[' ']$arg));
            let dart_args = quote!($(for (i, arg) in dart_arg_with_names_vec.iter().enumerate() => $(if i > 0 => , )$[' ']$arg));
            (native_args, dart_args)
        };

        // Generate @Native annotation with assetId
        // @Native uses the function name as symbol automatically
        // assetId references the _uniffiAssetId constant
        definitions.append(quote! {
            @Native<$(&native_return_type) Function($(&native_args))>(
              assetId: $asset_id
            )
            external $(&dart_return_type) $fun_name($(&dart_args));
            $['\n']
        });
    }

    definitions
}

pub struct DartWrapper<'a> {
    config: &'a Config,
    ci: &'a ComponentInterface,
    type_renderer: TypeHelpersRenderer<'a>,
}

impl<'a> DartWrapper<'a> {
    pub fn new(ci: &'a ComponentInterface, config: &'a Config) -> Self {
        let mut type_renderer = TypeHelpersRenderer::new(ci);
        type_renderer.callback_dispatch = config.callback_dispatch;
        DartWrapper { ci, config, type_renderer }
    }

    fn generate(&self) -> dart::Tokens {
        let package_name = &self.config.package_name();

        let (type_helper_code, functions_definitions) = &self.type_renderer.render();

        let asset_id_suffix = &self.config.asset_id(); // e.g., "uniffi:hello_world"

        quote! {
            // The runtime scaffolding moved to the shared module, so a component
            // file may not use every import it declares. Which ones go unused
            // depends on the interface, so the directive is simpler than tracking
            // usage per import.
            $("// ignore_for_file: unused_import")$['\n']

            $(type_helper_code) // Imports, Types and Type Helper

            // Generated by uniffi-dart – do NOT edit.
            // This asset ID is used by @Native annotations to locate the native library
            // via Native Assets. Dart automatically prefixes asset names with "package:{packageName}/",
            // so we construct the full ID here to match what the build hook registers.
            // The asset ID format is: package:{dart_package_name}/uniffi:{cdylib_name}
            const _uniffiAssetId = $(quoted(format!("package:{}/{}", package_name, asset_id_suffix)));

            $(if self.config.callback_dispatch => $(dispatch::dart_runtime(self.ci, self.config)))

            $(functions_definitions)

            // FFI function definitions using @Native
            $(uniffi_function_definitions(self.ci, "_uniffiAssetId", |name| !is_rustbuffer_fn(self.ci, name), self.config.callback_dispatch))

            // API version and checksum validation
            void _checkApiVersion() {
                final bindingsVersion = $(self.ci.uniffi_contract_version());
                final scaffoldingVersion = $(self.ci.ffi_uniffi_contract_version().name())();
                if (bindingsVersion != scaffoldingVersion) {
                  throw UniffiInternalError.panicked("UniFFI contract version mismatch: bindings version $bindingsVersion, scaffolding version $scaffoldingVersion");
                }
            }

            void _checkApiChecksums() {
                $(for (name, expected_checksum) in self.ci.iter_checksums() =>
                    if ($(name)() != $expected_checksum) {
                      throw UniffiInternalError.panicked("UniFFI API checksum mismatch");
                    }
                )
            }

            void ensureInitialized() {
                _checkApiVersion();
                _checkApiChecksums();
            }

            // Backwards-compatible entry point used by existing tests
            @Deprecated("Use ensureInitialized instead")
            void initialize() {
                ensureInitialized();
            }
        }
    }
}

/// Write the generated Dart files for a set of loaded components.
///
/// This was previously the `BindingGenerator::write_bindings` implementation;
/// uniffi-bindgen 0.33 removed that trait, so generation is now driven directly
/// by [`generate_dart_bindings_with_options`] via [`BindgenLoader`].
fn write_dart_bindings(
    components: &[Component<Config>],
    out_dir: &Utf8Path,
    try_format_code: bool,
) -> Result<()> {
    if components.iter().any(|c| c.config.callback_dispatch) {
        if components.len() != 1 {
            bail!("callback_dispatch currently supports a single component per generated package");
        }
        dispatch::validate(&components[0].ci)?;
        dispatch::write_native(&components[0].ci, &components[0].config, out_dir)?;
    }
    let write_dart = |filename: camino::Utf8PathBuf, tokens: dart::Tokens| -> Result<()> {
        let file = std::fs::File::create(filename)?;
        let mut w = fmt::IoWriter::new(file);

        let mut fmt = fmt::Config::from_lang::<Dart>();
        if try_format_code {
            fmt = fmt.with_indentation(fmt::Indentation::Space(2));
        }
        let config = dart::Config::default();

        tokens.format_file(&mut w.as_formatter(&fmt), &config)?;
        Ok(())
    };

    // A component whose namespace matches the runtime module would write its
    // own file over the shared runtime.
    if let Some(Component { ci, .. }) =
        components.iter().find(|c| c.ci.namespace() == types::RUNTIME_MODULE)
    {
        bail!(
            "namespace `{}` collides with the shared runtime module `{}.dart`; \
                 rename the namespace",
            ci.namespace(),
            types::RUNTIME_MODULE
        );
    }

    // The shared runtime goes out once for the whole generation, ahead of the
    // per-component files that import it. The first component supplies the
    // `rustbuffer_*` symbols and asset id for all of them: only library mode
    // generates more than one component, every component there links into one
    // cdylib, and UniFFI gives each the same cdylib name. If a configuration
    // ever breaks that assumption, the runtime would resolve its allocator
    // against the wrong library, so check rather than trust it.
    let full_asset_id =
        |config: &Config| format!("package:{}/{}", config.package_name(), config.asset_id());
    if let Some(Component { config: first, .. }) = components.first() {
        for Component { ci, config, .. } in components {
            if full_asset_id(config) != full_asset_id(first) {
                bail!(
                    "component `{}` has asset id `{}`, which differs from `{}`; \
                         the shared runtime module can only carry one asset id",
                    ci.namespace(),
                    full_asset_id(config),
                    full_asset_id(first)
                );
            }
        }
    }

    if let Some(Component { ci, config, .. }) = components.first() {
        let asset_id = full_asset_id(config);
        let runtime = quote! {
            $("// ignore_for_file: unused_import")$['\n']

            $(types::runtime_scaffolding(ci))

            const _uniffiAssetId = $(quoted(asset_id));

            $(uniffi_function_definitions(ci, "_uniffiAssetId", |name| is_rustbuffer_fn(ci, name), false))
        };
        write_dart(out_dir.join(format!("{}.dart", types::RUNTIME_MODULE)), runtime)?;
    }

    for Component { ci, config, .. } in components {
        write_dart(
            out_dir.join(format!("{}.dart", ci.namespace())),
            DartWrapper::new(ci, config).generate(),
        )?;
    }

    // Run the full Dart formatter on the output directory as a best-effort
    // step — but only when formatting was requested (`--no-format` / a false
    // `try_format` must suppress the external `dart format` too, not just the
    // in-tree genco formatting above). Non-fatal: failures only warn.
    if try_format_code {
        let mut format_command = Command::new("dart");
        format_command.current_dir(out_dir).arg("format").arg(".");
        match format_command.spawn().and_then(|mut c| c.wait()) {
            Ok(status) if status.success() => {}
            Ok(_) | Err(_) => {
                eprintln!(
                        "WARNING: dart format failed or is unavailable; proceeding without full formatting"
                    );
            }
        }
    }
    Ok(())
}

/// Parse a component's `[bindings.dart]` config from the resolved TOML tree.
///
/// This replaces the old `BindingGenerator::new_config` plus
/// `update_component_configs`: uniffi-bindgen 0.33 hands the full config tree to
/// a `load_components` closure, so the cdylib default is filled in here.
fn parse_dart_config(
    ci: &ComponentInterface,
    root_toml: toml::Value,
    cdylib: Option<String>,
) -> Result<Config> {
    let mut config: Config = match root_toml.get("bindings").and_then(|b| b.get("dart")) {
        Some(v) => v.clone().try_into()?,
        None => Default::default(),
    };
    config
        .cdylib_name
        .get_or_insert_with(|| cdylib.unwrap_or_else(|| format!("uniffi_{}", ci.namespace())));
    Ok(config)
}

/// Options controlling Dart binding generation.
///
/// `#[non_exhaustive]` so new knobs can be added without breaking callers:
/// construct via [`DartBindgenOptions::default`] and assign the fields you need.
/// (Outside this crate, `#[non_exhaustive]` disallows struct-literal and
/// `..Default::default()` construction, so external callers use a `let mut`
/// value: `let mut o = DartBindgenOptions::default(); o.try_format = false;`.)
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct DartBindgenOptions {
    /// In library mode, restrict generation to this crate. `None` generates for
    /// every UniFFI crate bundled in the library.
    pub crate_name: Option<String>,
    /// Run the Dart formatter on the generated output.
    pub try_format: bool,
}

impl Default for DartBindgenOptions {
    fn default() -> Self {
        // Matches the historical behavior: no crate filter, formatting on.
        Self { crate_name: None, try_format: true }
    }
}

/// Generate Dart bindings with default options.
///
/// Backward-compatible entry point, kept stable so downstream `uniffi-bindgen.rs`
/// helpers that call it directly keep compiling. Equivalent to
/// [`generate_dart_bindings_with_options`] with [`DartBindgenOptions::default`].
/// New knobs flow through [`DartBindgenOptions`] or the CLI (`uniffi_dart::main`),
/// never as new positional parameters here.
pub fn generate_dart_bindings(
    udl_file: &Utf8Path,
    config_file_override: Option<&Utf8Path>,
    out_dir_override: Option<&Utf8Path>,
    library_file: &Utf8Path,
    library_mode: bool,
) -> anyhow::Result<()> {
    generate_dart_bindings_with_options(
        udl_file,
        config_file_override,
        out_dir_override,
        library_file,
        library_mode,
        &DartBindgenOptions::default(),
    )
}

/// Generate Dart bindings with explicit [`DartBindgenOptions`].
///
/// uniffi-bindgen 0.33 removed `generate_external_bindings` / `library_mode`,
/// replacing both with [`BindgenLoader`]. Both modes now share one path: load
/// metadata from the cdylib (the loader resolves each crate's UDL and
/// `uniffi.toml` through cargo metadata), derive the components, then render.
/// `library_mode` is kept in the signature for API compatibility and only
/// controls whether an output directory is mandatory.
pub fn generate_dart_bindings_with_options(
    udl_file: &Utf8Path,
    config_file_override: Option<&Utf8Path>,
    out_dir_override: Option<&Utf8Path>,
    library_file: &Utf8Path,
    library_mode: bool,
    options: &DartBindgenOptions,
) -> anyhow::Result<()> {
    let out_dir = out_dir_override.context("an output directory is required")?;
    let crate_filter = if library_mode { options.crate_name.as_deref() } else { None };
    let _ = udl_file; // kept for API compatibility; the loader resolves UDL itself.
    generate_from_source(
        library_file,
        config_file_override,
        crate_filter,
        out_dir,
        options.try_format,
    )
}

/// Shared generation pipeline for both the public entry point and the build
/// script helper. `source` is a cdylib (library mode / normal generation) or a
/// UDL file (build-script scaffolding generation); `BindgenLoader` accepts both.
pub(crate) fn generate_from_source(
    source: &Utf8Path,
    config_file_override: Option<&Utf8Path>,
    crate_filter: Option<&str>,
    out_dir: &Utf8Path,
    try_format: bool,
) -> anyhow::Result<()> {
    // Resolve crate roots, UDL files and per-crate configs through cargo
    // metadata — this is what keeps `package_name` / `cdylib_name` in sync with
    // what the Native Assets build hook registers.
    let mut paths = BindgenPaths::default();
    paths
        .add_cargo_metadata_layer(CargoMetadataOptions::default())
        .context("Failed to build the crate config supplier from cargo metadata")?;

    // In 0.33 `--config` points at a *global* config file ([defaults],
    // [crates.<name>], [crate-roots]) rather than a flat per-crate override.
    let global_config = if let Some(path) = config_file_override {
        let (config, crate_roots_layer) = GlobalConfig::from_file(path)?;
        if let Some(layer) = crate_roots_layer {
            paths.add_layer(layer);
        }
        config
    } else {
        GlobalConfig::default()
    };

    std::fs::create_dir_all(out_dir)?;

    let loader = BindgenLoader::new(paths, global_config);
    let metadata = loader.load_metadata(source)?;
    let cis = loader.load_cis(source, metadata)?;
    let cdylib = loader.library_name(source);
    let mut components =
        loader.load_components(cis, |ci, toml| parse_dart_config(ci, toml, cdylib.clone()))?;

    // Derive FFI signatures after config resolution, matching the old flow.
    for c in &mut components {
        c.ci.derive_ffi_funcs()?;
    }

    let components: Vec<_> = components
        .into_iter()
        .filter(|c| crate_filter.map_or(true, |name| c.ci.crate_name() == name))
        .collect();

    write_dart_bindings(&components, out_dir, try_format)
}
