//! One-shot native status checking with paired HTTP/1.1 fallback.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use hestia_nvhttp::NvHttpClient;

use crate::native::paired_connection;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const WEBTRANSPORT_BUDGET: Duration = Duration::from_millis(750);
const GAMESTREAM_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub enum StatusTransport {
    WebTransport,
    GameStream,
}

impl fmt::Display for StatusTransport {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::WebTransport => "WebTransport",
            Self::GameStream => "GameStream",
        })
    }
}

/// Check paired status over the endpoint selected by authenticated capability
/// discovery. The WebTransport attempt has a bounded head start before the
/// HTTP/1.1 fallback runs. This facade is intended for one-shot CLI probes.
pub fn check_paired_status(client: NvHttpClient, endpoint: Option<SocketAddr>) -> Result<StatusTransport> {
    if !client.is_pinned() {
        return Err("pair this host with Hestia before running the probe".into());
    }
    let Some(endpoint) = endpoint else {
        return gamestream_status(client).map(|()| StatusTransport::GameStream);
    };

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let status = runtime.block_on(async {
        let connection = paired_connection(&client, endpoint);
        race_status(
            async {
                tokio::time::timeout(WEBTRANSPORT_BUDGET, async {
                    let (transport, url) = connection?;
                    let session = web_transport::Session::from(transport.connect(url).await?);
                    let result = crate::probe(&session).await;
                    session.close(0, "status probe complete");
                    if !result? {
                        return Err("status denied by Hermes".into());
                    }
                    Ok(())
                })
                .await
                .map_err(|_| format!("exceeded {} ms", WEBTRANSPORT_BUDGET.as_millis()))?
            },
            async { tokio::task::spawn_blocking(move || gamestream_status(client)).await? },
        )
        .await
    });
    // The existing HTTPS call may be running when QUIC wins the race.
    runtime.shutdown_background();
    status
}

fn gamestream_status(mut client: NvHttpClient) -> Result<()> {
    if !client.server_info()?.paired {
        return Err("GameStream status reports this client is not paired".into());
    }
    Ok(())
}

async fn race_status(
    webtransport: impl Future<Output = Result<()>>,
    gamestream: impl Future<Output = Result<()>>,
) -> Result<StatusTransport> {
    let mut webtransport = std::pin::pin!(webtransport);
    let mut gamestream = std::pin::pin!(gamestream);

    // A quick QUIC response avoids the extra HTTPS request. A quick error skips
    // the delay. A silent UDP path can hold up HTTPS only for this head start.
    match tokio::time::timeout(GAMESTREAM_DELAY, &mut webtransport).await {
        Ok(Ok(())) => return Ok(StatusTransport::WebTransport),
        Ok(Err(error)) => return finish_gamestream(gamestream.await, error),
        Err(_) => {}
    }

    tokio::select! {
        biased;
        status = &mut webtransport => match status {
            Ok(()) => Ok(StatusTransport::WebTransport),
            Err(error) => finish_gamestream(gamestream.await, error),
        },
        status = &mut gamestream => match status {
            Ok(()) => Ok(StatusTransport::GameStream),
            Err(https_error) => match webtransport.await {
                Ok(()) => Ok(StatusTransport::WebTransport),
                Err(udp_error) => finish_gamestream(Err(https_error), udp_error),
            },
        },
    }
}

fn finish_gamestream(
    status: Result<()>,
    udp_error: Box<dyn std::error::Error + Send + Sync>,
) -> Result<StatusTransport> {
    status.map(|()| StatusTransport::GameStream).map_err(|https_error| {
        format!("WebTransport status failed: {udp_error}; GameStream status failed: {https_error}").into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn ready_webtransport_avoids_the_fallback_call() {
        let result = race_status(ready(Ok(())), async { panic!("unexpected HTTPS call") }).await;
        assert_eq!(result.unwrap(), StatusTransport::WebTransport);
    }

    #[tokio::test]
    async fn fast_webtransport_error_can_use_game_stream() {
        let result = race_status(ready(Err("denied".into())), ready(Ok(()))).await;
        assert_eq!(result.unwrap(), StatusTransport::GameStream);
    }

    #[tokio::test]
    async fn silent_udp_does_not_block_a_successful_https_response() {
        let result = tokio::time::timeout(Duration::from_secs(2), race_status(pending(), ready(Ok(()))))
            .await
            .unwrap();
        assert_eq!(result.unwrap(), StatusTransport::GameStream);
    }

    #[tokio::test]
    async fn https_failure_does_not_end_an_in_flight_webtransport_request() {
        let (finished, wait) = tokio::sync::oneshot::channel();
        let result = race_status(async { Ok(wait.await?) }, async {
            finished.send(()).unwrap();
            Err("HTTPS failed".into())
        })
        .await;
        assert_eq!(result.unwrap(), StatusTransport::WebTransport);
    }

    #[tokio::test]
    async fn reports_both_failures_when_neither_transport_is_ready() {
        let result = race_status(ready(Err("denied".into())), ready(Err("unpaired".into()))).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("WebTransport status failed: denied"));
        assert!(message.contains("GameStream status failed: unpaired"));
    }
}
