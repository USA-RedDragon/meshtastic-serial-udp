use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_root =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../meshtastic-protobufs");

    println!("cargo:rerun-if-changed={}", proto_root.display());

    let proto_files = [
        "meshtastic/mesh.proto",
        "meshtastic/portnums.proto",
        "meshtastic/channel.proto",
        "meshtastic/config.proto",
        "meshtastic/device_ui.proto",
        "meshtastic/module_config.proto",
        "meshtastic/telemetry.proto",
        "meshtastic/xmodem.proto",
        "meshtastic/atak.proto",
        "meshtastic/admin.proto",
        "meshtastic/connection_status.proto",
        "meshtastic/mqtt.proto",
    ];

    let proto_paths: Vec<PathBuf> = proto_files.iter().map(|f| proto_root.join(f)).collect();

    prost_build::Config::new().compile_protos(&proto_paths, &[&proto_root])?;

    Ok(())
}
