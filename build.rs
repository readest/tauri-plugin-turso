const COMMANDS: &[&str] = &[
    "load",
    "execute",
    "batch",
    "select",
    "write_blob_file",
    "close",
    "ping",
    "get_config",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .android_path("android")
        .ios_path("ios")
        .build();
}
