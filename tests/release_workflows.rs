//! Guards that the release callers only delegate to Breadway/ci.

use std::fs;
use std::path::Path;

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn on_block(yml: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in yml.lines() {
        if line.starts_with("on:") {
            inside = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if inside {
            if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('#') {
                break;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[test]
fn release_callers_use_shared_ci() {
    for file in [
        "dev-release-build.yml",
        "rc-release-build.yml",
        "release-build.yml",
    ] {
        let yml = read(&format!(".github/workflows/{file}"));
        assert!(
            yml.contains("Breadway/ci/.github/workflows/release.yml@v5"),
            "{file} must call the shared release workflow:\n{yml}"
        );
    }
}

#[test]
fn stable_release_build_triggers_on_stable_tags_only() {
    let yml = read(".github/workflows/release-build.yml");
    let on = on_block(&yml);
    assert!(
        on.contains("v*"),
        "release-build must trigger on tags:\n{on}"
    );
    assert!(
        on.contains("!v*-rc.*"),
        "rc tags belong to the beta build, not stable:\n{on}"
    );
    assert!(
        yml.contains("track: stable"),
        "release-build must request the stable track"
    );
}
