#[tokio::main]
async fn main() -> anyhow::Result<()> {
    goldbot_acp::run_stdio().await
}
