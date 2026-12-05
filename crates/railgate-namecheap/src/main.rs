#[tokio::main]
async fn main() -> anyhow::Result<()> {
    railgate_namecheap::run().await
}
