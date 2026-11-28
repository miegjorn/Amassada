//! Guard against dangling Fondament persona references in stdlib canvases.
//!
//! At runtime `SessionEngine::resolve_participant_domain` silently falls back to
//! the raw domain string when a `fondament/...` id does not resolve, so a typo or
//! a retired persona ships a seat with no real persona and nobody notices (#42).
//! This test resolves every `fondament/...` participant domain in every stdlib
//! canvas against the sibling Fondament checkout (already required by the
//! `fondament-core` path dependency) and fails loudly on any miss.
//!
//! Fondament root: `$FONDAMENT_PATH` if set, else `../Fondament` next to this repo.

use fondament_core::tree::DefinitionTree;
use std::path::PathBuf;

fn fondament_root() -> PathBuf {
    std::env::var("FONDAMENT_PATH").map(PathBuf::from).unwrap_or_else(|_| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../Fondament")
    })
}

#[test]
fn every_stdlib_canvas_persona_resolves_in_fondament() {
    let defs = fondament_root().join("definitions");
    let tree = DefinitionTree::load(&defs)
        .unwrap_or_else(|e| panic!("cannot load Fondament definitions at {}: {}", defs.display(), e));

    let canvas_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../canvases/stdlib");
    let mut checked = 0usize;
    let mut dangling = Vec::new();

    for entry in std::fs::read_dir(&canvas_dir).expect("canvases/stdlib readable") {
        let path = entry.unwrap().path();
        if !path.extension().is_some_and(|e| e == "yaml" || e == "yml") {
            continue;
        }
        // Parse as a generic value, not `Canvas`, so a canvas that fails strict
        // parsing is still checked rather than silently skipped.
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let Some(participants) = doc.get("initial_participants").and_then(|p| p.as_sequence()) else {
            continue;
        };
        for p in participants {
            let Some(domain) = p.get("domain").and_then(|d| d.as_str()) else { continue };
            if !domain.starts_with("fondament/") {
                continue;
            }
            checked += 1;
            if tree.get(domain).is_none() {
                dangling.push(format!(
                    "{}: '{}'",
                    path.file_name().unwrap().to_string_lossy(),
                    domain
                ));
            }
        }
    }

    assert!(checked > 0, "no fondament/ domains found in {} — test is not checking anything", canvas_dir.display());
    assert!(
        dangling.is_empty(),
        "stdlib canvases reference Fondament personas that do not exist (silent raw-string fallback at runtime):\n  {}",
        dangling.join("\n  ")
    );
}
