//! Fixed-size records used by the loopback media fixture.

use std::io;

use web_transport::{RecvStream, SendStream};

type Result<T> = std::result::Result<T, hestia_webtransport::Error>;

pub async fn send(mut stream: SendStream, mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        let written = stream.write(bytes).await?;
        if written == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        bytes = &bytes[written..];
    }
    stream.finish()?;
    Ok(())
}

pub async fn receive<const N: usize>(mut stream: RecvStream) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    let mut offset = 0;
    while let Some(chunk) = stream.read(N - offset + 1).await? {
        if chunk.len() > N - offset {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "fixture record too long").into());
        }
        bytes[offset..offset + chunk.len()].copy_from_slice(&chunk);
        offset += chunk.len();
    }
    if offset != N {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(bytes)
}
