use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::PathBuf;

#[path = "src/revision.rs"]
mod revision;
#[path = "src/tool_definitions.rs"]
mod tool_definitions;
#[path = "src/web_limits.rs"]
mod web_limits;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/revision.rs");
    println!("cargo:rerun-if-changed=src/tool_definitions.rs");
    println!("cargo:rerun-if-changed=src/web_limits.rs");
    println!("cargo:rerun-if-changed=tools.generated.json");

    let tools: Vec<Value> = tool_definitions::canonical_definitions()
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            })
        })
        .collect();

    let inventory = serde_json::to_string_pretty(&json!({
        "cpervisor_version": revision::HUMAN_REVISION,
        "tools": tools,
    }))
    .expect("serialize tools.generated.json");

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    fs::write(manifest_dir.join("tools.generated.json"), format!("{inventory}\n"))
        .expect("write tools.generated.json");
}
