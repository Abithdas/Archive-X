//! AES-256-GCM over a stream, in blocks, with a single tag at the end: the same bytes `aes_gcm` produces for the whole message at once,
//! and the same as Python's `cryptography` GCM encryptor fed 1 MiB at a time (the `.axbackup` container). `aes_gcm` itself only works on
//! a buffer that holds the whole message, which for a backup of a 6 GB database means 6 GB of memory.
//!
//! GCM with a 96-bit nonce: `J0 = nonce ‖ 00000001`; the keystream is AES-CTR (32-bit big-endian counter) starting at `J0 + 1`; the tag is
//! `GHASH_H(ciphertext, zero padded ‖ len(A)·8 ‖ len(C)·8) ⊕ AES_K(J0)` with `H = AES_K(0¹²⁸)`. No associated data is used here.

use aes::cipher::{BlockEncrypt, KeyInit, KeyIvInit, StreamCipher, StreamCipherSeek};
use aes::{Aes256, Block};
use ghash::universal_hash::UniversalHash;
use ghash::GHash;

type Ctr = ctr::Ctr32BE<Aes256>;

pub struct Gcm {
    ctr: Ctr,
    ghash: GHash,
    ek_j0: [u8; 16],
    /// Ciphertext bytes not yet a whole 16-byte block (GHASH works on whole blocks).
    pending: Vec<u8>,
    len: u64,
}

impl Gcm {
    pub fn new(key: &[u8; 32], nonce: &[u8; 12]) -> Gcm {
        // H = AES_K(0¹²⁸), the GHASH key.
        let mut h = Block::default();
        Aes256::new(key.into()).encrypt_block(&mut h);
        // The counter stream starts at nonce ‖ 00000000; skipping its first block puts it at J0 = nonce ‖ 00000001, the start GCM fixes for a
        // 96-bit nonce. Its next block is AES_K(J0), which masks the tag; the data uses the rest, from J0 + 1.
        let mut iv = Block::default();
        iv[..12].copy_from_slice(nonce);
        let mut ctr = Ctr::new(key.into(), &iv);
        ctr.seek(16u64);
        let mut ek_j0 = Block::default();
        ctr.apply_keystream(&mut ek_j0);
        Gcm { ctr, ghash: GHash::new(&h), ek_j0: ek_j0.into(), pending: Vec::with_capacity(16), len: 0 }
    }

    fn hash(&mut self, cipher_text: &[u8]) {
        self.len += cipher_text.len() as u64;
        let mut data = cipher_text;
        if !self.pending.is_empty() {
            let take = (16 - self.pending.len()).min(data.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.pending.len() < 16 {
                return;
            }
            let block = ghash::Block::clone_from_slice(&self.pending);
            self.ghash.update(&[block]);
            self.pending.clear();
        }
        let whole = data.len() / 16 * 16;
        if whole > 0 {
            self.ghash.update_padded(&data[..whole]);
        }
        self.pending.extend_from_slice(&data[whole..]);
    }

    /// Encrypt `buf` in place (any length; the next call continues the stream).
    pub fn encrypt(&mut self, buf: &mut [u8]) {
        self.ctr.apply_keystream(buf);
        self.hash(buf);
    }

    /// Decrypt `buf` in place. Nothing decrypted may be trusted before `verify` succeeds.
    pub fn decrypt(&mut self, buf: &mut [u8]) {
        self.hash(buf);
        self.ctr.apply_keystream(buf);
    }

    pub fn tag(mut self) -> [u8; 16] {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.ghash.update_padded(&rest);
        }
        let mut lens = [0u8; 16];
        lens[8..].copy_from_slice(&(self.len * 8).to_be_bytes());
        self.ghash.update(&[lens.into()]);
        let mut out: [u8; 16] = self.ghash.finalize().into();
        for (o, k) in out.iter_mut().zip(self.ek_j0) {
            *o ^= k;
        }
        out
    }

    /// Constant-time comparison of the computed tag with `expected`.
    pub fn verify(self, expected: &[u8]) -> bool {
        let got = self.tag();
        expected.len() == 16 && got.iter().zip(expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::AeadInPlace;
    use aes_gcm::{Aes256Gcm, Nonce};

    /// A fresh key and nonce from the OS for each test: the check is against `aes_gcm`, so no fixed value is needed.
    fn key_and_nonce() -> ([u8; 32], [u8; 12]) {
        let mut key = [0u8; 32];
        let mut nonce = [0u8; 12];
        getrandom::getrandom(&mut key).unwrap();
        getrandom::getrandom(&mut nonce).unwrap();
        (key, nonce)
    }

    fn reference(key: &[u8; 32], nonce: &[u8; 12], data: &[u8]) -> (Vec<u8>, [u8; 16]) {
        let mut buf = data.to_vec();
        let tag = Aes256Gcm::new_from_slice(key).unwrap().encrypt_in_place_detached(Nonce::from_slice(nonce), b"", &mut buf).unwrap();
        (buf, tag.into())
    }

    #[test]
    fn matches_the_whole_message_cipher_for_every_length_and_split() {
        let (key, nonce) = key_and_nonce();
        for len in [0usize, 1, 15, 16, 17, 31, 32, 33, 1000, 65_537] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let (want, want_tag) = reference(&key, &nonce, &data);
            for split in [1usize, 5, 16, 17, 4096] {
                let mut g = Gcm::new(&key, &nonce);
                let mut out = data.clone();
                for chunk in out.chunks_mut(split) {
                    g.encrypt(chunk);
                }
                assert_eq!(out, want, "len {len} split {split}");
                assert_eq!(g.tag(), want_tag, "len {len} split {split}");
                let mut d = Gcm::new(&key, &nonce);
                let mut back = out.clone();
                for chunk in back.chunks_mut(split) {
                    d.decrypt(chunk);
                }
                assert_eq!(back, data);
                assert!(d.verify(&want_tag));
            }
        }
    }

    #[test]
    fn a_changed_byte_or_tag_is_refused() {
        let (key, nonce) = key_and_nonce();
        let (mut ct, tag) = reference(&key, &nonce, b"some backup bytes here");
        let mut d = Gcm::new(&key, &nonce);
        d.decrypt(&mut ct.clone());
        let mut bad = tag;
        bad[0] ^= 1;
        assert!(!d.verify(&bad));
        ct[3] ^= 1;
        let mut d = Gcm::new(&key, &nonce);
        d.decrypt(&mut ct);
        assert!(!d.verify(&tag));
    }
}
