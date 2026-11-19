mod aap;
mod daemon;
mod desktop;
mod policy;

use anyhow::bail;

const USAGE: &str = "usage: airpods [status | noise off|anc|transparency|adaptive]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => daemon::run().await,
        ["status"] => {
            print!("{}", daemon_proxy().await?.status().await?);
            Ok(())
        }
        ["noise", mode] if aap::NoiseMode::from_name(mode).is_some() => {
            daemon_proxy().await?.set_noise_mode(mode).await?;
            Ok(())
        }
        _ => bail!(USAGE),
    }
}

async fn daemon_proxy() -> zbus::Result<daemon::Daemon1Proxy<'static>> {
    daemon::Daemon1Proxy::new(&zbus::Connection::session().await?).await
}
