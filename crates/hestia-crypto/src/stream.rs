//! Symmetric crypto used by the streaming protocol. All of it is keyed with
//! the 16-byte `rikey` sent in `/launch`:
//!
//! * AES-128-GCM with 12-byte IVs for encrypted RTSP, the control stream and
//!   (optionally) video packets;
//! * AES-128-CBC with PKCS#7 padding for (optional) audio packets.

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, Tag, UnboundKey};

pub const GCM_TAG_LEN: usize = 16;

/// Encrypts `plaintext`, returning `(ciphertext, tag)`. `iv` must be 12 bytes.
pub fn gcm_encrypt(key: &[u8; 16], iv: &[u8; 12], plaintext: &[u8]) -> (Vec<u8>, [u8; GCM_TAG_LEN]) {
    let mut buf = plaintext.to_vec();
    let tag = gcm_session(key)
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(*iv), Aad::empty(), &mut buf)
        .expect("AES-GCM encryption of an in-memory buffer cannot fail");
    let mut tag_bytes = [0u8; GCM_TAG_LEN];
    tag_bytes.copy_from_slice(tag.as_ref());
    (buf, tag_bytes)
}

/// A keyed cipher, so the AES key schedule is paid once per stream instead of
/// once per packet. ring picks the CPU's AES instructions at run time, on ARM
/// as well as on x86.
pub type GcmSession = LessSafeKey;

pub fn gcm_session(key: &[u8; 16]) -> GcmSession {
    LessSafeKey::new(UnboundKey::new(&AES_128_GCM, key).expect("the key has AES-128's length"))
}

/// Decrypts `ciphertext` in place. On `None` the tag did not match and the
/// buffer holds unusable bytes, so the caller must not read it again.
pub fn gcm_decrypt_in_place(cipher: &GcmSession, iv: &[u8; 12], ciphertext: &mut [u8], tag: &[u8]) -> Option<()> {
    let tag = Tag::try_from(tag).ok()?;
    let nonce = Nonce::assume_unique_for_key(*iv);
    cipher
        .open_in_place_separate_tag(nonce, Aad::empty(), tag, ciphertext, 0..)
        .ok()
        .map(|_| ())
}

/// Decrypts and authenticates; `None` if the tag doesn't match.
pub fn gcm_decrypt(key: &[u8; 16], iv: &[u8; 12], ciphertext: &[u8], tag: &[u8]) -> Option<Vec<u8>> {
    let mut buf = ciphertext.to_vec();
    gcm_decrypt_in_place(&gcm_session(key), iv, &mut buf, tag)?;
    Some(buf)
}

/// AES-128-CBC encryption with PKCS#7 padding.
pub fn cbc_encrypt_pkcs7(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let pad = 16 - plaintext.len() % 16;
    let mut out = plaintext.to_vec();
    out.resize(plaintext.len() + pad, pad as u8);
    let mut prev = *iv;
    for block in out.chunks_exact_mut(16) {
        for (b, p) in block.iter_mut().zip(prev.iter()) {
            *b ^= p;
        }
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
        prev.copy_from_slice(block);
    }
    out
}

/// AES-128-CBC decryption with PKCS#7 padding removal.
pub fn cbc_decrypt_pkcs7(key: &[u8; 16], iv: &[u8; 16], ciphertext: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(ciphertext.len());
    cbc_decrypt_pkcs7_into(key, iv, ciphertext, &mut out)?;
    Some(out)
}

/// The same, writing into a buffer the caller owns so the audio path can
/// reuse one per packet instead of allocating one per packet. `out` is
/// cleared first.
pub fn cbc_decrypt_pkcs7_into(key: &[u8; 16], iv: &[u8; 16], ciphertext: &[u8], out: &mut Vec<u8>) -> Option<()> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return None;
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    out.clear();
    out.extend_from_slice(ciphertext);
    let mut prev = *iv;
    for block in out.chunks_exact_mut(16) {
        let mut this = [0u8; 16];
        this.copy_from_slice(block);
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
        for (b, p) in block.iter_mut().zip(prev.iter()) {
            *b ^= p;
        }
        prev = this;
    }
    let pad = *out.last()? as usize;
    if pad == 0 || pad > 16 || out[out.len() - pad..].iter().any(|&b| b as usize != pad) {
        return None;
    }
    out.truncate(out.len() - pad);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;

    #[test]
    fn gcm_known_answer() {
        // NIST GCM test case 2: zero key, zero IV, one zero block.
        let (ct, tag) = gcm_encrypt(&[0; 16], &[0; 12], &[0; 16]);
        assert_eq!(hex::encode(&ct), "0388dace60b6a392f328c2b971b2fe78");
        assert_eq!(hex::encode(&tag), "ab6e47d42cec13bdf53a67b21257bddf");
        assert_eq!(gcm_decrypt(&[0; 16], &[0; 12], &ct, &tag).unwrap(), vec![0; 16]);
        let mut bad = tag;
        bad[0] ^= 1;
        assert!(gcm_decrypt(&[0; 16], &[0; 12], &ct, &bad).is_none());
        assert!(gcm_decrypt(&[0; 16], &[0; 12], &ct, &tag[..15]).is_none());
    }

    #[test]
    fn gcm_known_answer_for_several_blocks() {
        // NIST GCM test case 3.
        let bytes = |hex: &str| hex::decode(hex).unwrap();
        let key: [u8; 16] = bytes("feffe9928665731c6d6a8f9467308308").try_into().unwrap();
        let iv: [u8; 12] = bytes("cafebabefacedbaddecaf888").try_into().unwrap();
        let plain = bytes(concat!(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
            "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255"
        ));
        let (ct, tag) = gcm_encrypt(&key, &iv, &plain);
        assert_eq!(
            hex::encode(&ct),
            concat!(
                "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e",
                "21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985"
            )
        );
        assert_eq!(hex::encode(&tag), "4d5c2af327cd64a62cf35abd2ba6fab4");
        assert_eq!(gcm_decrypt(&key, &iv, &ct, &tag).unwrap(), plain);
    }

    #[test]
    fn cbc_known_answer() {
        // Generated with: printf 'hestia audio packet!' | openssl enc -aes-128-cbc -K <key> -iv <iv>
        let key: [u8; 16] = hex::decode("2b7e151628aed2a6abf7158809cf4f3c")
            .unwrap()
            .try_into()
            .unwrap();
        let iv: [u8; 16] = hex::decode("000102030405060708090a0b0c0d0e0f")
            .unwrap()
            .try_into()
            .unwrap();
        let ct = hex::decode("5ab83a45f251caa6c70ba71254369f5c2f8d4ea8e1905dff8fa05c4e583d7e7a").unwrap();
        assert_eq!(cbc_decrypt_pkcs7(&key, &iv, &ct).unwrap(), b"hestia audio packet!");
        assert_eq!(cbc_encrypt_pkcs7(&key, &iv, b"hestia audio packet!"), ct);
        // A whole number of blocks gets a block of padding.
        let whole = cbc_encrypt_pkcs7(&key, &iv, &[7; 32]);
        assert_eq!(whole.len(), 48);
        assert_eq!(cbc_decrypt_pkcs7(&key, &iv, &whole).unwrap(), [7; 32]);
        // NIST SP 800-38A F.2.2 first block decrypts to a non-PKCS#7 plaintext.
        let nist = hex::decode("7649abac8119b246cee98e9b12e9197d").unwrap();
        assert!(cbc_decrypt_pkcs7(&key, &iv, &nist).is_none());
        assert!(cbc_decrypt_pkcs7(&key, &iv, &[0; 15]).is_none());
    }
}
