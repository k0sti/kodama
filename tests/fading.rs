//! Integration tests for the `kodama::fading` public API.
//!
//! Tokens are estimated at 4 bytes each. These tests define the contract
//! before the implementation exists.

use kodama::fading::Context;

/// 900-byte chunk with a unique marker at the start.
fn chunk(marker: &str) -> String {
    let mut s = String::with_capacity(900);
    s.push_str(marker);
    while s.len() < 900 {
        s.push('x');
    }
    s
}

fn ctx() -> Context {
    Context::new(1024, 400).unwrap()
}

#[test]
fn invalid_limits_are_rejected() {
    assert!(Context::new(0, 400).is_err());
    assert!(Context::new(1024, 0).is_err());
    assert!(Context::new(400, 1024).is_err());
    assert!(Context::new(1024, 1024).is_err());
}

#[test]
fn pin_survives_pressure() {
    let mut c = ctx();
    c.open("pinned.rs", &chunk("PINNED_MARKER"), true);
    for i in 0..8 {
        c.open(
            &format!("f{i}.rs"),
            &chunk(&format!("FILLER_{i}_MARKER")),
            false,
        );
        c.render(4096).unwrap();
    }
    let out = c.render(4096).unwrap();
    assert!(out.contains("PINNED_MARKER"));
}

#[test]
fn most_recent_kept_full() {
    let mut c = ctx();
    for i in 0..8 {
        c.open(
            &format!("f{i}.rs"),
            &chunk(&format!("FILLER_{i}_MARKER")),
            false,
        );
        c.render(4096).unwrap();
    }
    let out = c.render(4096).unwrap();
    assert!(out.contains(&chunk("FILLER_7_MARKER")));
    assert!(out.len() <= 4096);
}

#[test]
fn closed_text_stays_until_rebuild_then_gone() {
    let mut c = ctx();
    c.open("a.rs", &chunk("CLOSED_MARKER"), false);
    c.close("a.rs");
    let before = c.render(4096).unwrap();
    assert!(before.contains("CLOSED_MARKER"));
    let rebuilds_before = c.rebuilds();
    for i in 0..8 {
        c.open(
            &format!("f{i}.rs"),
            &chunk(&format!("FILLER_{i}_MARKER")),
            false,
        );
        c.render(4096).unwrap();
    }
    let after = c.render(4096).unwrap();
    assert!(c.rebuilds() > rebuilds_before);
    assert!(!after.contains("CLOSED_MARKER"));
}

#[test]
fn reopening_restores_full_content() {
    let mut c = ctx();
    c.open("a.rs", &chunk("REOPEN_MARKER"), false);
    c.close("a.rs");
    for i in 0..8 {
        c.open(
            &format!("f{i}.rs"),
            &chunk(&format!("FILLER_{i}_MARKER")),
            false,
        );
        c.render(4096).unwrap();
    }
    c.open("a.rs", &chunk("REOPEN_MARKER"), false);
    let out = c.render(4096).unwrap();
    assert!(out.contains(&chunk("REOPEN_MARKER")));
}

#[test]
fn pinned_overflow_returns_err() {
    let mut c = ctx();
    c.open("big.rs", &chunk("BIG_PINNED_MARKER"), true);
    for i in 0..8 {
        c.open(
            &format!("f{i}.rs"),
            &chunk(&format!("FILLER_{i}_MARKER")),
            false,
        );
        c.render(4096).unwrap();
    }
    assert!(c.render(64).is_err());
}

#[test]
fn cost_rule_can_release_a_large_closed_prefix_before_pressure() {
    use kodama::budget::ModelPricing;
    for reads in [0, 4] {
        let mut c = Context::new(10000, 5000)
            .unwrap()
            .with_costs(ModelPricing::DEEPSEEK_V4_1_FLASH, reads);
        c.open("old", &"x".repeat(8192), false);
        c.close("old");
        c.open("goal", "goal", true);
        let result = c.render(40000).unwrap();
        assert_eq!(result.contains('x'), reads == 0);
        assert!(result.contains("goal"));
    }
}

#[test]
fn fades_at_rebuilds_and_never_splits_utf8() {
    let mut c = ctx();
    c.open("古い", &"界".repeat(300), false);
    for i in 0..3 {
        c.open("other", &"q".repeat(3400), false);
        c.open("last", &chunk("latest"), false);
        let view = c.render(4096).unwrap();
        assert!(view.len() <= 1600);
        match i {
            0 => assert!(view.contains("[excerpt] 界")),
            1 => assert!(view.contains("[faded] 古い")),
            _ => assert!(!view.contains("古い")),
        }
        assert_eq!(view, c.render(4096).unwrap());
    }
}
