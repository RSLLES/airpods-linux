mod aap;
mod daemon;
mod denoiser;
mod desktop;
mod mic;
mod policy;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    daemon::run().await
}
