//! Wraps a WASI preview 1 module into a preview 2 component.
//!
//!   componentize <module.wasm> <adapter.wasm> <component.wasm>
//!
//! The adapter is a module that offers the preview 1 functions and makes
//! them out of preview 2's (wasmtime publishes one with each release). The
//! component holds both, joined, and imports preview 2 only.

use std::process::ExitCode;
use wit_component::ComponentEncoder;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [module, adapter, component] = arguments.as_slice() else {
        eprintln!("usage: componentize <module.wasm> <adapter.wasm> <component.wasm>");
        return ExitCode::from(2);
    };
    match wrap(module, adapter, component) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("componentize: {error}");
            ExitCode::FAILURE
        }
    }
}

fn wrap(module: &str, adapter: &str, component: &str) -> Result<(), Box<dyn std::error::Error>> {
    let read = |path: &str| std::fs::read(path).map_err(|error| format!("{path}: {error}"));
    let bytes = ComponentEncoder::default()
        .validate(true)
        .module(&read(module)?)?
        .adapter("wasi_snapshot_preview1", &read(adapter)?)?
        .encode()?;
    std::fs::write(component, bytes).map_err(|error| format!("{component}: {error}"))?;
    Ok(())
}
