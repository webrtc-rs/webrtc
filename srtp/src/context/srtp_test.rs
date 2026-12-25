use bytes::Bytes;
use lazy_static::lazy_static;
use util::marshal::*;

use super::*;

struct RTPTestCase {
    sequence_number: u16,
    encrypted: Bytes,
}

lazy_static! {
    static ref RTP_TEST_CASE_DECRYPTED: Bytes = Bytes::from_static(&[0x00, 0x01, 0x02, 0x03, 0x04, 0x05]);
    static ref RTP_TEST_CASES: Vec<RTPTestCase> = vec![
        RTPTestCase {
            sequence_number: 5000,
            encrypted: Bytes::from_static(&[
                0x6d, 0xd3, 0x7e, 0xd5, 0x99, 0xb7, 0x2d, 0x28, 0xb1, 0xf3, 0xa1, 0xf0, 0xc, 0xfb,
                0xfd, 0x8
            ]),
        },
        RTPTestCase {
            sequence_number: 5001,
            encrypted: Bytes::from_static(&[
                0xda, 0x47, 0xb, 0x2a, 0x74, 0x53, 0x65, 0xbd, 0x2f, 0xeb, 0xdc, 0x4b, 0x6d, 0x23,
                0xf3, 0xde
            ]),
        },
        RTPTestCase {
            sequence_number: 5002,
            encrypted: Bytes::from_static(&[
                0x6e, 0xa7, 0x69, 0x8d, 0x24, 0x6d, 0xdc, 0xbf, 0xec, 0x2, 0x1c, 0xd1, 0x60, 0x76,
                0xc1, 0x0e
            ]),
        },
        RTPTestCase {
            sequence_number: 5003,
            encrypted: Bytes::from_static(&[
                0x24, 0x7e, 0x96, 0xc8, 0x7d, 0x33, 0xa2, 0x92, 0x8d, 0x13, 0x8d, 0xe0, 0x76, 0x9f,
                0x08, 0xdc
            ]),
        },
        RTPTestCase {
            sequence_number: 5004,
            encrypted: Bytes::from_static(&[
                0x75, 0x43, 0x28, 0xe4, 0x3a, 0x77, 0x59, 0x9b, 0x2e, 0xdf, 0x7b, 0x12, 0x68, 0x0b,
                0x57, 0x49
            ]),
        },
        RTPTestCase{
            sequence_number: 65535, // upper boundary
            encrypted: Bytes::from_static(&[
                0xaf, 0xf7, 0xc2, 0x70, 0x37, 0x20, 0x83, 0x9c, 0x2c, 0x63, 0x85, 0x15, 0x0e, 0x44,
                0xca, 0x36
            ]),
        },
    ];
}

fn build_test_context() -> Result<Context> {
    let master_key = Bytes::from_static(&[
        0x0d, 0xcd, 0x21, 0x3e, 0x4c, 0xbc, 0xf2, 0x8f, 0x01, 0x7f, 0x69, 0x94, 0x40, 0x1e, 0x28,
        0x89,
    ]);
    let master_salt = Bytes::from_static(&[
        0x62, 0x77, 0x60, 0x38, 0xc0, 0x6d, 0xc9, 0x41, 0x9f, 0x6d, 0xd9, 0x43, 0x3e, 0x7c,
    ]);

    Context::new(
        &master_key,
        &master_salt,
        ProtectionProfile::Aes128CmHmacSha1_80,
        None,
        None,
    )
}

#[test]
fn test_rtp_invalid_auth() -> Result<()> {
    let master_key = Bytes::from_static(&[
        0x0d, 0xcd, 0x21, 0x3e, 0x4c, 0xbc, 0xf2, 0x8f, 0x01, 0x7f, 0x69, 0x94, 0x40, 0x1e, 0x28,
        0x89,
    ]);
    let invalid_salt = Bytes::from_static(&[
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);

    let mut encrypt_context = build_test_context()?;
    let mut invalid_context = Context::new(
        &master_key,
        &invalid_salt,
        ProtectionProfile::Aes128CmHmacSha1_80,
        None,
        None,
    )?;

    for test_case in &*RTP_TEST_CASES {
        let pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                sequence_number: test_case.sequence_number,
                ..Default::default()
            },
            payload: RTP_TEST_CASE_DECRYPTED.clone(),
        };

        let pkt_raw = pkt.marshal()?;
        let out = encrypt_context.encrypt_rtp(&pkt_raw)?;

        let result = invalid_context.decrypt_rtp(&out);
        assert!(
            result.is_err(),
            "Managed to decrypt with incorrect salt for packet with SeqNum: {}",
            test_case.sequence_number
        );
    }

    Ok(())
}

#[test]
fn test_rtp_lifecycle() -> Result<()> {
    let mut encrypt_context = build_test_context()?;
    let mut decrypt_context = build_test_context()?;
    let auth_tag_len = ProtectionProfile::Aes128CmHmacSha1_80.rtp_auth_tag_len();

    for test_case in RTP_TEST_CASES.iter() {
        let decrypted_pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                sequence_number: test_case.sequence_number,
                ..Default::default()
            },
            payload: RTP_TEST_CASE_DECRYPTED.clone(),
        };

        let decrypted_raw = decrypted_pkt.marshal()?;

        let encrypted_pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                sequence_number: test_case.sequence_number,
                ..Default::default()
            },
            payload: test_case.encrypted.clone(),
        };

        let encrypted_raw = encrypted_pkt.marshal()?;
        let actual_encrypted = encrypt_context.encrypt_rtp(&decrypted_raw)?;
        assert_eq!(
            actual_encrypted, encrypted_raw,
            "RTP packet with SeqNum invalid encryption: {}",
            test_case.sequence_number
        );

        let actual_decrypted = decrypt_context.decrypt_rtp(&encrypted_raw)?;
        assert_ne!(
            encrypted_raw[..encrypted_raw.len() - auth_tag_len].to_vec(),
            actual_decrypted,
            "DecryptRTP improperly encrypted in place"
        );

        assert_eq!(
            actual_decrypted, decrypted_raw,
            "RTP packet with SeqNum invalid decryption: {}",
            test_case.sequence_number,
        )
    }

    Ok(())
}

//TODO: BenchmarkEncryptRTP
//TODO: BenchmarkEncryptRTPInPlace
//TODO: BenchmarkDecryptRTP

#[test]
fn test_rtp_max_packets() -> Result<()> {
    let mut context = build_test_context()?;

    context.set_roc(1, u32::MAX);

    let pkt = rtp::packet::Packet {
        header: rtp::header::Header {
            ssrc: 1,
            sequence_number: 0xffff,
            ..Default::default()
        },
        payload: Bytes::from_static(&[]),
    };
    let pkt_raw = pkt.marshal()?;
    context.encrypt_rtp(&pkt_raw)?;

    let pkt = rtp::packet::Packet {
        header: rtp::header::Header {
            ssrc: 1,
            sequence_number: 0x0,
            ..Default::default()
        },
        payload: Bytes::from_static(&[]),
    };
    let pkt_raw = pkt.marshal()?;
    let err = context.encrypt_rtp(&pkt_raw).expect_err("Should be error");
    assert_eq!(err, Error::ErrExceededMaxPackets);

    Ok(())
}

#[test]
fn test_rtp_burst_loss_with_set_roc() -> Result<()> {
    let mut encrypt_context = build_test_context()?;

    encrypt_context.set_roc(1, 3);

    struct PacketWithROC {
        pkt: rtp::packet::Packet,
        raw: Bytes,
        enc: Bytes,
        roc: u32,
    }

    let mut pkts = vec![];
    for i in (0x8c00u32..0x20400u32).step_by(0x100) {
        let pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                version: 2,
                ssrc: 1,
                marker: true,
                sequence_number: i as _,
                ..Default::default()
            },
            payload: vec![(i >> 16) as u8, (i >> 8) as u8, i as u8].into(),
        };
        let raw = pkt.marshal()?;
        let enc = encrypt_context.encrypt_rtp(&raw)?;

        // Only add first and last packets, to simulate bursty loss
        if i <= 0x9000 || i >= 0x20100 {
            let roc = encrypt_context.get_roc(1).unwrap();
            pkts.push(PacketWithROC { pkt, raw, enc, roc });
        }
    }

    let mut decrypt_context = build_test_context()?;
    for p in pkts {
        decrypt_context.set_roc(1, p.roc);
        let dec = decrypt_context.decrypt_rtp(&p.enc)?;
        assert_eq!(p.raw, dec);
    }

    Ok(())
}

#[test]
fn test_rtp_carried_on_with_set_roc() -> Result<()> {
    // A stream past a rollover, carried on by new contexts from the old
    // ones' rollover counters: they encrypt and decrypt as the old ones.
    let mut old_encrypt = build_test_context()?;
    let mut old_decrypt = build_test_context()?;
    let mut new_encrypt = build_test_context()?;
    let mut new_decrypt = build_test_context()?;

    for i in 0xfff0u32..0x10010u32 {
        let pkt = rtp::packet::Packet {
            header: rtp::header::Header {
                version: 2,
                ssrc: 1,
                sequence_number: i as u16,
                ..Default::default()
            },
            payload: vec![(i >> 8) as u8, i as u8].into(),
        };
        let raw = pkt.marshal()?;
        let enc = old_encrypt.encrypt_rtp(&raw)?;
        assert_eq!(old_decrypt.decrypt_rtp(&enc)?, raw);
        if i < 0x10008 {
            continue;
        }
        if i == 0x10008 {
            assert_eq!(old_encrypt.get_roc(1), Some(1));
            new_encrypt.set_roc(1, old_encrypt.get_roc(1).unwrap());
            new_decrypt.set_roc(1, old_decrypt.get_roc(1).unwrap());
        }
        assert_eq!(new_encrypt.encrypt_rtp(&raw)?, enc);
        assert_eq!(new_decrypt.decrypt_rtp(&enc)?, raw);
    }

    Ok(())
}

#[test]
fn test_decrypt_invalid_srtp() -> Result<()> {
    let mut decrypt_context = build_test_context()?;

    let encrypted = Bytes::from_static(&[
        0x41, 0x02, 0x07, 0xf9, 0xf9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb5, 0x73,
        0x19, 0xf6, 0x91, 0xbb, 0x3e, 0xa5, 0x21, 0x07,
    ]);
    decrypt_context
        .decrypt_rtp(&encrypted)
        .expect_err("Should fail");

    Ok(())
}

const ALL_PROFILES: [ProtectionProfile; 6] = [
    ProtectionProfile::Aes128CmHmacSha1_80,
    ProtectionProfile::Aes128CmHmacSha1_32,
    ProtectionProfile::Aes256CmHmacSha1_80,
    ProtectionProfile::Aes256CmHmacSha1_32,
    ProtectionProfile::AeadAes128Gcm,
    ProtectionProfile::AeadAes256Gcm,
];

fn context_for(profile: ProtectionProfile) -> Result<Context> {
    Context::new(
        &vec![1; profile.key_len()],
        &vec![2; profile.salt_len()],
        profile,
        None,
        None,
    )
}

/// The payload of an SRTP packet starts where its header extension block ends, however much of the
/// block is padding or was ignored.
#[test]
fn test_rtp_payload_offset_with_extension_block() -> Result<()> {
    const HEADER: [u8; 12] = [0x90, 0x60, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2];
    const MEDIA: &[u8] = b"AUDIO_DATA";
    let blocks: &[&[u8]] = &[
        &[0xBE, 0xDE, 0, 0],
        &[0xBE, 0xDE, 0, 1, 0x10, 0xAA, 0x20, 0xBB],
        // padded by more than a word
        &[0xBE, 0xDE, 0, 2, 0x10, 0xAA, 0, 0, 0, 0, 0, 0],
        &[0x10, 0x00, 0, 2, 1, 1, 0xAA, 0, 0, 0, 0, 0],
        // terminated by reserved ID 15, and by ID 0 with a length
        &[0xBE, 0xDE, 0, 2, 0x10, 0xAA, 0xF0, 1, 2, 3, 4, 5],
        &[0xBE, 0xDE, 0, 2, 0x03, 0xAA, 0xBB, 1, 2, 3, 4, 5],
        // not RFC 8285
        &[0x12, 0x34, 0, 1, 0xF0, 0xAA, 0x20, 0xBB],
    ];
    for profile in ALL_PROFILES {
        for block in blocks {
            let packet = [&HEADER, *block, MEDIA].concat();
            let payload_offset = HEADER.len() + block.len();

            let encrypted = context_for(profile)?.encrypt_rtp(&packet)?;
            assert_eq!(encrypted[..payload_offset], packet[..payload_offset]);
            assert_ne!(
                encrypted[payload_offset..payload_offset + MEDIA.len()],
                *MEDIA
            );

            let decrypted = context_for(profile)?.decrypt_rtp(&encrypted)?;
            assert_eq!(decrypted, packet, "{profile:?} {block:x?}");
            let parsed = rtp::packet::Packet::unmarshal(&mut &decrypted[..])?;
            assert_eq!(parsed.payload, MEDIA, "{profile:?} {block:x?}");
            // A packet that was received can be sent on.
            context_for(profile)?.encrypt_rtp(&parsed.marshal()?)?;
        }
    }
    Ok(())
}

/// An extension element past the end of its block used to move the payload offset into, or past,
/// the payload: part of the payload was sent in the clear, or the GCM profiles panicked.
#[test]
fn test_rtp_extension_past_its_block_is_an_error() -> Result<()> {
    let header = [
        0x90, 0x60, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0xBE, 0xDE, 0, 1, 0x17, 0xAA, 0xBB, 0xCC,
    ];
    for profile in ALL_PROFILES {
        for payload_len in [0, 1, 5, 8, 40] {
            let packet = [&header[..], &vec![7; payload_len]].concat();
            let mut context = context_for(profile)?;
            assert!(context.encrypt_rtp(&packet).is_err(), "{profile:?}");
            assert!(context.decrypt_rtp(&packet).is_err(), "{profile:?}");
        }
    }
    Ok(())
}
