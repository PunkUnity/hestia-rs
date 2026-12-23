use std::time::Instant;

use hestia_core::api::HestiaApi;
use hestia_core::{HestiaClient, HostRecord};
use hestia_webtransport::status::check_paired_status;

pub(super) fn show(client: &HestiaClient, host: &HostRecord) -> super::Result<()> {
    let client = client.nvhttp(host);
    if !client.is_pinned() {
        return Err("pair this host with Hestia before running the probe".into());
    }
    let started = Instant::now();
    let endpoint = super::timed("transport_capabilities", || {
        HestiaApi::new(&client).webtransport_control_endpoint()
    });
    println!(
        "Capability discovery: {:.1} ms",
        started.elapsed().as_secs_f64() * 1_000.0
    );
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
    let selected = super::timed("paired_transport_status", || check_paired_status(client, endpoint))
        .map_err(|error| -> Box<dyn std::error::Error> { error })?;
    println!(
        "Paired {selected} status ready in {:.1} ms",
        started.elapsed().as_secs_f64() * 1_000.0
    );
    Ok(())
}
