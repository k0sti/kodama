use kodama::context::View;
use std::fs;

#[test]
fn view_is_stable_selective_and_round_trips() {
    let root = std::env::temp_dir().join(format!("kodama-view-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join(".summary"), "src/  Core\n").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "// fn greet() {}\npub fn greet() -> &'static str { \"}\" }\nfn other() {}",
    )
    .unwrap();
    fs::write(
        root.join("Guide.md"),
        "# Intro\n## Plan\nship\n### Time\ntoday\n## Other\nignore",
    )
    .unwrap();
    let v=View::parse("pinned:\n  - Guide.md#Plan\nopen:\n  - path: .\n    depth: 2\n    filter: src\n  - path: src/lib.rs#fn greet\n").unwrap();
    let text = v.render(&root).unwrap();
    assert!(text.contains("## Plan\nship\n### Time\ntoday"));
    assert!(text.contains("src/  Core") && text.contains("src/lib.rs"));
    assert!(text.contains("pub fn greet() -> &'static str { \"}\" }"));
    assert!(!text.contains("ignore") && !text.contains("other()") && !text.contains("Intro"));
    assert!(text.find("ship").unwrap() < text.find("greet").unwrap());
    assert_eq!(
        text,
        View::parse(&v.encode().unwrap())
            .unwrap()
            .render(&root)
            .unwrap()
    );
    for id in [
        "../bad",
        "Guide.md#missing",
        "Guide.md#L7-2",
        "src/lib.rs#fn wrong",
    ] {
        let v = View::parse(&format!("pinned: ['{id}']")).unwrap();
        assert!(v.render(&root).is_err());
    }
    fs::remove_dir_all(root).unwrap();
}
