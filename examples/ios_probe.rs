//! Read-only by default. Use --mount, --frames or --tap X Y explicitly.
#[tokio::main]
async fn main() -> Result<(), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::time::timeout(
        std::time::Duration::from_secs(360),
        droidbridge::ios_probe(std::env::args().skip(1).collect()),
    )
    .await
    .map_err(|e| e.to_string())?
}
