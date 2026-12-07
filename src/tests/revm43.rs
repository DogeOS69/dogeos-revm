//! Compatibility checks for upstream gas tracking and handler phase changes.
use crate::{
    builder::ScrollBuilder,
    handler::ScrollHandler,
    test_utils::{context_with_spec, ScrollContextTestUtils, BENEFICIARY, CALLER, TO},
    transaction::L1_MESSAGE_TYPE,
    ScrollSpecId,
};
use revm::{
    context::{result::EVMError, Cfg},
    handler::{EthFrame, Handler},
    inspector::{InspectEvm, NoOpInspector},
    primitives::{bytes, eip7825, Bytes, TxKind, U256},
    state::{AccountInfo, Bytecode},
    ExecuteEvm,
};

fn specs() -> impl Iterator<Item = ScrollSpecId> {
    (0..=u8::MAX).filter_map(ScrollSpecId::try_from_u8)
}

#[test]
fn historical_forks_use_only_regular_gas() {
    for spec in specs() {
        for (kind, intrinsic) in [(TxKind::Call(TO), 21_000), (TxKind::Create, 53_000)] {
            let ctx =
                context_with_spec(spec).with_funds(U256::from(1_000_000)).modify_tx_chained(|tx| {
                    tx.base.kind = kind;
                    tx.base.gas_limit = 100_000;
                });
            assert!(!ctx.cfg.is_amsterdam_eip8037_enabled());
            assert!(!ctx.cfg.is_amsterdam_eip2780_enabled());
            let mut evm = ctx.build_scroll();
            let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
            let initial = handler.validate_initial_tx_gas(&mut evm).unwrap();
            assert_eq!(initial.initial_regular_gas, intrinsic, "{spec:?}");
            assert_eq!(initial.initial_state_gas, 0, "{spec:?}");
            let gas = handler.tx_gas(&mut evm, &initial);
            assert_eq!(gas.reservoir(), 0, "{spec:?}");
            assert_eq!(gas.state_gas_spent(), 0, "{spec:?}");
            assert_eq!(gas.remaining(), 100_000 - intrinsic, "{spec:?}");
        }
    }
}

#[test]
fn matching_max_nonce_preserves_call_and_create_outcomes() {
    for spec in specs() {
        for (kind, limit) in [(TxKind::Call(TO), 21_000), (TxKind::Create, 53_000)] {
            let ctx = context_with_spec(spec)
                .with_funds(U256::from(1_000_000))
                .modify_tx_chained(|tx| {
                    tx.base.nonce = u64::MAX;
                    tx.base.kind = kind;
                    tx.base.gas_limit = limit;
                })
                .modify_db_chained(|db| {
                    db.cache.accounts.get_mut(&CALLER).unwrap().info.nonce = u64::MAX;
                });
            let tx = ctx.tx.clone();
            let plain = ctx.clone().build_scroll().transact(tx.clone()).unwrap();
            let inspected = ctx.build_scroll_with_inspector(NoOpInspector).inspect_tx(tx).unwrap();
            assert_eq!(plain, inspected, "{spec:?} {kind:?}");
            assert!(plain.result.is_success(), "{spec:?}");
            if kind.is_create() {
                // Revm 36's make_create_frame returns Return with no created address when
                // bump_nonce fails. Preserve that historical outcome, including intrinsic gas.
                assert!(
                    matches!(
                        plain.result,
                        revm::context::result::ExecutionResult::Success {
                            output: revm::context::result::Output::Create(_, None),
                            ..
                        }
                    ),
                    "{spec:?}"
                );
            }
            assert_eq!(plain.result.tx_gas_used(), limit);
            assert_eq!(plain.state[&CALLER].info.nonce, u64::MAX);
            let l1_fee = if spec < ScrollSpecId::CURIE { 1_012 } else { 40_000 };
            assert_eq!(plain.state[&CALLER].info.balance, U256::from(1_000_000 - limit - l1_fee));
        }
    }
}

#[test]
fn l1_messages_above_the_cap_receive_the_full_execution_budget() {
    for spec in [ScrollSpecId::TSUKI, ScrollSpecId::TSUKI_V2] {
        let limit = eip7825::TX_GAS_LIMIT_CAP + 100_000;
        // GAS returns the first frame's budget minus its own two gas. Reading it through
        // bytecode catches a reservoir split even if admission and final gas happen to pass.
        let code = Bytecode::new_raw(bytes!("5a5f5260205ff3"));
        let ctx = context_with_spec(spec)
            .modify_tx_chained(|tx| {
                tx.base.tx_type = L1_MESSAGE_TYPE;
                tx.base.gas_limit = limit;
                tx.base.gas_price = 0;
            })
            .modify_block_chained(|block| block.gas_limit = limit)
            .modify_db_chained(|db| {
                db.insert_account_info(TO, AccountInfo::default().with_code(code));
            });
        let tx = ctx.tx.clone();
        let plain = ctx.clone().build_scroll().transact(tx.clone()).unwrap();
        let inspected = ctx.build_scroll_with_inspector(NoOpInspector).inspect_tx(tx).unwrap();
        assert_eq!(plain, inspected, "{spec:?}");
        assert!(plain.result.is_success(), "{spec:?}");
        assert_eq!(
            U256::from_be_slice(plain.result.output().unwrap()),
            U256::from(limit - 21_000 - 2),
            "{spec:?}"
        );
        assert_eq!(plain.result.tx_gas_used(), 21_015, "{spec:?}");
        assert_eq!(plain.result.gas().state_gas_spent_final(), 0, "{spec:?}");
    }
}

#[test]
fn transaction_and_inspector_settle_refunds_once() {
    for spec in specs() {
        // Clear a pre-existing slot: 5,000 gas including the cold surcharge, with a
        // 4,800 refund on success. Revert drops the refund; INVALID spends the full limit.
        for (code, spent, refund, used) in [
            (bytes!("5f5f5500"), 26_004, 4_800, 21_204),
            (bytes!("5f5f555f5ffd"), 26_008, 0, 26_008),
            (bytes!("5f5f55fe"), 100_000, 0, 100_000),
        ] {
            let bytecode = Bytecode::new_raw(code.clone());
            let ctx = context_with_spec(spec)
                .with_funds(U256::from(1_000_000))
                .modify_tx_chained(|tx| tx.base.gas_limit = 100_000)
                .modify_db_chained(|db| {
                    db.insert_account_info(TO, AccountInfo::default().with_code(bytecode));
                    db.insert_account_storage(TO, U256::ZERO, U256::ONE).unwrap();
                });
            let tx = ctx.tx.clone();
            let plain = ctx.clone().build_scroll().transact(tx.clone()).unwrap();
            let inspected = ctx.build_scroll_with_inspector(NoOpInspector).inspect_tx(tx).unwrap();
            assert_eq!(plain, inspected, "{spec:?} {code}");
            assert_eq!(plain.result.gas().total_gas_spent(), spent, "{spec:?} {code}");
            assert_eq!(plain.result.gas().inner_refunded(), refund, "{spec:?} {code}");
            assert_eq!(plain.result.tx_gas_used(), used, "{spec:?} {code}");
            assert_eq!(plain.result.gas().state_gas_spent_final(), 0, "{spec:?} {code}");
            let l1_fee = if spec < ScrollSpecId::CURIE { 1_012 } else { 40_000 };
            assert_eq!(plain.state[&CALLER].info.balance, U256::from(1_000_000 - used - l1_fee));
            assert_eq!(plain.state[&CALLER].info.nonce, 1);
            assert_eq!(plain.state[&BENEFICIARY].info.balance, U256::from(used + l1_fee));
            let success = code == bytes!("5f5f5500");
            assert_eq!(plain.result.is_success(), success);
            assert_eq!(
                plain.state[&TO].storage[&U256::ZERO].present_value,
                if success { U256::ZERO } else { U256::ONE }
            );
        }
    }
}

#[test]
fn zero_calldata_bytes_keep_the_feynman_floor_price() {
    for spec in specs() {
        for (input, intrinsic, floor) in [
            (Bytes::from_static(&[0; 10]), 21_040, 21_100),
            (Bytes::from_static(&[1; 10]), 21_160, 21_400),
            (bytes!("00010001"), 21_040, 21_100),
        ] {
            let ctx =
                context_with_spec(spec).with_funds(U256::from(1_000_000)).modify_tx_chained(|tx| {
                    tx.base.gas_limit = 30_000;
                    tx.base.data = input;
                });
            let tx = ctx.tx.clone();
            let mut evm = ctx.build_scroll();
            let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
            let initial = handler.validate_initial_tx_gas(&mut evm).unwrap();
            assert_eq!(initial.initial_total_gas(), intrinsic, "{spec:?}");
            let floor = if spec >= ScrollSpecId::FEYNMAN { floor } else { 0 };
            assert_eq!(initial.floor_gas, floor, "{spec:?}");
            let result = evm.transact(tx).unwrap().result;
            assert!(result.is_success(), "{spec:?}");
            assert_eq!(result.tx_gas_used(), intrinsic.max(floor), "{spec:?}");
        }
    }
}
