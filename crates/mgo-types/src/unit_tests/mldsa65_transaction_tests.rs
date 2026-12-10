// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::crypto::{get_key_pair, AccountKeyPair};
use crate::mldsa65_authenticator::{
    Mldsa65Authenticator, Mldsa65KeyPair, MLDSA65_AUTHENTICATOR_LENGTH, MLDSA65_SIGNATURE_LENGTH,
};
use fastcrypto::traits::ToFromBytes;
use mgo_protocol_config::Chain;

fn config() -> ProtocolConfig {
    ProtocolConfig::get_for_version(4.into(), Chain::Unknown)
}

fn data_with_padding(
    sender: MgoAddress,
    gas_owner: MgoAddress,
    padding: usize,
    pure_argument_limit: usize,
) -> TransactionData {
    let mut remaining = padding;
    let mut inputs = Vec::new();
    while remaining > 0 {
        let length = remaining.min(pure_argument_limit - 1);
        inputs.push(CallArg::Pure(vec![0; length]));
        remaining -= length;
    }
    TransactionData::new_programmable_allow_sponsor(
        sender,
        vec![random_object_ref()],
        ProgrammableTransaction {
            inputs,
            commands: Vec::new(),
        },
        100_000_000,
        1000,
        gas_owner,
    )
}

fn pq_signature(key: &Mldsa65KeyPair, data: &TransactionData) -> GenericSignature {
    key.sign_secure(&IntentMessage::new(Intent::mgo_transaction(), data))
        .unwrap()
        .into()
}

fn classical_signature(key: &AccountKeyPair, data: &TransactionData) -> GenericSignature {
    Signature::new_secure(&IntentMessage::new(Intent::mgo_transaction(), data), key).into()
}

fn signed(data: TransactionData, signatures: Vec<GenericSignature>) -> Transaction {
    Transaction::from_generic_sig_data(data, signatures)
}

fn at_exact_size(
    key: &Mldsa65KeyPair,
    gas_owner: MgoAddress,
    sponsor: Option<&AccountKeyPair>,
    target: usize,
) -> Transaction {
    let config = config();
    let placeholder: GenericSignature =
        Mldsa65Authenticator::from_parts(key.public_key_bytes(), &[0; MLDSA65_SIGNATURE_LENGTH])
            .unwrap()
            .into();
    let size = |padding| {
        let data = data_with_padding(
            key.address(),
            gas_owner,
            padding,
            config.max_pure_argument_size() as usize,
        );
        let mut signatures = vec![placeholder.clone()];
        if let Some(sponsor) = sponsor {
            signatures.push(classical_signature(sponsor, &data));
        }
        signed(data, signatures).data().serialized_size().unwrap()
    };
    let mut low = 0;
    let mut high = target;
    assert!(size(low) < target);
    assert!(size(high) > target);
    while low < high {
        let middle = low + (high - low) / 2;
        if size(middle) < target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let data = data_with_padding(
        key.address(),
        gas_owner,
        low,
        config.max_pure_argument_size() as usize,
    );
    data.validity_check(&config).unwrap();
    let mut signatures = vec![pq_signature(key, &data)];
    if let Some(sponsor) = sponsor {
        signatures.push(classical_signature(sponsor, &data));
    }
    let transaction = signed(data, signatures);
    assert_eq!(transaction.data().serialized_size().unwrap(), target);
    transaction
}

fn add_one_padding_byte(data: &mut TransactionData) {
    let TransactionKind::ProgrammableTransaction(pt) = data.kind_mut() else {
        unreachable!()
    };
    let Some(CallArg::Pure(bytes)) = pt.inputs.last_mut() else {
        unreachable!()
    };
    bytes.push(0);
    assert!(bytes.len() < config().max_pure_argument_size() as usize);
}

fn assert_total_size_rejected(transaction: &Transaction, limit: usize) {
    assert_eq!(transaction.data().serialized_size().unwrap(), limit + 1);
    assert!(matches!(
        transaction.data().validity_check(&config()),
        Err(MgoError::UserInputError {
            error: UserInputError::SizeLimitExceeded { limit, .. }
        }) if limit.starts_with("serialized transaction size exceeded maximum")
    ));
}

#[test]
fn mldsa65_total_signed_size_accepts_128_kib_and_rejects_one_more_byte() {
    let key = Mldsa65KeyPair::from_seed(&[61; 32]);
    let limit = config().max_tx_size_bytes() as usize;
    assert_eq!(limit, 128 * 1024);
    let transaction = at_exact_size(&key, key.address(), None, limit);
    assert_eq!(
        transaction.data().tx_signatures()[0].as_ref().len(),
        MLDSA65_AUTHENTICATOR_LENGTH
    );
    assert_eq!(bcs::to_bytes(transaction.data()).unwrap().len(), limit);
    assert!(
        bcs::to_bytes(transaction.data().transaction_data())
            .unwrap()
            .len()
            < limit
    );
    transaction.data().validity_check(&config()).unwrap();
    transaction
        .verify_signature(&VerifyParams::default().with_mldsa65(true))
        .unwrap();

    let mut oversized_data = transaction.data().transaction_data().clone();
    add_one_padding_byte(&mut oversized_data);
    let oversized = signed(
        oversized_data.clone(),
        vec![pq_signature(&key, &oversized_data)],
    );
    oversized
        .verify_signature(&VerifyParams::default().with_mldsa65(true))
        .unwrap();
    assert_total_size_rejected(&oversized, limit);
}

#[test]
fn mldsa65_total_signed_size_includes_both_sponsored_authenticators() {
    let key = Mldsa65KeyPair::from_seed(&[62; 32]);
    let (sponsor, sponsor_key): (_, AccountKeyPair) = get_key_pair();
    let limit = config().max_tx_size_bytes() as usize;
    let transaction = at_exact_size(&key, sponsor, Some(&sponsor_key), limit);
    assert_eq!(transaction.data().tx_signatures().len(), 2);
    assert_eq!(transaction.data().tx_signatures()[1].as_ref().len(), 97);
    assert_eq!(bcs::to_bytes(transaction.data()).unwrap().len(), limit);
    transaction.data().validity_check(&config()).unwrap();
    transaction
        .verify_signature(&VerifyParams::default().with_mldsa65(true))
        .unwrap();

    let mut oversized_data = transaction.data().transaction_data().clone();
    add_one_padding_byte(&mut oversized_data);
    let oversized = signed(
        oversized_data.clone(),
        vec![
            pq_signature(&key, &oversized_data),
            classical_signature(&sponsor_key, &oversized_data),
        ],
    );
    oversized
        .verify_signature(&VerifyParams::default().with_mldsa65(true))
        .unwrap();
    assert_total_size_rejected(&oversized, limit);
}

#[test]
fn mldsa65_sponsored_transaction_requires_both_correct_signatures() {
    let key = Mldsa65KeyPair::from_seed(&[63; 32]);
    let (sponsor, sponsor_key): (_, AccountKeyPair) = get_key_pair();
    let (_, unrelated_key): (_, AccountKeyPair) = get_key_pair();
    let data = data_with_padding(key.address(), sponsor, 0, 16 * 1024);
    let pq = pq_signature(&key, &data);
    let classical = classical_signature(&sponsor_key, &data);
    let params = VerifyParams::default().with_mldsa65(true);
    for signatures in [
        vec![pq.clone(), classical.clone()],
        vec![classical.clone(), pq.clone()],
    ] {
        let transaction = signed(data.clone(), signatures);
        transaction.data().validity_check(&config()).unwrap();
        transaction.verify_signature(&params).unwrap();
    }
    for signatures in [vec![pq.clone()], vec![classical.clone()]] {
        let transaction = signed(data.clone(), signatures);
        assert!(matches!(
            transaction.verify_signature(&params),
            Err(MgoError::SignerSignatureNumberMismatch { .. })
        ));
    }
    for signatures in [
        vec![pq.clone(), pq.clone()],
        vec![pq.clone(), classical_signature(&unrelated_key, &data)],
        vec![
            pq_signature(&Mldsa65KeyPair::from_seed(&[64; 32]), &data),
            classical.clone(),
        ],
    ] {
        assert!(matches!(
            signed(data.clone(), signatures).verify_signature(&params),
            Err(MgoError::SignerSignatureAbsent { .. })
        ));
    }
    assert!(matches!(
        signed(
            data.clone(),
            vec![pq.clone(), classical.clone(), classical.clone()]
        )
        .verify_signature(&params),
        Err(MgoError::SignerSignatureNumberMismatch { .. })
    ));

    let GenericSignature::Mldsa65Authenticator(auth) = &pq else {
        unreachable!()
    };
    let mut bytes = auth.signature_bytes().to_vec();
    bytes[0] ^= 1;
    let changed: GenericSignature =
        Mldsa65Authenticator::from_parts(auth.public_key_bytes(), &bytes)
            .unwrap()
            .into();
    assert!(signed(data.clone(), vec![changed, classical.clone()])
        .verify_signature(&params)
        .is_err());
    let mut bytes = classical.as_ref().to_vec();
    bytes[1] ^= 1;
    let changed = GenericSignature::from_bytes(&bytes).unwrap();
    assert!(signed(data.clone(), vec![pq.clone(), changed])
        .verify_signature(&params)
        .is_err());

    let mut changed_data = data;
    changed_data.gas_data_mut().budget += 1;
    assert!(signed(changed_data, vec![pq, classical])
        .verify_signature(&params)
        .is_err());
}

#[test]
fn mldsa65_sponsored_transaction_keeps_historical_gates() {
    let key = Mldsa65KeyPair::from_seed(&[65; 32]);
    let (sponsor, sponsor_key): (_, AccountKeyPair) = get_key_pair();
    let data = data_with_padding(key.address(), sponsor, 0, 16 * 1024);
    let transaction = signed(
        data.clone(),
        vec![
            pq_signature(&key, &data),
            classical_signature(&sponsor_key, &data),
        ],
    );
    for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
        for version in 1..=4 {
            let config = ProtocolConfig::get_for_version(version.into(), chain);
            let result = transaction.data().validity_check(&config);
            if version == 4 && chain == Chain::Unknown {
                result.unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(MgoError::UnsupportedFeatureError { .. })
                ));
            }
        }
    }
    assert!(matches!(
        transaction.verify_signature(&VerifyParams::default()),
        Err(MgoError::UnsupportedFeatureError { .. })
    ));
}

#[test]
fn mldsa65_malformed_sender_signed_shapes_return_errors_without_panicking() {
    let key = Mldsa65KeyPair::from_seed(&[66; 32]);
    let data = data_with_padding(key.address(), key.address(), 0, 16 * 1024);
    let transaction = signed(data.clone(), vec![pq_signature(&key, &data)]);
    let mut empty = transaction.clone().into_data();
    empty.inner_vec_mut_for_testing().clear();
    let empty: SenderSignedData = bcs::from_bytes(&bcs::to_bytes(&empty).unwrap()).unwrap();
    assert!(!empty.has_mldsa65_sig());
    assert!(empty.validity_check(&config()).is_err());
    assert!(empty
        .verify_message_signature(&VerifyParams::default().with_mldsa65(true))
        .is_err());

    let mut multiple = transaction.into_data();
    let second = multiple.inner().clone();
    multiple.inner_vec_mut_for_testing().push(second);
    let multiple: SenderSignedData = bcs::from_bytes(&bcs::to_bytes(&multiple).unwrap()).unwrap();
    assert!(multiple.has_mldsa65_sig());
    assert!(multiple.validity_check(&config()).is_err());
    assert!(multiple
        .verify_message_signature(&VerifyParams::default().with_mldsa65(true))
        .is_err());
}
