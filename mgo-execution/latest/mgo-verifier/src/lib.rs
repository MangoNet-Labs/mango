// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

pub mod verifier;

pub mod entry_points_verifier;
pub mod global_storage_access_verifier;
pub mod id_leak_verifier;
pub mod meter;
pub mod one_time_witness_verifier;
pub mod private_generics;
pub mod struct_with_key_verifier;

use move_core_types::{ident_str, identifier::IdentStr, vm_status::StatusCode};
use move_vm_config::verifier::VerifierConfig;
use mgo_protocol_config::ProtocolConfig;
use mgo_types::error::{ExecutionError, ExecutionErrorKind};

pub const INIT_FN_NAME: &IdentStr = ident_str!("init");
pub const TEST_SCENARIO_MODULE_NAME: &str = "test_scenario";

fn verification_failure(error: String) -> ExecutionError {
    ExecutionError::new_with_source(ExecutionErrorKind::MgoMoveVerificationError, error)
}

fn to_verification_timeout_error(error: String) -> ExecutionError {
    ExecutionError::new_with_source(ExecutionErrorKind::MgoMoveVerificationTimedout, error)
}

/// Errors that must stop signing, including the borrow checks from MystenLabs/sui#23866.
pub fn check_for_verifier_timeout(major_status_code: &StatusCode) -> bool {
    [
        StatusCode::PROGRAM_TOO_COMPLEX,
        // Do we want to make this a substatus of `PROGRAM_TOO_COMPLEX`?
        StatusCode::TOO_MANY_BACK_EDGES,
        StatusCode::BORROWLOC_EXISTS_BORROW_ERROR,
        StatusCode::COPYLOC_EXISTS_BORROW_ERROR,
    ]
    .contains(major_status_code)
}

pub fn default_verifier_config(
    protocol_config: &ProtocolConfig,
    is_metered: bool,
) -> VerifierConfig {
    let (
        max_back_edges_per_function,
        max_back_edges_per_module,
        max_per_fun_meter_units,
        max_per_mod_meter_units,
    ) = if is_metered {
        (
            Some(protocol_config.max_back_edges_per_function() as usize),
            Some(protocol_config.max_back_edges_per_module() as usize),
            Some(protocol_config.max_verifier_meter_ticks_per_function() as u128),
            Some(protocol_config.max_meter_ticks_per_module() as u128),
        )
    } else {
        (None, None, None, None)
    };

    // Signing enforces the fix immediately. Execution follows the checkpoint's protocol.
    let additional_borrow_checks = if is_metered {
        true
    } else {
        protocol_config.additional_borrow_checks()
    };

    VerifierConfig {
        max_loop_depth: Some(protocol_config.max_loop_depth() as usize),
        max_generic_instantiation_length: Some(
            protocol_config.max_generic_instantiation_length() as usize
        ),
        max_function_parameters: Some(protocol_config.max_function_parameters() as usize),
        max_basic_blocks: Some(protocol_config.max_basic_blocks() as usize),
        max_value_stack_size: protocol_config.max_value_stack_size() as usize,
        max_type_nodes: Some(protocol_config.max_type_nodes() as usize),
        max_push_size: Some(protocol_config.max_push_size() as usize),
        max_dependency_depth: Some(protocol_config.max_dependency_depth() as usize),
        max_fields_in_struct: Some(protocol_config.max_fields_in_struct() as usize),
        max_function_definitions: Some(protocol_config.max_function_definitions() as usize),
        max_struct_definitions: Some(protocol_config.max_struct_definitions() as usize),
        max_constant_vector_len: Some(protocol_config.max_move_vector_len()),
        max_back_edges_per_function,
        max_back_edges_per_module,
        max_basic_blocks_in_script: None,
        max_per_fun_meter_units,
        max_per_mod_meter_units,
        max_idenfitier_len: protocol_config.max_move_identifier_len_as_option(), // Before protocol version 9, there was no limit
        allow_receiving_object_id: protocol_config.allow_receiving_object_id(),
        additional_borrow_checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mgo_protocol_config::{Chain, ProtocolVersion};

    #[test]
    fn borrow_checks_are_immediate_for_signing_and_versioned_for_execution() {
        for chain in [Chain::Mainnet, Chain::Testnet, Chain::Unknown] {
            for version in 1..=ProtocolVersion::MAX.as_u64() {
                let protocol =
                    ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                assert!(default_verifier_config(&protocol, true).additional_borrow_checks);
                assert_eq!(
                    default_verifier_config(&protocol, false).additional_borrow_checks,
                    version >= 7
                );
            }
        }
    }

    #[test]
    fn signing_rejects_borrow_errors() {
        for status in [
            StatusCode::BORROWLOC_EXISTS_BORROW_ERROR,
            StatusCode::COPYLOC_EXISTS_BORROW_ERROR,
        ] {
            assert!(check_for_verifier_timeout(&status));
        }
    }
}
