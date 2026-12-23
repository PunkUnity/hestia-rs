//! Explicit host-facing probe for the experimental status transport.

use std::path::PathBuf;
use std::time::Instant;

use hestia_core::HestiaClient;
use hestia_core::api::HestiaApi;
use hestia_webtransport::status::check_paired_status;
use webtransport_control_spike::paired_endpoint::Result;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(data_dir), Some(host), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: paired-status HESTIA_DATA_DIR HOST_ID (from hestia list)".into());
    };
    let data_dir = PathBuf::from(data_dir);
    if !data_dir.join("identity.json").is_file() {
        return Err("Hestia data directory has no existing paired-client identity".into());
    }
    if !data_dir.join("identity.json").is_file() {
        return Err("Hestia data directory has no existing paired-client identity".into());
    }
    let hestia = HestiaClient::open(data_dir)?;
    let host = hestia.host(host.to_str().ok_or("host ID must be UTF-8")?)?;
    let client = hestia.nvhttp(&host);
    if !client.is_pinned() {
        return Err("pair this host with Hestia before running the probe".into());
    }

    let discovery_started = Instant::now();
    let endpoint = HestiaApi::new(&client).webtransport_control_endpoint();
    println!("Capability discovery: {:.1} ms", elapsed_ms(discovery_started));
    let endpoint = match endpoint {
        Ok(Some(endpoint)) => Some(endpoint),
        Ok(None) => {
            println!("Hermes did not advertise a supported WebTransport endpoint");
            None
        }
        Err(error) => {
            println!("Capability discovery failed: {error}");
            None
        }
    };
    let started = Instant::now();
    let selected = check_paired_status(client, endpoint)?;
    println!("Paired {selected} status ready in {:.1} ms", elapsed_ms(started));
    Ok(())
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}
