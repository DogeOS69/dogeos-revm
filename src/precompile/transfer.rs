use super::addresses;
use alloy_evm::precompiles::{DynPrecompile, PrecompileInput};
use revm::precompile::{PrecompileError, PrecompileHalt, PrecompileOutput, PrecompileResult};
use revm_primitives::{address, Address, U256};
use std::format;

/// The native DOGE token address (only allowed caller for the transfer precompile).
pub const NATIVE_DOGE_TOKEN_ADDRESS: Address =
    address!("0x530000000000000000000000000000000000d09e");

/// The Transfer precompile gas cost.
pub const GAS_COST: u64 = 9000;

const CALL_DATA_LENGTH: usize = 32 + 32 + 32; // 3 parameters, each 32 bytes

/// Returns the native transfer precompile, with result caching disabled.
pub fn precompile() -> DynPrecompile {
    DynPrecompile::new_stateful(addresses::TRANSFER_ID, run)
}

fn run(mut input: PrecompileInput<'_>) -> PrecompileResult {
    // 1. can't transfer during static call
    if input.is_static {
        return Ok(PrecompileOutput::halt(
            PrecompileHalt::other_static(
                "transfer precompile cannot be called in a static context",
            ),
            input.reservoir,
        ));
    }

    // 2. only allow DOGE token contract to call this precompile
    if !input.is_direct_call() {
        return Ok(PrecompileOutput::halt(
            PrecompileHalt::other_static(
                "transfer precompile must be called directly, not via delegatecall or callcode",
            ),
            input.reservoir,
        ));
    }
    if *input.caller() != NATIVE_DOGE_TOKEN_ADDRESS {
        return Ok(PrecompileOutput::halt(
            PrecompileHalt::other_static(
                "transfer precompile can only be called by the allowed caller",
            ),
            input.reservoir,
        ));
    }

    if input.gas < GAS_COST {
        return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, input.reservoir));
    }

    if input.data().len() != CALL_DATA_LENGTH {
        return Ok(PrecompileOutput::halt(
            PrecompileHalt::other_static(
                "transfer precompile expects exactly 96 bytes of calldata",
            ),
            input.reservoir,
        ));
    }

    let from = Address::from_slice(&input.data()[12..32]);
    let to = Address::from_slice(&input.data()[44..64]);
    let value = U256::from_be_slice(&input.data()[64..96]);

    // The receiver's balance must not overflow; check it before moving any value.
    if from != to {
        match input.internals_mut().load_account(to) {
            Ok(account) if account.info.balance.checked_add(value).is_none() => {
                return Ok(PrecompileOutput::revert(GAS_COST, Default::default(), input.reservoir));
            }
            Ok(_) => {}
            Err(db_error) => {
                return Err(PrecompileError::Fatal(format!(
                    "transfer failed due to database error: {:?}",
                    db_error
                )));
            }
        }
    }

    match input.internals_mut().transfer(from, to, value) {
        Ok(None) => Ok(PrecompileOutput::new(GAS_COST, Default::default(), input.reservoir)),
        Ok(Some(_transfer_error)) => {
            Ok(PrecompileOutput::revert(GAS_COST, Default::default(), input.reservoir))
        }
        Err(db_error) => Err(PrecompileError::Fatal(format!(
            "transfer failed due to database error: {:?}",
            db_error
        ))),
    }
}
