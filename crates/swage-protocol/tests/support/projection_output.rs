//! Exercises the real projection writers and their on-disk output.

use std::borrow::Cow;

use super::*;

fn assert_projection_bytes(name: &str, expected: &[u8]) {
    let actual = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("schema")
            .join(name),
    )
    .expect("read regenerated projection");
    assert!(actual == expected, "JSON projection bytes changed: {name}");
}

#[test]
fn client_schema_bytes_are_stable() {
    client_schema_is_regenerated();
    assert_projection_bytes("client.json", include_bytes!("../../schema/client.json"));
}

#[test]
fn client_openapi_bytes_are_stable() {
    // Regeneration should pick up a workspace version bump on this run.
    // Keep the embedded document as the byte baseline for everything else.
    let baseline = include_str!("../../schema/client-openapi.json");
    let mut expected: serde_json::Value =
        serde_json::from_str(baseline).expect("valid OpenAPI baseline");
    assert_eq!(baseline, render_json_projection(expected.clone()));
    expected["info"]["version"] = env!("CARGO_PKG_VERSION").into();

    client_route_projections_are_regenerated();
    assert_projection_bytes(
        "client-openapi.json",
        render_json_projection(expected).as_bytes(),
    );
}

#[test]
fn channel_schema_bytes_are_stable() {
    channel_schema_is_regenerated();
    assert_projection_bytes("channel.json", include_bytes!("../../schema/channel.json"));
}

#[test]
fn device_schema_bytes_are_stable() {
    device_schema_is_regenerated();
    assert_projection_bytes("device.json", include_bytes!("../../schema/device.json"));
}

#[test]
fn hosting_schema_bytes_are_stable() {
    hosting_schema_is_regenerated();
    assert_projection_bytes("hosting.json", include_bytes!("../../schema/hosting.json"));
}

struct NestedProjection;

impl schemars::JsonSchema for NestedProjection {
    fn schema_name() -> Cow<'static, str> {
        "NestedProjection".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        serde_json::from_str::<serde_json::Value>(r#"{"z":{"z":2,"a":1},"a":[{"z":4,"a":3},2,1]}"#)
            .expect("valid nested JSON")
            .try_into()
            .expect("object schema")
    }
}

#[test]
fn nested_object_keys_are_sorted_and_arrays_keep_their_order() {
    let directory = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")))
        .join(format!("projection-output-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create projection test directory");
    let path = directory.join("nested.json");
    // An absolute destination exercises the schema writer without touching
    // the published documents alongside the other regeneration tests.
    write_schema::<NestedProjection>(path.to_str().expect("UTF-8 test path"));
    let actual = std::fs::read_to_string(&path).expect("read nested projection");
    std::fs::remove_dir_all(&directory).expect("remove projection test directory");

    // Parsing a sorted document builds the expected order under either map
    // implementation; schema_for also supplies the dialect and title.
    let expected: serde_json::Value = serde_json::from_str(
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","a":[{"a":3,"z":4},2,1],"title":"NestedProjection","z":{"a":1,"z":2}}"#,
    )
    .expect("valid expected projection");
    assert_eq!(
        actual,
        serde_json::to_string_pretty(&expected).expect("expected JSON serialises") + "\n",
        "nested keys must be sorted without reordering array elements",
    );
}

/// A second run of the tests builds again whatever was compiled with a file
/// the first run wrote, so a file that is already right is not written.
#[test]
fn only_a_projection_whose_content_differs_is_written_again() {
    let directory = output_directory("unchanged-projections");
    let generated = directory.join("generated");
    let bindings = directory.join("bindings");
    for path in [&generated, &bindings] {
        std::fs::create_dir_all(path).expect("create projection test directory");
    }
    std::fs::write(
        generated.join("Same.ts"),
        "export type Same = {  \na: 1 };\n",
    )
    .expect("write generated binding");
    std::fs::write(generated.join("Changed.ts"), "export type Changed = 2;\n")
        .expect("write generated binding");
    std::fs::write(generated.join("New.ts"), "export type New = 3;\n")
        .expect("write generated binding");
    std::fs::write(bindings.join("Same.ts"), "export type Same = {\na: 1 };\n")
        .expect("write published binding");
    std::fs::write(bindings.join("Changed.ts"), "export type Changed = 1;\n")
        .expect("write published binding");
    let same_schema = directory.join("same.json");
    let changed_schema = directory.join("changed.json");
    write_schema::<NestedProjection>(same_schema.to_str().expect("UTF-8 test path"));
    std::fs::write(&changed_schema, "{}\n").expect("write outdated schema");

    let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let unchanged = [same_schema.clone(), bindings.join("Same.ts")];
    for path in &unchanged {
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(long_ago))
            .expect("date the projection");
    }

    write_schema::<NestedProjection>(same_schema.to_str().expect("UTF-8 test path"));
    write_schema::<NestedProjection>(changed_schema.to_str().expect("UTF-8 test path"));
    publish_typescript(&generated, &bindings);

    let read = |path: &Path| std::fs::read_to_string(path).expect("read projection");
    let modified = unchanged.each_ref().map(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .expect("read projection's date")
    });
    let schemas = [read(&same_schema), read(&changed_schema)];
    let changed = read(&bindings.join("Changed.ts"));
    let new = read(&bindings.join("New.ts"));
    std::fs::remove_dir_all(&directory).expect("remove projection test directory");

    assert_eq!(
        modified, [long_ago; 2],
        "an unchanged projection was written"
    );
    assert_eq!(schemas[0], schemas[1], "an outdated schema is replaced");
    assert_eq!(changed, "export type Changed = 2;\n");
    assert_eq!(new, "export type New = 3;\n");
}
