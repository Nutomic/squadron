#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

//! Cheap sanity gate for the fixture web projects the lab targets in tests
//! and e2e (`fixtures/webapp`, `fixtures/webapp-broken`): the files must
//! parse as UTF-8 (read_to_string fails otherwise) and carry the structural
//! markers the DOM gate and implementer prompts rely on. The fixtures need
//! no code of their own, so this integration test is the crate's whole body.

use std::path::{Path, PathBuf};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn read_text(variant: &str, file: &str) -> String {
    let path = fixture_root().join(variant).join(file);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|_| format!("failed to read {} as UTF-8", path.display()))
}

fn assert_contains(hay: &str, needle: &str) {
    assert!(
        hay.contains(needle),
        "expected substring not found: {needle:?}"
    );
}

#[test]
fn healthy_index_is_utf8_and_has_expected_markers() {
    let index = read_text("webapp", "index.html");
    for marker in [
        "<!DOCTYPE html>",
        "<header>",
        "<ul id=\"runs-list\">",
        "<form id=\"run-form\">",
        "<button id=\"submit-btn\"",
        "styles.css",
        "app.js",
    ] {
        assert_contains(&index, marker);
    }
}

#[test]
fn fixture_assets_are_self_hosted_no_cdn_references() {
    for variant in ["webapp", "webapp-broken"] {
        for file in ["index.html", "styles.css", "app.js"] {
            let text = read_text(variant, file);
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{variant}/{file} must not reference external http(s) resources"
            );
        }
    }
}

#[test]
fn broken_variant_keeps_structure_and_has_the_deliberate_bug() {
    let index = read_text("webapp-broken", "index.html");
    for marker in [
        "<header>",
        "<ul id=\"runs-list\">",
        "<form id=\"run-form\">",
    ] {
        assert_contains(&index, marker);
    }
    assert_contains(&index, "id=\"submit-btn\"");

    // The bug: the script looks up a misspelled id, so the button handler
    // never wires up (uncaught TypeError on load).
    let js = read_text("webapp-broken", "app.js");
    assert_contains(&js, "getElementById(\"submt-btn\")");
    let healthy_js = read_text("webapp", "app.js");
    assert!(
        !healthy_js.contains("submt-btn"),
        "healthy fixture must not carry the broken-variant misspelling"
    );
}

#[test]
fn css_and_js_files_parse_as_utf8_and_are_non_empty() {
    for variant in ["webapp", "webapp-broken"] {
        for file in ["styles.css", "app.js"] {
            let text = read_text(variant, file);
            assert!(!text.trim().is_empty(), "{variant}/{file} is empty");
        }
    }
}

#[test]
fn readme_documents_the_static_serving_contract() {
    let readme = read_text("webapp", "README.md");
    for marker in ["npx serve", "$PORT", "webapp-broken"] {
        assert_contains(&readme, marker);
    }
}
