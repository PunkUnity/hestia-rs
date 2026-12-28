use aes_gcm::{aead::AeadInPlace, Aes128Gcm, KeyInit};
use ring::aead::{Aad, LessSafeKey, Nonce, Tag, UnboundKey, AES_128_GCM};
use std::time::Instant;
fn main() {
    let key = [7u8; 16];
    let old = Aes128Gcm::new((&key).into());
    let new = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).unwrap());
    // Both must give the same bytes and read each other's packets.
    for len in 0..2100usize {
        let iv = [(len % 251) as u8; 12];
        let plain: Vec<u8> = (0..len).map(|i| (i * 31 + len) as u8).collect();
        let (mut a, mut b) = (plain.clone(), plain.clone());
        let ta = old.encrypt_in_place_detached((&iv).into(), b"", &mut a).unwrap();
        let tb = new.seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut b).unwrap();
        assert_eq!((&a, &ta[..]), (&b, tb.as_ref()));
        new.open_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), Tag::try_from(&ta[..]).unwrap(), &mut a, 0..).unwrap();
        old.decrypt_in_place_detached((&iv).into(), b"", &mut b, tb.as_ref().into()).unwrap();
        assert!(a == plain && b == plain);
        let mut bad = ta; bad[len % 16] ^= 1;
        let mut c = plain.clone(); c.push(0); c.pop();
        assert!(new.open_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), Tag::try_from(&bad[..]).unwrap(), &mut c, 0..).is_err());
    }
    println!("same bytes for 2100 lengths, wrong tags refused");
    let iv = [3u8; 12]; let n = 40_000;
    let mut sealed = vec![9u8; 1408];
    let tag = old.encrypt_in_place_detached((&iv).into(), b"", &mut sealed).unwrap();
    for _ in 0..3 {
        let mut buf = sealed.clone();
        let t = Instant::now();
        for _ in 0..n { buf.copy_from_slice(&sealed); old.decrypt_in_place_detached((&iv).into(), b"", &mut buf, &tag).unwrap(); }
        let o = t.elapsed().as_nanos() as f64 / n as f64;
        let t = Instant::now();
        for _ in 0..n { buf.copy_from_slice(&sealed); new.open_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), Tag::try_from(&tag[..]).unwrap(), &mut buf, 0..).unwrap(); }
        let r = t.elapsed().as_nanos() as f64 / n as f64;
        println!("1408-byte packet: aes-gcm {o:.0} ns ({:.0} MB/s), ring {r:.0} ns ({:.0} MB/s)", 1408e3 / o, 1408e3 / r);
    }
}
