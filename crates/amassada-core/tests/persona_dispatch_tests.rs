use amassada_core::fondament::resolve_persona;
use fondament_core::types::PartKind;
use std::io::Write;
use tempfile::TempDir;

/// Write a minimal Fondament definitions layout into a tempdir and return the
/// path that acts as the fondament_path root (i.e. the dir that contains "definitions/").
fn make_fondament_root(defs: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for (id, context) in defs {
        // id like "fondament/projects/alpha" → file at definitions/fondament/projects/alpha.yaml
        let rel = id.replace('/', std::path::MAIN_SEPARATOR_STR);
        let file_path = dir.path().join("definitions").join(format!("{}.yaml", rel));
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        let yaml = format!(
            "id: {id}\nkind: project-agent\ndefault_model: claude-sonnet-4-6\ncontext: |\n  {context}\n"
        );
        let mut f = std::fs::File::create(&file_path).unwrap();
        f.write_all(yaml.as_bytes()).unwrap();
    }
    dir
}

#[test]
fn resolve_persona_returns_correct_context() {
    let root = make_fondament_root(&[
        ("fondament/projects/alpha", "You are the Alpha project agent."),
    ]);
    let persona = resolve_persona(
        root.path().to_str().unwrap(),
        "fondament/projects/alpha",
    ).expect("should resolve alpha");

    assert!(
        persona.context.contains("Alpha project agent"),
        "context should contain the persona text, got: {:?}", persona.context
    );
}

#[test]
fn two_projects_yield_distinct_contexts() {
    let root = make_fondament_root(&[
        ("fondament/projects/alpha", "You are the Alpha project agent."),
        ("fondament/projects/beta",  "You are the Beta project agent."),
    ]);
    let fondament_path = root.path().to_str().unwrap();

    // Resolve both — simulates two concurrent sessions dispatching in parallel.
    let (alpha, beta) = (
        resolve_persona(fondament_path, "fondament/projects/alpha").unwrap(),
        resolve_persona(fondament_path, "fondament/projects/beta").unwrap(),
    );

    assert_ne!(alpha.context, beta.context, "personas must produce distinct contexts");
    assert!(alpha.context.contains("Alpha"), "alpha preamble must mention Alpha");
    assert!(beta.context.contains("Beta"),   "beta preamble must mention Beta");
}

#[test]
fn resolve_persona_sets_domain_part() {
    let root = make_fondament_root(&[
        ("fondament/projects/gamma", "Gamma context."),
    ]);
    let persona = resolve_persona(
        root.path().to_str().unwrap(),
        "fondament/projects/gamma",
    ).unwrap();

    assert_eq!(persona.collected_parts.len(), 1);
    assert!(matches!(persona.collected_parts[0].kind, PartKind::Domain));
    assert_eq!(persona.collected_parts[0].name, "fondament/projects/gamma");
}

#[test]
fn unknown_persona_id_returns_error() {
    let root = make_fondament_root(&[]);
    let err = resolve_persona(
        root.path().to_str().unwrap(),
        "fondament/projects/nonexistent",
    );
    assert!(err.is_err(), "unknown persona should return an error");
}

#[test]
fn guilhem_entry_resolves_correctly() {
    // Guilhem continues to work — its entry in the registry points to fondament/guilhem.
    let root = make_fondament_root(&[
        ("fondament/guilhem", "You are Guilhem de Tudela, chronicler of the Occitan stack."),
    ]);
    let persona = resolve_persona(
        root.path().to_str().unwrap(),
        "fondament/guilhem",
    ).unwrap();

    assert!(persona.context.contains("Guilhem"), "guilhem persona must resolve");
}

// ── Stance-suffixed addresses (#46) ──────────────────────────────────────────

/// Write a definition of an arbitrary `kind` at `definitions/<id>.yaml`.
fn write_def(root: &TempDir, id: &str, kind: &str, context: &str) {
    let rel = id.replace('/', std::path::MAIN_SEPARATOR_STR);
    let path = root.path().join("definitions").join(format!("{}.yaml", rel));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let yaml = format!("id: {id}\nkind: {kind}\ndefault_model: claude-sonnet-4-6\ncontext: |\n  {context}\n");
    std::fs::write(path, yaml).unwrap();
}

fn stance_root() -> TempDir {
    let root = TempDir::new().unwrap();
    write_def(&root, "fondament/discussion-engineer", "role", "You are a discussion engineer.");
    write_def(&root, "stances/adversarial", "stance", "Challenge every assumption.");
    write_def(&root, "stances/builder", "stance", "Construct solutions.");
    root
}

#[test]
fn bare_id_is_unchanged_and_has_no_stance_part() {
    let root = stance_root();
    let p = resolve_persona(root.path().to_str().unwrap(), "fondament/discussion-engineer").unwrap();
    assert!(p.context.contains("discussion engineer"));
    assert!(!p.context.contains("Challenge every assumption"));
    assert!(!p.collected_parts.iter().any(|c| c.kind == PartKind::Stance));
}

#[test]
fn plus_adversarial_appends_stance_text_and_part() {
    let root = stance_root();
    let p = resolve_persona(root.path().to_str().unwrap(), "fondament/discussion-engineer+adversarial").unwrap();
    assert!(p.context.contains("You are a discussion engineer."), "base text kept: {:?}", p.context);
    assert!(p.context.contains("Challenge every assumption."), "stance text appended: {:?}", p.context);
    assert!(
        p.context.find("discussion engineer").unwrap() < p.context.find("Challenge").unwrap(),
        "stance follows the base context"
    );
    assert!(p.collected_parts.iter().any(|c| c.kind == PartKind::Stance && c.name == "stances/adversarial"));
    assert!(p.collected_parts.iter().any(|c| c.kind == PartKind::Domain && c.name == "fondament/discussion-engineer"));
}

#[test]
fn plus_builder_resolves_with_builder_text() {
    let root = stance_root();
    let p = resolve_persona(root.path().to_str().unwrap(), "fondament/discussion-engineer+builder").unwrap();
    assert!(p.context.contains("Construct solutions."));
    assert!(!p.context.contains("Challenge every assumption."));
}

#[test]
fn unknown_stance_is_a_clear_error_not_a_silent_fallback() {
    let root = stance_root();
    let err = resolve_persona(root.path().to_str().unwrap(), "fondament/discussion-engineer+nonsense")
        .err().expect("unknown stance must be an error");
    let msg = err.to_string();
    assert!(msg.contains("stance 'nonsense'") && msg.contains("stances/nonsense"), "unclear error: {msg}");
}

#[test]
fn multiple_stances_and_malformed_addresses_are_errors() {
    let root = stance_root();
    let path = root.path().to_str().unwrap();
    assert!(resolve_persona(path, "fondament/discussion-engineer+adversarial+builder").is_err());
    assert!(resolve_persona(path, "fondament/discussion-engineer+").is_err());
}

#[test]
fn aporia_modifier_alone_resolves_to_base_context() {
    let root = stance_root();
    let p = resolve_persona(root.path().to_str().unwrap(), "fondament/discussion-engineer+aporia").unwrap();
    assert!(p.context.contains("discussion engineer"));
    assert!(!p.collected_parts.iter().any(|c| c.kind == PartKind::Stance));
}
