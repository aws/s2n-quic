// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Packet keys must seal any strictly increasing packet number sequence, whatever packet number
//! the key seals first.
//!
//! QUIC packet numbers keep counting across 1-RTT key updates and across a Retry, so a new key's
//! first sealed packet number is often non-zero. These tests run against whichever AES-GCM
//! backend is compiled in, so `--features fips` covers AWS-LC's TLS 1.3 AES-GCM encryption,
//! which tracks nonce order internally.

use super::{TLS_AES_128_GCM_SHA256, TLS_AES_256_GCM_SHA384, TLS_CHACHA20_POLY1305_SHA256};
use crate::hkdf;
use s2n_codec::{encoder::scatter, EncoderBuffer};
use s2n_quic_core::crypto::Key;

const SECRET_32: [u8; 32] = [0x42; 32];
const SECRET_48: [u8; 48] = [0x42; 48];
const HEADER: &[u8] = b"header";
const PAYLOAD: &[u8] = b"payload bytes";
const TAG_LEN: usize = 16;

/// First sealed packet numbers to exercise.
const FIRST_PACKET_NUMBERS: &[u64] = &[
    0,
    // the first post-Retry Initial packet
    1,
    2,
    3,
    // a mid-range packet number
    1_000,
    // the first packet after the AES-GCM confidentiality-limit key update
    8_378_609,
    // near the top of the QUIC packet number space
    (1 << 62) - 64,
];

/// Offsets from the first packet number. Includes gaps, since s2n-quic skips packet numbers.
const OFFSETS: &[u64] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 13, 16, 17, 31, 32, 33, 63];

/// Make sure the `fips` feature really runs the AWS-LC FIPS module.
#[cfg(feature = "fips")]
#[test]
fn fips_mode_enabled() {
    aws_lc_rs::try_fips_mode().expect("aws-lc should be in FIPS mode");
}

fn seal<K: Key>(key: &mut K, packet_number: u64) -> Vec<u8> {
    let mut out = vec![0u8; PAYLOAD.len() + TAG_LEN];
    out[..PAYLOAD.len()].copy_from_slice(PAYLOAD);
    {
        let mut encoder = EncoderBuffer::new(&mut out);
        encoder.advance_position(PAYLOAD.len());
        let mut buffer = scatter::Buffer::new(encoder);
        key.encrypt(packet_number, HEADER, &mut buffer)
            .unwrap_or_else(|err| panic!("seal failed at packet number {packet_number}: {err:?}"));
    }
    out
}

fn open<K: Key>(key: &K, packet_number: u64, mut sealed: Vec<u8>) {
    key.decrypt(packet_number, HEADER, &mut sealed)
        .unwrap_or_else(|err| panic!("open failed at packet number {packet_number}: {err:?}"));
    assert_eq!(&sealed[..PAYLOAD.len()], PAYLOAD);
}

/// Seals a strictly increasing sequence starting at `first` with a fresh `sealer`, and checks
/// that an independent `opener` built from the same secret recovers every packet.
fn check_sequence<K: Key>(mut sealer: K, opener: K, first: u64) {
    for offset in OFFSETS {
        let packet_number = first + offset;
        let sealed = seal(&mut sealer, packet_number);
        open(&opener, packet_number, sealed);
    }
}

/// Generates `rejects_non_increasing` for the suites whose backend tracks nonce order. Called with
/// `true` for those, and with `false` for the rest, which get no test.
macro_rules! rejects_non_increasing {
    (true) => {
        /// In FIPS builds the AWS-LC nonce check must still reject a repeated or decreasing
        /// packet number after the first seal.
        #[cfg(feature = "fips")]
        #[test]
        fn rejects_non_increasing() {
            for &first in FIRST_PACKET_NUMBERS {
                let mut key = new_key();
                let next = first + 5;
                let _ = seal(&mut key, next);
                let mut out = vec![0u8; PAYLOAD.len() + TAG_LEN];
                let mut encoder = EncoderBuffer::new(&mut out);
                encoder.advance_position(PAYLOAD.len());
                let mut buffer = scatter::Buffer::new(encoder);
                assert!(
                    key.encrypt(next, HEADER, &mut buffer).is_err(),
                    "repeated packet number {next} was sealed"
                );
                if first > 0 {
                    let mut out = vec![0u8; PAYLOAD.len() + TAG_LEN];
                    let mut encoder = EncoderBuffer::new(&mut out);
                    encoder.advance_position(PAYLOAD.len());
                    let mut buffer = scatter::Buffer::new(encoder);
                    assert!(
                        key.encrypt(first, HEADER, &mut buffer).is_err(),
                        "decreasing packet number {first} was sealed after {next}"
                    );
                }
            }
        }
    };
    (false) => {};
}

macro_rules! sequence_tests {
    ($name:ident, $suite:ident, $digest:expr, $secret:expr, $enforces_order:tt) => {
        mod $name {
            use super::*;

            fn new_key() -> $suite {
                $suite::new(hkdf::Prk::new_less_safe($digest, &$secret)).0
            }

            #[test]
            fn fresh_key() {
                for &first in FIRST_PACKET_NUMBERS {
                    check_sequence(new_key(), new_key(), first);
                }
            }

            /// Keys produced by a 1-RTT key update (RFC 9001 section 6), several generations deep.
            #[test]
            fn updated_key() {
                for &first in FIRST_PACKET_NUMBERS {
                    let (mut sealer, mut opener) = (new_key(), new_key());
                    for _generation in 0..3 {
                        sealer = sealer.update();
                        opener = opener.update();
                        for offset in OFFSETS {
                            let packet_number = first + offset;
                            let sealed = seal(&mut sealer, packet_number);
                            open(&opener, packet_number, sealed);
                        }
                    }
                }
            }

            rejects_non_increasing!($enforces_order);
        }
    };
}

sequence_tests!(
    aes128,
    TLS_AES_128_GCM_SHA256,
    hkdf::HKDF_SHA256,
    SECRET_32,
    true
);
sequence_tests!(
    aes256,
    TLS_AES_256_GCM_SHA384,
    hkdf::HKDF_SHA384,
    SECRET_48,
    true
);
sequence_tests!(
    chacha20,
    TLS_CHACHA20_POLY1305_SHA256,
    hkdf::HKDF_SHA256,
    SECRET_32,
    // CHACHA20_POLY1305 is backed by LessSafeKey in every build, see cipher_suite/ring.rs
    false
);

/// A 1-RTT key asks for a key update once it has sealed more than `key_update_window` packets
/// short of the AES-GCM confidentiality limit of 2^23 packets (RFC 9001 section 6.6).
///
/// This uses the keys the TLS providers hand to the transport and its real packet counter, so
/// it checks where a key update starts without sending the millions of packets that takes.
#[test]
fn one_rtt_key_update_threshold() {
    use crate::{one_rtt::OneRttKey, SecretPair};
    use aws_lc_rs::aead::{AES_128_GCM, AES_256_GCM};
    use s2n_quic_core::crypto::application::limited;

    const AES_GCM_CONFIDENTIALITY_LIMIT: u64 = 1 << 23;

    for (algorithm, digest, secret) in [
        (&AES_128_GCM, hkdf::HKDF_SHA256, &SECRET_32[..]),
        (&AES_256_GCM, hkdf::HKDF_SHA384, &SECRET_48[..]),
    ] {
        let secrets = SecretPair {
            server: hkdf::Prk::new_less_safe(digest, secret),
            client: hkdf::Prk::new_less_safe(digest, secret),
        };
        let (key, _header_key) = OneRttKey::new_server(algorithm, secrets).unwrap();
        assert_eq!(
            key.aead_confidentiality_limit(),
            AES_GCM_CONFIDENTIALITY_LIMIT
        );

        let limits = limited::Limits::default();
        let first_update_packet = AES_GCM_CONFIDENTIALITY_LIMIT - limits.key_update_window;

        let mut key = limited::Key::new(key);
        for _ in 0..first_update_packet {
            key.on_packet_encryption();
        }
        assert!(
            !key.needs_update(&limits),
            "a key update started after only {first_update_packet} packets"
        );

        key.on_packet_encryption();
        assert!(
            key.needs_update(&limits),
            "a key update was not started after {} packets",
            first_update_packet + 1
        );
        assert!(!key.expired());
    }
}
