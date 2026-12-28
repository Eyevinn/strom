//! Snapshot test for the OpenAPI specification.
//!
//! This test ensures that changes to the OpenAPI spec are intentional and reviewed.
//! If the spec changes, the test fails with instructions on how to update the snapshot.

use strom::openapi::openapi_spec;

/// Strip the `info.version` field from the OpenAPI JSON so that patch-level
/// version bumps (which don't change the API) don't cause snapshot failures.
fn strip_version(json: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) {
        if let Some(info) = value.get_mut("info") {
            info.as_object_mut().map(|obj| obj.remove("version"));
        }
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| json.to_string())
    } else {
        json.to_string()
    }
}

/// Parse the spec and drop `info.version`, as `strip_version` does, but keep it a `Value`.
fn stripped_value(json: &str) -> serde_json::Value {
    let mut value = serde_json::from_str::<serde_json::Value>(json).unwrap_or_default();
    if let Some(info) = value.get_mut("info").and_then(|i| i.as_object_mut()) {
        info.remove("version");
    }
    value
}

/// Compact form of a value, cut to 400 characters.
fn short(value: Option<&serde_json::Value>) -> String {
    let Some(value) = value else {
        return "<absent>".to_string();
    };
    let text = value.to_string();
    if text.chars().count() > 400 {
        let cut: String = text.chars().take(400).collect();
        format!("{cut}...")
    } else {
        text
    }
}

/// Collect every JSON path where `old` and `new` differ, as `path: old -> new` lines.
/// Path segments are escaped as JSON Pointer (`~0`, `~1`). Arrays are compared index by index.
fn diff_values(
    path: &str,
    old: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
    out: &mut Vec<String>,
) {
    use serde_json::Value;
    match (old, new) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let child = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                diff_values(&child, a.get(key), b.get(key), out);
            }
        }
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            if a.len() != b.len() {
                out.push(format!("{path}: array length {} -> {}", a.len(), b.len()));
            }
            for i in 0..a.len().max(b.len()) {
                diff_values(&format!("{path}/{i}"), a.get(i), b.get(i), out);
            }
        }
        _ => {
            if old != new {
                out.push(format!("{path}: {} -> {}", short(old), short(new)));
            }
        }
    }
}

/// Human-readable list of the differing paths (at most 50).
fn describe_diff(existing: &str, generated: &str) -> String {
    let old = stripped_value(existing);
    let new = stripped_value(generated);
    let mut lines = Vec::new();
    diff_values("", Some(&old), Some(&new), &mut lines);
    let total = lines.len();
    lines.truncate(50);
    if total > 50 {
        lines.push(format!("... and {} more", total - 50));
    }
    lines.join("\n")
}

#[test]
fn openapi_spec_snapshot() {
    let spec = openapi_spec();
    let json = spec
        .to_pretty_json()
        .expect("Failed to serialize OpenAPI spec");

    let snapshot_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("Failed to find workspace root")
        .join("openapi.json");

    if !snapshot_path.exists() {
        std::fs::write(&snapshot_path, &json).expect("Failed to write snapshot");
        panic!(
            "OpenAPI snapshot did not exist and has been created at {}. \
             Commit it and re-run the test.",
            snapshot_path.display()
        );
    }

    let existing = std::fs::read_to_string(&snapshot_path).expect("Failed to read snapshot");

    // Compare without version field — version bumps without API changes should not fail
    if strip_version(&existing) != strip_version(&json) {
        let new_path = snapshot_path.with_extension("json.new");
        std::fs::write(&new_path, &json).expect("Failed to write new snapshot");
        panic!(
            "OpenAPI spec has changed!\n\
             Differing JSON paths (old snapshot -> generated):\n{}\n\
             Review the diff:\n  diff {} {}\n\
             If the change is intentional, update the snapshot:\n  \
             cp {} {}",
            describe_diff(&existing, &json),
            snapshot_path.display(),
            new_path.display(),
            new_path.display(),
            snapshot_path.display()
        );
    }
}
