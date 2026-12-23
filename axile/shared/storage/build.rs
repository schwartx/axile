fn main() {
    #[cfg(feature = "runtime")]
    {
        let path = "../../../axile_protocol/quota.proto";
        println!("cargo:rerun-if-changed={path}");
        let mut config = prost_build::Config::new();
        config
            .btree_map(["."])
            .type_attribute(".", "#[derive(serde::Serialize)]");
        for name in ["Members", "Field", "List", "Object"] {
            config.message_attribute(name, "#[serde(transparent)]");
        }
        config.type_attribute("Field.kind", "#[serde(untagged)]");
        for name in ["Metadata.fields", "Metadata.wait"] {
            config.field_attribute(name, "#[serde(flatten)]");
        }
        for name in [
            "Snapshot.committed",
            "Snapshot.actual_policy",
            "Waiting.estimated_wait_ms",
            "Metadata.order_id",
            "Metadata.account_control_hit",
            "Metadata.quota_warning",
        ] {
            config.field_attribute(name, r#"#[serde(skip_serializing_if = "Option::is_none")]"#);
        }
        config.field_attribute(
            "Metadata.account_control_wait_hits",
            r#"#[serde(skip_serializing_if = "Vec::is_empty")]"#,
        );
        config
            .compile_fds(protox::compile([path], ["../../.."]).unwrap())
            .unwrap();
    }
}
