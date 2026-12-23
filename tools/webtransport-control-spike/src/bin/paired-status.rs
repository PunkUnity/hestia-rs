//! Explicit host-facing probe for the experimental status transport.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hestia_core::HestiaClient;
use hestia_core::api::HestiaApi;
use hestia_core::nvhttp::NvHttpClient;
use webtransport_control_spike::paired_endpoint::{Result, connect};

const WEBTRANSPORT_BUDGET: Duration = Duration::from_millis(750);

async fn webtransport_status(client: &NvHttpClient, endpoint: SocketAddr) -> Result<bool> {
    let session = connect(client, endpoint).await?;
    let result = hestia_webtransport::probe(&session).await;
    session.close(0, "status probe complete");
    Ok(result?)
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(data_dir), Some(host), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: paired-status HESTIA_DATA_DIR HOST_ID (from hestia list)".into());
    };
    let data_dir = PathBuf::from(data_dir);
    if !data_dir.join("identity.json").is_file() {
        return Err("Hestia data directory has no existing paired-client identity".into());
    }
    let hestia = HestiaClient::open(data_dir)?;
    let host = hestia.host(host.to_str().ok_or("host ID must be UTF-8")?)?;
    let mut client = hestia.nvhttp(&host);
    if !client.is_pinned() {
        return Err("pair this host with Hestia before running the probe".into());
    }

    let discovery_started = Instant::now();
    let endpoint = HestiaApi::new(&client).webtransport_control_endpoint();
    println!("Capability discovery: {:.1} ms", elapsed_ms(discovery_started));
    match endpoint {
        Ok(Some(endpoint)) => {
            let probe_started = Instant::now();
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let status = runtime.block_on(async {
                tokio::time::timeout(WEBTRANSPORT_BUDGET, webtransport_status(&client, endpoint)).await
            });
            match status {
                Ok(Ok(true)) => {
                    println!(
                        "Paired WebTransport status ready in {:.1} ms",
                        elapsed_ms(probe_started)
                    );
                    return Ok(());
                }
                Ok(Ok(false)) => println!("WebTransport status denied by Hermes"),
                Ok(Err(error)) => println!("WebTransport status unavailable: {error}"),
                Err(_) => println!("WebTransport status exceeded {} ms", WEBTRANSPORT_BUDGET.as_millis()),
            }
        }
        Ok(None) => println!("Hermes did not advertise a supported WebTransport endpoint"),
        Err(error) => println!("Capability discovery failed: {error}"),
    }

    let fallback_started = Instant::now();
    let info = client.server_info()?;
    if !info.paired {
        return Err("GameStream status reports this client is not paired".into());
    }
    println!(
        "Paired GameStream status ready in {:.1} ms",
        elapsed_ms(fallback_started)
    );
    Ok(())
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}
