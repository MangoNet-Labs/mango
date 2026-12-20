// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use narwhal_types::{Empty, Transaction, TransactionProto};
use prost::Message;

#[test]
fn empty_transactions_omit_the_default_bytes_field() {
    for wire in [&[][..], &[0x0a, 0x00]] {
        let decoded = TransactionProto::decode(wire).unwrap();
        assert!(decoded.transaction.is_empty());
        assert!(decoded.encode_to_vec().is_empty());
    }
    assert!(Empty {}.encode_to_vec().is_empty());
}

#[test]
fn transaction_bytes_survive_the_generated_message() {
    let input: Transaction = vec![0x00, 0xff, 0x01];
    let encoded = TransactionProto::from(input.clone()).encode_to_vec();
    assert_eq!(encoded, [0x0a, 0x03, 0x00, 0xff, 0x01]);
    let decoded = TransactionProto::decode(encoded.as_slice()).unwrap();
    assert_eq!(Transaction::from(decoded), input);
}

#[test]
fn transaction_length_uses_the_expected_varint_width() {
    let cases: &[(usize, &[u8])] = &[
        (127, &[0x0a, 0x7f]),
        (128, &[0x0a, 0x80, 0x01]),
        (16_383, &[0x0a, 0xff, 0x7f]),
        (16_384, &[0x0a, 0x80, 0x80, 0x01]),
    ];

    for &(len, prefix) in cases {
        let input: Transaction = (0..len).map(|n| n as u8).collect();
        let encoded = TransactionProto::from(input.clone()).encode_to_vec();
        assert_eq!(&encoded[..prefix.len()], prefix);
        assert_eq!(&encoded[prefix.len()..], input);
        let decoded = TransactionProto::decode(encoded.as_slice()).unwrap();
        assert_eq!(Transaction::from(decoded), input);
    }
}

#[test]
fn transaction_rejects_truncated_lengths_and_payloads() {
    for wire in [&[0x0a][..], &[0x0a, 0x80], &[0x0a, 0x02, 0xff]] {
        assert!(TransactionProto::decode(wire).is_err());
    }
}

#[test]
fn unknown_fields_do_not_change_the_transaction() {
    // Field 2 is unknown to this schema. Field 1 contains one byte.
    let wire = [0x12, 0x01, 0x55, 0x0a, 0x01, 0xaa];
    let decoded = TransactionProto::decode(&wire[..]).unwrap();
    assert_eq!(Transaction::from(decoded), vec![0xaa]);
}
