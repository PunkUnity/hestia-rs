//! Browser proof of possession for a key approved by the host.

use std::io;

use web_transport::{SendStream, Session};

use crate::{Result, read_bounded_message, send_message};

const CHALLENGE_PREFIX: &[u8] = b"hestia/browser/auth/v1\0";
pub const CERTIFICATE_HASH_LEN: usize = 32;
const NONCE_OFFSET: usize = CHALLENGE_PREFIX.len() + CERTIFICATE_HASH_LEN;
pub const CHALLENGE_LEN: usize = NONCE_OFFSET + 32;
pub const SIGNATURE_LEN: usize = 64;
pub const PUBLIC_KEY_LEN: usize = 65;

/// Identify the approved key and receive the host's fresh challenge.
pub async fn begin(
    session: &Session,
    public_key: &[u8; PUBLIC_KEY_LEN],
    certificate_hash: &[u8; CERTIFICATE_HASH_LEN],
) -> Result<(SendStream, [u8; CHALLENGE_LEN])> {
    send_message(session.open_uni().await?, public_key).await?;
    let (outgoing, incoming) = session.accept_bi().await?;
    let challenge = read_bounded_message(incoming, CHALLENGE_LEN).await?;
    let challenge: [u8; CHALLENGE_LEN] = challenge.try_into().map_err(|_| invalid_challenge())?;
    if !challenge_matches_pin(&challenge, certificate_hash) {
        return Err(invalid_challenge().into());
    }
    Ok((outgoing, challenge))
}

fn challenge_matches_pin(challenge: &[u8; CHALLENGE_LEN], certificate_hash: &[u8; CERTIFICATE_HASH_LEN]) -> bool {
    challenge.starts_with(CHALLENGE_PREFIX) && challenge[CHALLENGE_PREFIX.len()..NONCE_OFFSET] == *certificate_hash
}

fn invalid_challenge() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid browser authentication challenge")
}

pub async fn respond(stream: SendStream, signature: &[u8; SIGNATURE_LEN]) -> Result<()> {
    send_message(stream, signature).await
}

#[cfg(not(target_arch = "wasm32"))]
pub mod server {
    use std::error::Error;
    use std::net::SocketAddr;
    use std::time::Duration;

    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use tokio::time::timeout;
    use web_transport::Session;
    use web_transport::quinn::{
        Request,
        http::{HeaderMap, StatusCode, header::ORIGIN},
    };

    use super::{CERTIFICATE_HASH_LEN, CHALLENGE_LEN, CHALLENGE_PREFIX, NONCE_OFFSET, PUBLIC_KEY_LEN, SIGNATURE_LEN};
    use crate::{read_bounded_message, send_message, serve_status};

    const DEADLINE: Duration = Duration::from_secs(2);
    const CLOSE_GRACE: Duration = Duration::from_millis(500);
    type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

    /// A browser key whose holder answered a fresh host challenge.
    pub struct VerifiedBrowserKey([u8; PUBLIC_KEY_LEN]);

    impl VerifiedBrowserKey {
        pub fn as_bytes(&self) -> &[u8; PUBLIC_KEY_LEN] {
            &self.0
        }
    }

    /// A fresh pairing challenge bound to the browser endpoint's TLS certificate.
    pub struct BrowserChallenge([u8; CHALLENGE_LEN]);

    impl BrowserChallenge {
        pub fn issue(certificate_hash: &[u8; CERTIFICATE_HASH_LEN]) -> Result<Self> {
            let mut challenge = [0; CHALLENGE_LEN];
            challenge[..CHALLENGE_PREFIX.len()].copy_from_slice(CHALLENGE_PREFIX);
            challenge[CHALLENGE_PREFIX.len()..NONCE_OFFSET].copy_from_slice(certificate_hash);
            SystemRandom::new()
                .fill(&mut challenge[NONCE_OFFSET..])
                .map_err(|_| "browser challenge randomness unavailable")?;
            Ok(Self(challenge))
        }

        pub fn as_bytes(&self) -> &[u8; CHALLENGE_LEN] {
            &self.0
        }

        /// Verify proof of possession. The listener still checks key enrollment.
        pub fn verify_key(&self, key: &[u8; PUBLIC_KEY_LEN], signature: &[u8]) -> Option<VerifiedBrowserKey> {
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key)
                .verify(&self.0, signature)
                .ok()
                .map(|()| VerifiedBrowserKey(*key))
        }
    }

    /// A browser session with a verified, currently approved key.
    pub struct ApprovedBrowser {
        session: Session,
        pub(crate) key: VerifiedBrowserKey,
        pub(crate) connection: quinn::Connection,
        pub(crate) native: web_transport::quinn::Session,
    }

    impl ApprovedBrowser {
        pub fn session(&self) -> &Session {
            &self.session
        }

        /// Recheck current approval and the current route before a new operation.
        pub fn is_authorized(&self, authorize: impl FnOnce(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool) -> bool {
            authorize(self.key.as_bytes(), self.connection.remote_address())
        }
    }

    pub(crate) fn origin_allowed(headers: &HeaderMap, expected_origin: &str) -> bool {
        if expected_origin.is_empty() || expected_origin == "null" {
            return false;
        }
        let origins = headers.get_all(ORIGIN);
        let mut values = origins.iter();
        values
            .next()
            .is_some_and(|origin| origin.as_bytes() == expected_origin.as_bytes())
            && values.next().is_none()
    }

    /// Run on a dedicated browser listener. The caller owns listener admission,
    /// the short-lived TLS identity, and explicit, revocable key enrollment.
    pub async fn accept(
        request: Request,
        path: &str,
        expected_origin: &str,
        certificate_hash: &[u8; CERTIFICATE_HASH_LEN],
        authorize: impl FnOnce(&[u8; PUBLIC_KEY_LEN], SocketAddr) -> bool,
    ) -> Result<Option<ApprovedBrowser>> {
        if request.url.path() != path || request.url.query().is_some() {
            timeout(DEADLINE, request.reject(StatusCode::NOT_FOUND)).await??;
            return Ok(None);
        }
        if !origin_allowed(&request.headers, expected_origin) {
            timeout(DEADLINE, request.reject(StatusCode::FORBIDDEN)).await??;
            return Ok(None);
        }
        let connection = request.conn().clone();
        let native = timeout(DEADLINE, request.ok()).await??;
        let session = Session::from(native.clone());
        let proved_key = timeout(DEADLINE, verify(&session, certificate_hash)).await??;
        if let Some(key) = proved_key.filter(|key| authorize(key.as_bytes(), connection.remote_address())) {
            return Ok(Some(ApprovedBrowser {
                session,
                key,
                connection,
                native,
            }));
        }
        let _ = timeout(DEADLINE, serve_status(&session, || false)).await;
        let _ = timeout(CLOSE_GRACE, session.closed()).await;
        session.close(1, "browser authorization denied");
        Ok(None)
    }

    async fn verify(
        session: &Session,
        certificate_hash: &[u8; CERTIFICATE_HASH_LEN],
    ) -> Result<Option<VerifiedBrowserKey>> {
        let key = read_bounded_message(session.accept_uni().await?, PUBLIC_KEY_LEN).await?;
        let Ok(key) = <[u8; PUBLIC_KEY_LEN]>::try_from(key) else {
            return Ok(None);
        };
        let challenge = BrowserChallenge::issue(certificate_hash)?;
        let (outgoing, incoming) = session.open_bi().await?;
        send_message(outgoing, challenge.as_bytes()).await?;
        let signature = read_bounded_message(incoming, SIGNATURE_LEN).await?;
        Ok(challenge.verify_key(&key, &signature))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use web_transport::quinn::http::HeaderValue;

        #[test]
        fn issued_challenge_accepts_its_own_proof_and_rejects_replay() {
            use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

            let random = SystemRandom::new();
            let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
            let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, document.as_ref(), &random).unwrap();
            let public_key = key.public_key().as_ref().try_into().unwrap();
            let pin = [7; CERTIFICATE_HASH_LEN];
            let first = BrowserChallenge::issue(&pin).unwrap();
            let second = BrowserChallenge::issue(&pin).unwrap();
            assert!(super::super::challenge_matches_pin(first.as_bytes(), &pin));
            let proof = key.sign(&random, first.as_bytes()).unwrap();
            assert!(first.verify_key(public_key, proof.as_ref()).is_some());
            assert!(second.verify_key(public_key, proof.as_ref()).is_none());
        }

        #[test]
        fn requires_one_exact_approved_origin() {
            let origin = "https://client.example";
            let mut headers = HeaderMap::new();
            assert!(!origin_allowed(&headers, origin));
            headers.insert(ORIGIN, HeaderValue::from_static(origin));
            assert!(origin_allowed(&headers, origin));
            assert!(!origin_allowed(&headers, "https://other.example"));
            headers.append(ORIGIN, HeaderValue::from_static(origin));
            assert!(!origin_allowed(&headers, origin));
            headers.insert(ORIGIN, HeaderValue::from_static("null"));
            assert!(!origin_allowed(&headers, "null"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_challenge_must_match_the_tls_pin() {
        let pin = [1; CERTIFICATE_HASH_LEN];
        let mut challenge = [0; CHALLENGE_LEN];
        challenge[..CHALLENGE_PREFIX.len()].copy_from_slice(CHALLENGE_PREFIX);
        challenge[CHALLENGE_PREFIX.len()..NONCE_OFFSET].copy_from_slice(&pin);
        assert!(challenge_matches_pin(&challenge, &pin));
        assert!(!challenge_matches_pin(&challenge, &[2; CERTIFICATE_HASH_LEN]));
        challenge[0] = 0;
        assert!(!challenge_matches_pin(&challenge, &pin));
    }
}
