// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use ethnum::U256 as EthnumU256;
use move_core_types::u256::U256 as MoveU256;
use serde::Deserialize;
use std::{collections::BTreeMap, fmt::Display, num::IntErrorKind};

#[derive(Deserialize)]
struct Fixture {
    schema_version: u32,
    values: Vec<ValueCase>,
    binary: Vec<BinaryCase>,
    shifts: Vec<ShiftCase>,
    invalid_parses: Vec<ParseCase>,
}

#[derive(Deserialize)]
struct ValueCase {
    id: String,
    decimal: String,
    hex: String,
    le_hex: String,
    be_hex: String,
    leading_zeros: u32,
    casts: BTreeMap<String, Option<String>>,
    lossy: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct BinaryCase {
    a: String,
    b: String,
    add: Option<String>,
    sub: Option<String>,
    mul: Option<String>,
    div: Option<String>,
    rem: Option<String>,
    wrapping_add: String,
    wrapping_sub: String,
    wrapping_mul: String,
    bit_and: String,
    bit_or: String,
    bit_xor: String,
}

#[derive(Deserialize)]
struct ShiftCase {
    value: String,
    amount: u32,
    left: Option<String>,
    right: Option<String>,
}

#[derive(Deserialize)]
struct ParseCase {
    text: String,
    radix: u32,
    ethnum_error: String,
}

fn fixture() -> Fixture {
    let data: Fixture = serde_json::from_str(include_str!("data/u256-compatibility.json")).unwrap();
    assert_eq!(data.schema_version, 1);
    assert_eq!(data.values.len(), 45);
    assert!(!data.binary.is_empty() && !data.shifts.is_empty());
    data
}

fn move_value(text: &str) -> MoveU256 {
    MoveU256::from_str_radix(text, 10).unwrap()
}

fn ethnum_value(text: &str) -> EthnumU256 {
    EthnumU256::from_str_radix(text, 10).unwrap()
}

fn bytes(text: &str) -> [u8; 32] {
    assert_eq!(text.len(), 64);
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

fn checked<T: Display>(
    actual: Option<T>,
    expected: &Option<String>,
    operation: &str,
    case: &BinaryCase,
) {
    assert_eq!(
        actual.map(|value| value.to_string()).as_ref(),
        expected.as_ref(),
        "{operation}: a={}, b={}",
        case.a,
        case.b
    );
}

#[test]
fn move_bytes_parsing_bcs_and_ethnum_bridge_match_python_reference() {
    for case in &fixture().values {
        let value = move_value(&case.decimal);
        assert_eq!(value.to_string(), case.decimal, "{}", case.id);
        assert_eq!(case.decimal.parse::<MoveU256>().unwrap(), value);
        assert_eq!(MoveU256::from_str_radix(&case.hex, 16).unwrap(), value);
        assert_eq!(
            MoveU256::from_str_radix(&format!("00{}", case.decimal), 10).unwrap(),
            value
        );
        assert_eq!(format!("{value:x}"), case.hex);
        assert_eq!(format!("{value:X}"), case.hex.to_ascii_uppercase());
        assert_eq!(value.leading_zeros(), case.leading_zeros);
        let little = bytes(&case.le_hex);
        assert_eq!(value.to_le_bytes(), little);
        assert_eq!(MoveU256::from_le_bytes(&little), value);
        assert_eq!(bcs::to_bytes(&value).unwrap(), little);
        assert_eq!(bcs::from_bytes::<MoveU256>(&little).unwrap(), value);
        let converted: EthnumU256 = (&value).into();
        assert_eq!(converted.to_string(), case.decimal);
        assert_eq!(converted.to_le_bytes(), little);
        assert_eq!(converted.to_be_bytes(), bytes(&case.be_hex));
    }
}

#[test]
fn ethnum_bytes_and_parsing_match_python_reference() {
    for case in &fixture().values {
        let value = ethnum_value(&case.decimal);
        assert_eq!(value.to_string(), case.decimal, "{}", case.id);
        assert_eq!(case.decimal.parse::<EthnumU256>().unwrap(), value);
        assert_eq!(EthnumU256::from_str_radix(&case.hex, 16).unwrap(), value);
        assert_eq!(
            EthnumU256::from_str_radix(&format!("00{}", case.decimal), 10).unwrap(),
            value
        );
        assert_eq!(format!("{value:x}"), case.hex);
        assert_eq!(value.leading_zeros(), case.leading_zeros);
        assert_eq!(value.to_le_bytes(), bytes(&case.le_hex));
        assert_eq!(value.to_be_bytes(), bytes(&case.be_hex));
        assert_eq!(EthnumU256::from_le_bytes(bytes(&case.le_hex)), value);
        assert_eq!(EthnumU256::from_be_bytes(bytes(&case.be_hex)), value);
    }
}

#[test]
fn move_checked_and_wrapping_arithmetic_match_python_reference() {
    for case in &fixture().binary {
        let a = move_value(&case.a);
        let b = move_value(&case.b);
        checked(a.checked_add(b), &case.add, "Move checked_add", case);
        checked(a.checked_sub(b), &case.sub, "Move checked_sub", case);
        checked(a.checked_mul(b), &case.mul, "Move checked_mul", case);
        checked(a.checked_div(b), &case.div, "Move checked_div", case);
        checked(a.checked_rem(b), &case.rem, "Move checked_rem", case);
        assert_eq!(a.wrapping_add(b).to_string(), case.wrapping_add);
        assert_eq!(a.wrapping_sub(b).to_string(), case.wrapping_sub);
        assert_eq!(a.wrapping_mul(b).to_string(), case.wrapping_mul);
        assert_eq!((a + b).to_string(), case.wrapping_add);
        assert_eq!((a - b).to_string(), case.wrapping_sub);
        assert_eq!((a * b).to_string(), case.wrapping_mul);
        if b != MoveU256::zero() {
            assert_eq!(Some((a / b).to_string()), case.div);
            assert_eq!(Some((a % b).to_string()), case.rem);
        }
    }
}

#[test]
fn ethnum_checked_and_wrapping_arithmetic_match_python_reference() {
    for case in &fixture().binary {
        let a = ethnum_value(&case.a);
        let b = ethnum_value(&case.b);
        checked(a.checked_add(b), &case.add, "ethnum checked_add", case);
        checked(a.checked_sub(b), &case.sub, "ethnum checked_sub", case);
        checked(a.checked_mul(b), &case.mul, "ethnum checked_mul", case);
        checked(a.checked_div(b), &case.div, "ethnum checked_div", case);
        checked(a.checked_rem(b), &case.rem, "ethnum checked_rem", case);
        assert_eq!(a.wrapping_add(b).to_string(), case.wrapping_add);
        assert_eq!(a.wrapping_sub(b).to_string(), case.wrapping_sub);
        assert_eq!(a.wrapping_mul(b).to_string(), case.wrapping_mul);
    }
}

#[test]
fn bitwise_and_shifts_match_python_reference() {
    let data = fixture();
    for case in &data.binary {
        let a = move_value(&case.a);
        let b = move_value(&case.b);
        assert_eq!((a & b).to_string(), case.bit_and);
        assert_eq!((a | b).to_string(), case.bit_or);
        assert_eq!((a ^ b).to_string(), case.bit_xor);
        let a = ethnum_value(&case.a);
        let b = ethnum_value(&case.b);
        assert_eq!((a & b).to_string(), case.bit_and);
        assert_eq!((a | b).to_string(), case.bit_or);
        assert_eq!((a ^ b).to_string(), case.bit_xor);
    }
    for case in &data.shifts {
        let value = move_value(&case.value);
        assert_eq!(
            value.checked_shl(case.amount).map(|v| v.to_string()),
            case.left
        );
        assert_eq!(
            value.checked_shr(case.amount).map(|v| v.to_string()),
            case.right
        );
        if case.amount < 256 {
            assert_eq!(Some((value << case.amount).to_string()), case.left);
            assert_eq!(Some((value << (case.amount as u8)).to_string()), case.left);
            assert_eq!(Some((value >> (case.amount as u8)).to_string()), case.right);
        }
        let value = ethnum_value(&case.value);
        assert_eq!(
            value.checked_shl(case.amount).map(|v| v.to_string()),
            case.left
        );
        assert_eq!(
            value.checked_shr(case.amount).map(|v| v.to_string()),
            case.right
        );
        if case.amount < 256 {
            assert_eq!(Some((value << case.amount).to_string()), case.left);
            assert_eq!(Some((value >> case.amount).to_string()), case.right);
        }
    }
}

#[test]
fn ethnum_checked_conversions_match_python_reference() {
    for case in &fixture().values {
        let value = ethnum_value(&case.decimal);
        macro_rules! check_cast {
            ($kind:ty, $name:literal) => {
                assert_eq!(
                    <$kind>::try_from(value).ok(),
                    case.casts[$name]
                        .as_deref()
                        .map(|text| text.parse::<$kind>().unwrap()),
                    "{} -> {}",
                    case.id,
                    $name
                );
            };
        }
        check_cast!(u8, "u8");
        check_cast!(u16, "u16");
        check_cast!(u32, "u32");
        check_cast!(u64, "u64");
        check_cast!(u128, "u128");
        check_cast!(i128, "i128");
    }
    assert!(EthnumU256::try_from(-1i8).is_err());
    assert!(EthnumU256::try_from(-1i16).is_err());
    assert!(EthnumU256::try_from(-1i32).is_err());
    assert!(EthnumU256::try_from(-1i64).is_err());
    assert!(EthnumU256::try_from(-1i128).is_err());
    assert_eq!(EthnumU256::try_from(0i128).unwrap(), EthnumU256::from(0u8));
    assert_eq!(
        EthnumU256::try_from(i128::MAX).unwrap().to_string(),
        i128::MAX.to_string()
    );
}

#[test]
fn move_explicit_lossy_conversions_and_in_range_constructors_match_python_reference() {
    for case in &fixture().values {
        let value = move_value(&case.decimal);
        macro_rules! check_lossy {
            ($kind:ty, $name:literal, $method:ident) => {
                let expected = case.lossy[$name].parse::<$kind>().unwrap();
                assert_eq!(value.$method(), expected, "{} -> {}", case.id, $name);
                assert_eq!(value.down_cast_lossy::<$kind>(), expected);
                if let Some(text) = &case.casts[$name] {
                    assert_eq!(MoveU256::from(text.parse::<$kind>().unwrap()), value);
                }
            };
        }
        check_lossy!(u8, "u8", unchecked_as_u8);
        check_lossy!(u16, "u16", unchecked_as_u16);
        check_lossy!(u32, "u32", unchecked_as_u32);
        check_lossy!(u64, "u64", unchecked_as_u64);
        check_lossy!(u128, "u128", unchecked_as_u128);
    }
}

#[test]
fn invalid_and_overflow_parse_errors_match_public_api_contracts() {
    for case in &fixture().invalid_parses {
        assert!(MoveU256::from_str_radix(&case.text, case.radix).is_err());
        let error = EthnumU256::from_str_radix(&case.text, case.radix).unwrap_err();
        let expected = match case.ethnum_error.as_str() {
            "InvalidDigit" => IntErrorKind::InvalidDigit,
            "PosOverflow" => IntErrorKind::PosOverflow,
            other => panic!("Unexpected fixture error kind {other}"),
        };
        assert_eq!(error.kind(), &expected);
    }
    assert_eq!(
        EthnumU256::from_str_radix("", 10).unwrap_err().kind(),
        &IntErrorKind::Empty
    );
}
