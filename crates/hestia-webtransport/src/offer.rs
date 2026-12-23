//! Host-issued, single-use offers for media on a paired connection.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hestia_crypto::pairing::random_bytes;

use crate::browser_auth::{PUBLIC_KEY_LEN, server::VerifiedBrowserKey};
use crate::encoded::{EncodedSender, EncodedSource, encoded_channel};

use crate::MediaTicket;
pub(crate) const MAX_CERTIFICATE_BYTES: usize = 16 * 1024;
const OFFER_TTL: Duration = Duration::from_secs(10);
const MAX_OFFERS: usize = 16;

struct PendingOffer<Owner> {
    owner: Owner,
    expires: Instant,
    sender: EncodedSender,
}

/// Shared by a listener and the host launch thread. Each offer is
/// removed on claim, cancellation, expiration, or listener shutdown.
pub struct MediaOffers<Owner = Vec<u8>> {
    pending: Mutex<Option<HashMap<MediaTicket, PendingOffer<Owner>>>>,
}

pub type BrowserMediaOffers = MediaOffers<[u8; PUBLIC_KEY_LEN]>;

impl MediaOffers<Vec<u8>> {
    /// The host supplies the verified launch owner's leaf certificate. This
    /// prepares a source for that launch only and starts no network activity.
    pub fn prepare(&self, certificate: &[u8]) -> io::Result<(MediaTicket, EncodedSource)> {
        if !(1..=MAX_CERTIFICATE_BYTES).contains(&certificate.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid launch certificate length",
            ));
        }
        self.prepare_owned(certificate.to_vec())
    }

    pub(crate) fn claim(&self, ticket: MediaTicket, certificate: &[u8]) -> Option<EncodedSender> {
        self.claim_owned(ticket, certificate)
    }
}

impl Default for BrowserMediaOffers {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserMediaOffers {
    /// Prepare a source after the host authorizes a launch for this enrolled browser key.
    pub fn prepare_browser(&self, public_key: &[u8; PUBLIC_KEY_LEN]) -> io::Result<(MediaTicket, EncodedSource)> {
        if public_key[0] != 0x04 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an uncompressed browser key",
            ));
        }
        self.prepare_owned(*public_key)
    }

    /// Consume an unexpired offer for this proved browser after checking current approval.
    pub fn claim_browser(
        &self,
        ticket: MediaTicket,
        browser: &VerifiedBrowserKey,
        is_approved: impl FnOnce(&[u8; PUBLIC_KEY_LEN]) -> bool,
    ) -> Option<EncodedSender> {
        let key = browser.as_bytes();
        if !is_approved(key) {
            return None;
        }
        self.claim_owned(ticket, key)
    }
}

impl<Owner> MediaOffers<Owner> {
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(Some(HashMap::new())),
        }
    }

    fn prepare_owned(&self, owner: Owner) -> io::Result<(MediaTicket, EncodedSource)> {
        let now = Instant::now();
        self.expire(now);
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = pending
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        if pending.len() >= MAX_OFFERS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many pending media offers",
            ));
        }
        loop {
            let ticket = MediaTicket::from_bytes(random_bytes());
            if let Entry::Vacant(entry) = pending.entry(ticket) {
                let (source, sender) = encoded_channel();
                entry.insert(PendingOffer {
                    owner,
                    expires: now + OFFER_TTL,
                    sender,
                });
                return Ok((ticket, source));
            }
        }
    }

    /// Cancel a pending offer, for example when the host cancels the launch.
    pub fn cancel(&self, ticket: MediaTicket) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = pending.as_mut().and_then(|pending| pending.remove(&ticket));
        // Releasing an admitted foreign buffer can call host code.
        drop(pending);
        removed.is_some()
    }

    fn claim_owned<Q: PartialEq + ?Sized>(&self, ticket: MediaTicket, owner: &Q) -> Option<EncodedSender>
    where
        Owner: Borrow<Q>,
    {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = pending.as_mut()?;
        let offer = pending.get(&ticket)?;
        if offer.expires <= Instant::now() || offer.owner.borrow() != owner {
            return None;
        }
        pending.remove(&ticket).map(|offer| offer.sender)
    }

    pub(crate) fn expire(&self, now: Instant) {
        let retired = {
            let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(pending) = pending.as_mut() else { return };
            pending.extract_if(|_, offer| offer.expires <= now).collect::<Vec<_>>()
        };
        drop(retired);
    }

    pub(crate) fn close(&self) {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoded::EnqueueError;

    fn verified_browser() -> VerifiedBrowserKey {
        use crate::browser_auth::server::BrowserChallenge;
        use ring::{
            rand::SystemRandom,
            signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
        };

        let random = SystemRandom::new();
        let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, document.as_ref(), &random).unwrap();
        let challenge = BrowserChallenge::issue(&[4; 32]).unwrap();
        let signature = key.sign(&random, challenge.as_bytes()).unwrap();
        challenge
            .verify_key(key.public_key().as_ref().try_into().unwrap(), signature.as_ref())
            .unwrap()
    }

    #[test]
    fn a_browser_ticket_stays_available_until_claimed_by_its_approved_owner() {
        let offers = BrowserMediaOffers::default();
        let owner = verified_browser();
        let other = verified_browser();
        let (ticket, _source) = offers.prepare_browser(owner.as_bytes()).unwrap();

        assert!(offers.claim_browser(ticket, &owner, |_| false).is_none());
        assert!(offers.claim_browser(ticket, &other, |_| true).is_none());
        assert!(
            offers
                .claim_browser(ticket, &owner, |key| key == owner.as_bytes())
                .is_some()
        );
        assert!(offers.claim_browser(ticket, &owner, |_| true).is_none());
    }

    #[test]
    fn expired_offers_close_sources_and_return_capacity() {
        let offers = MediaOffers::<Vec<u8>>::new();
        let pending: Vec<_> = (0..MAX_OFFERS).map(|_| offers.prepare(b"owner").unwrap()).collect();
        assert!(matches!(offers.prepare(b"owner"), Err(err) if err.kind() == io::ErrorKind::WouldBlock));
        offers.expire(Instant::now() + OFFER_TTL);
        for (ticket, source) in pending {
            assert!(offers.claim(ticket, b"owner").is_none());
            assert_eq!(source.try_opus(0, 0, [1]), Err(EnqueueError::Closed));
        }
        assert!(offers.prepare(b"owner").is_ok());
    }
}
