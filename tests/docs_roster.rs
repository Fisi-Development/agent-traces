#[test]
fn documented_harnesses_match_registered_adapters() {
    let docs = [
        (
            "docs/architecture.md",
            include_str!("../docs/architecture.md"),
            "adapters are ",
        ),
        (
            "README.md",
            include_str!("../README.md"),
            "sessions across ",
        ),
    ];
    for (label, text, start) in docs {
        let names = text
            .split_once(start)
            .expect("missing adapter list")
            .1
            .split_once('.')
            .unwrap()
            .0
            .to_lowercase();
        for harness in agent_traces::core::harnesses() {
            assert!(
                names
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|s| s == harness),
                "agent-traces docs omit registered harness {harness}: list it in {label}"
            );
        }
    }
}
