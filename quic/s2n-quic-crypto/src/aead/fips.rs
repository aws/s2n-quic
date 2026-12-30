// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    aead::{Aead, Result},
    aws_lc_aead::{
        self, Aad, Nonce, TlsProtocolId, TlsRecordOpeningKey, TlsRecordSealingKey, MAX_TAG_LEN,
        NONCE_LEN,
    },
};
use s2n_quic_core::crypto::{packet_protection::Error, scatter};

/// Encryption keys backed by FIPS certified cryptography.
///
/// FipsKey is backed by [`TlsRecordSealingKey`], which enforces that nonces used with `seal_*`
/// operations are unique.
pub struct FipsKey {
    opener: TlsRecordOpeningKey,
    sealer: TlsRecordSealingKey,
    /// Set once priming is done, see [`Self::prime`]. For packet number 0 there is nothing to
    /// prime, and the first real seal fixes the nonce mask.
    primed: bool,
}

impl FipsKey {
    #[inline]
    pub fn new(algorithm: &'static aws_lc_aead::Algorithm, key_bytes: &[u8]) -> Result<Self> {
        let opener = TlsRecordOpeningKey::new(algorithm, TlsProtocolId::TLS13, key_bytes)
            .expect("key size verified");
        let sealer = TlsRecordSealingKey::new(algorithm, TlsProtocolId::TLS13, key_bytes)
            .expect("key size verified");
        Ok(FipsKey {
            opener,
            sealer,
            primed: false,
        })
    }

    /// Makes the first seal at a non-zero `packet_number` safe. Does nothing after the first call.
    ///
    /// AWS-LC's TLS 1.3 AES-GCM requires the first nonce it seals to be for sequence number 0.
    /// It learns its nonce mask from that nonce, then requires `low64(nonce) ^ mask` to strictly
    /// increase. QUIC packet numbers do not restart after a key update or Retry, so a key whose
    /// first packet number `P0` is not 0 would be checked as `packet_number ^ P0`, and valid
    /// packets would be rejected.
    ///
    /// So when `P0 != 0`, seal one empty payload with the packet number 0 nonce (`nonce_zero`,
    /// equal to the IV) and discard it. The mask becomes the IV, and AWS-LC checks the real
    /// packet number. Packet number 0 is never used for a real packet under this key.
    #[inline]
    pub fn prime(
        &mut self,
        packet_number: u64,
        nonce_zero: impl FnOnce() -> [u8; NONCE_LEN],
    ) -> Result {
        if self.primed {
            return Ok(());
        }

        // when the first packet number is 0, the first real seal fixes the mask to low64(iv)
        if packet_number != 0 {
            let nonce = Nonce::assume_unique_for_key(nonce_zero());
            // the ciphertext and tag are discarded; only the sealer's nonce state matters
            let _tag = self
                .sealer
                .seal_in_place_separate_tag(nonce, Aad::empty(), &mut [])
                .map_err(|_| Error::INTERNAL_ERROR)?;
        }

        self.primed = true;

        Ok(())
    }
}

impl Aead for FipsKey {
    type Nonce = [u8; NONCE_LEN];
    type Tag = [u8; MAX_TAG_LEN];

    #[inline]
    fn encrypt(
        &mut self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        payload: &mut scatter::Buffer,
    ) -> Result {
        use s2n_codec::Encoder;

        let nonce = Nonce::assume_unique_for_key(*nonce);
        let aad = Aad::from(aad);

        let buffer = payload.flatten();

        let tag = {
            let (input, _) = buffer.split_mut();

            self.sealer
                .seal_in_place_separate_tag(nonce, aad, input)
                .map_err(|_| Error::INTERNAL_ERROR)?
        };

        buffer.write_slice(tag.as_ref());

        Ok(())
    }

    #[inline]
    fn decrypt(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        input: &mut [u8],
        tag: &[u8; MAX_TAG_LEN],
    ) -> Result {
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let aad = Aad::from(aad);
        let input = unsafe {
            // ring requires that the input and tag be passed as a single slice
            // so we extend the input slice here.
            // This is only safe if they are contiguous
            debug_assert_eq!(
                if input.is_empty() {
                    (*input).as_ptr()
                } else {
                    (&input[input.len() - 1] as *const u8).add(1)
                },
                (*tag).as_ptr()
            );
            let ptr = input.as_mut_ptr();
            let len = input.len() + MAX_TAG_LEN;
            core::slice::from_raw_parts_mut(ptr, len)
        };
        self.opener
            .open_in_place(nonce, aad, input)
            .map_err(|_| Error::DECRYPT_ERROR)?;
        Ok(())
    }
}
