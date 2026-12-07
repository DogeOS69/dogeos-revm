//! Handler related to Scroll chain.

use crate::{exec::ScrollContextTr, l1block::L1BlockInfo, transaction::ScrollTxTr, ScrollSpecId};
use revm::{
    context::{
        result::{
            ExecutionResult, FromStringError, HaltReason, InvalidHeader, InvalidTransaction,
            ResultGas,
        },
        transaction::AccessListItemTr,
        Block, Cfg, ContextTr, JournalTr, Transaction,
    },
    context_interface::{
        journaled_state::account::JournaledAccountTr, transaction::TransactionType,
    },
    handler::{
        post_execution, pre_execution, validation, EthFrame, EvmTr, EvmTrError, FrameResult,
        FrameTr, Handler, MainnetHandler,
    },
    inspector::{Inspector, InspectorEvmTr, InspectorHandler},
    interpreter::{
        interpreter::EthInterpreter, interpreter_action::FrameInit, Gas, GasTracker,
        InitialAndFloorGas,
    },
    primitives::{hardfork::SpecId, U256},
};
use std::{boxed::Box, format, string::ToString};

/// The Scroll handler.
pub struct ScrollHandler<EVM, ERROR, FRAME> {
    pub mainnet: MainnetHandler<EVM, ERROR, FRAME>,
}

impl<EVM, ERROR, FRAME> ScrollHandler<EVM, ERROR, FRAME> {
    pub fn new() -> Self {
        Self { mainnet: MainnetHandler::default() }
    }
}

impl<EVM, ERROR, FRAME> Default for ScrollHandler<EVM, ERROR, FRAME> {
    fn default() -> Self {
        Self::new()
    }
}

/// Configure the handler for the Scroll chain.
///
/// The trait modifies the following handlers:
/// - `validate_env` - Copies the mainnet environment/transaction validation for the mapped Ethereum
///   spec, with Scroll-specific handling for L1 messages (EIP-7825 cap exemption), the Euclid
///   EIP-7702 activation boundary, and rejection of custom transaction types other than L1
///   messages.
/// - `validate_initial_tx_gas` - Computes intrinsic and floor gas from the configured Scroll gas
///   parameters instead of deriving them from the mapped Ethereum spec, with Feynman's EIP-7623
///   activation boundary.
/// - `validate_against_state_and_deduct_caller` - Refreshes `L1BlockInfo` through the journal for
///   every fee-charged transaction, then validates and deducts the transaction fee including L1
///   cost from the caller's balance.
/// - `tx_gas` - Keeps the full execution gas budget for L1 messages above the transaction gas cap,
///   without activating Amsterdam's state gas reservoir.
/// - `last_frame_result` - Overrides the logic for gas refund in the case the transaction is a L1
///   message.
/// - `eip7623_check_gas_floor` - Skips the EIP-7623 floor gas charge in the case the transaction is
///   a L1 message.
/// - `refund` - Overrides the logic for gas refund in the case the transaction is a L1 message.
/// - `reimburse_caller` - Skips returning unused gas to the caller in the case the transaction is a
///   L1 message, as its gas is not charged upfront.
/// - `post_execution.reward_beneficiary` - Overrides the logic to reward the beneficiary with the
///   gas fee and skip rewarding in case the transaction is a L1 message.
/// - `execution_result` - Zeroes the EIP-7623 floor gas on the returned [`ResultGas`] in the case
///   the transaction is a L1 message, so the receipt-facing gas used reflects the spent gas.
impl<EVM, ERROR, FRAME> Handler for ScrollHandler<EVM, ERROR, FRAME>
where
    EVM: EvmTr<Context: ScrollContextTr, Frame = FRAME>,
    ERROR: EvmTrError<EVM> + From<InvalidTransaction>,
    FRAME: FrameTr<FrameResult = FrameResult, FrameInit = FrameInit>,
{
    type Evm = EVM;
    type Error = ERROR;
    type HaltReason = HaltReason;

    #[inline]
    fn validate_env(&self, evm: &mut Self::Evm) -> Result<(), Self::Error> {
        // Preserve revm 36 admission rules while adapting to revm 43's execution interfaces.

        let context = evm.ctx_ref();

        let spec_id: SpecId = context.cfg().spec().into();
        if spec_id.is_enabled_in(SpecId::MERGE) && context.block().prevrandao().is_none() {
            return Err(InvalidHeader::PrevrandaoNotSet.into());
        }
        if spec_id.is_enabled_in(SpecId::CANCUN) &&
            context.block().blob_excess_gas_and_price().is_none()
        {
            return Err(InvalidHeader::ExcessBlobGasNotSet.into());
        }

        // Mirrors revm v103 `crates/handler/src/validation.rs::validate_tx_env`

        // Check if the transaction's chain id is correct
        let tx = context.tx();
        let tx_type = tx.tx_type();

        let base_fee = if context.cfg().is_base_fee_check_disabled() {
            None
        } else {
            Some(context.block().basefee() as u128)
        };

        let tx_type = TransactionType::from(tx_type);

        // Check chain_id if config is enabled.
        // EIP-155: Simple replay attack protection
        if context.cfg().tx_chain_id_check() {
            if let Some(chain_id) = tx.chain_id() {
                if chain_id != context.cfg().chain_id() {
                    return Err(InvalidTransaction::InvalidChainId.into());
                }
            } else if !tx_type.is_legacy() && !tx_type.is_custom() {
                // Legacy transaction are the only one that can omit chain_id.
                return Err(InvalidTransaction::MissingChainId.into());
            }
        }

        // SCROLL DIVERGENCE: L1 messages are exempt from the EIP-7825 transaction gas limit cap;
        // their gas limit is set on L1 and remains bounded only by the block gas limit below.
        if !tx.is_l1_msg() {
            // EIP-7825: Transaction Gas Limit Cap
            let cap = context.cfg().tx_gas_limit_cap();
            if tx.gas_limit() > cap {
                return Err(InvalidTransaction::TxGasLimitGreaterThanCap {
                    gas_limit: tx.gas_limit(),
                    cap,
                }
                .into());
            }
        }

        let disable_priority_fee_check = context.cfg().is_priority_fee_check_disabled();

        match tx_type {
            TransactionType::Legacy => {
                validation::validate_legacy_gas_price(tx.gas_price(), base_fee)?;
            }
            TransactionType::Eip2930 => {
                // Enabled in BERLIN hardfork
                if !spec_id.is_enabled_in(SpecId::BERLIN) {
                    return Err(InvalidTransaction::Eip2930NotSupported.into());
                }
                validation::validate_legacy_gas_price(tx.gas_price(), base_fee)?;
            }
            TransactionType::Eip1559 => {
                if !spec_id.is_enabled_in(SpecId::LONDON) {
                    return Err(InvalidTransaction::Eip1559NotSupported.into());
                }
                validate_priority_fee_for_tx(tx, base_fee, disable_priority_fee_check)?;
            }
            TransactionType::Eip4844 => {
                if !spec_id.is_enabled_in(SpecId::CANCUN) {
                    return Err(InvalidTransaction::Eip4844NotSupported.into());
                }

                validate_priority_fee_for_tx(tx, base_fee, disable_priority_fee_check)?;

                validation::validate_eip4844_tx(
                    tx.blob_versioned_hashes(),
                    tx.max_fee_per_blob_gas(),
                    context.block().blob_gasprice().unwrap_or_default(),
                    context.cfg().max_blobs_per_tx(),
                )?;
            }
            TransactionType::Eip7702 => {
                // SCROLL DIVERGENCE: EIP-7702 activates with Scroll's Euclid hardfork rather
                // than the mapped Ethereum spec (all current Scroll specs map to Shanghai,
                // which would reject EIP-7702 as pre-Prague).
                // Check if EIP-7702 transaction is enabled.
                if !context.cfg().spec().is_enabled_in(ScrollSpecId::EUCLID) {
                    return Err(InvalidTransaction::Eip7702NotSupported.into());
                }

                validate_priority_fee_for_tx(tx, base_fee, disable_priority_fee_check)?;

                let auth_list_len = tx.authorization_list_len();
                // The transaction is considered invalid if the length of authorization_list is
                // zero.
                if auth_list_len == 0 {
                    return Err(InvalidTransaction::EmptyAuthorizationList.into());
                }
            }
            TransactionType::Custom => {
                // SCROLL DIVERGENCE: the L1 message is the only supported custom transaction type.
                if !tx.is_l1_msg() {
                    return Err(
                        InvalidTransaction::Str("unsupported transaction type".into()).into()
                    );
                }
            }
        };

        // Check if gas_limit is more than block_gas_limit
        if !context.cfg().is_block_gas_limit_disabled() &&
            tx.gas_limit() > context.block().gas_limit()
        {
            return Err(InvalidTransaction::CallerGasLimitMoreThanBlock.into());
        }

        // EIP-3860: Limit and meter initcode. Still valid with EIP-7907 and increase of initcode
        // size.
        if spec_id.is_enabled_in(SpecId::SHANGHAI) &&
            tx.kind().is_create() &&
            tx.input().len() > context.cfg().max_initcode_size()
        {
            return Err(InvalidTransaction::CreateInitCodeSizeLimit.into());
        }

        Ok(())
    }

    #[inline]
    fn validate_initial_tx_gas(
        &self,
        evm: &mut Self::Evm,
    ) -> Result<InitialAndFloorGas, Self::Error> {
        let ctx = evm.ctx_ref();
        let tx = ctx.tx();

        // Mirrors the access-list accounting in revm v103's
        // `crates/handler/src/validation.rs::validate_initial_tx_gas`.

        let mut accounts = 0;
        let mut storages = 0;
        // legacy is only tx type that does not have access list.
        if tx.tx_type() != TransactionType::Legacy {
            (accounts, storages) = tx
                .access_list()
                .map(|al| {
                    al.fold((0, 0), |(mut num_accounts, mut num_storage_slots), item| {
                        num_accounts += 1;
                        num_storage_slots += item.storage_slots().count();

                        (num_accounts, num_storage_slots)
                    })
                })
                .unwrap_or_default();
        }

        // SCROLL DIVERGENCE: use configured gas parameters instead of deriving mainnet
        // parameters from the mapped Ethereum spec. This preserves Euclid's EIP-7702 and
        // Feynman's EIP-7623 gas overrides while Scroll specs map to Ethereum Shanghai.
        let mut gas = ctx.cfg().gas_params().initial_tx_gas(
            tx.input(),
            tx.kind().is_create(),
            accounts as u64,
            storages as u64,
            tx.authorization_list_len() as u64,
            None,
        );

        // Mirrors revm v103 `crates/handler/src/validation.rs::validate_initial_tx_gas`,
        // with Feynman's EIP-7623 activation boundary.

        if ctx.cfg().is_eip7623_disabled() || !ctx.cfg().spec().is_enabled_in(ScrollSpecId::FEYNMAN)
        {
            gas.floor_gas = 0
        }

        // Additional check to see if limit is big enough to cover initial gas.
        if gas.initial_total_gas() > tx.gas_limit() {
            return Err(InvalidTransaction::CallGasCostMoreThanGasLimit {
                gas_limit: tx.gas_limit(),
                initial_gas: gas.initial_total_gas(),
            }
            .into());
        }

        // EIP-7623: Increase calldata cost
        // floor gas should be less than gas limit.
        if ctx.cfg().spec().is_enabled_in(ScrollSpecId::FEYNMAN) && gas.floor_gas > tx.gas_limit() {
            return Err(InvalidTransaction::GasFloorMoreThanGasLimit {
                gas_floor: gas.floor_gas,
                gas_limit: tx.gas_limit(),
            }
            .into());
        };

        Ok(gas)
    }

    #[inline]
    fn tx_gas(&self, evm: &mut Self::Evm, gas: &InitialAndFloorGas) -> GasTracker {
        let limit = evm.ctx_ref().tx().gas_limit();
        // The EIP-7825 cap is an admission rule for ordinary transactions. L1 messages are
        // exempt and must receive their entire execution budget, without a state gas reservoir.
        GasTracker::new(limit, limit - gas.initial_total_gas(), 0)
    }

    #[inline]
    fn validate_against_state_and_deduct_caller(
        &self,
        evm: &mut Self::Evm,
        _init_and_floor_gas: &mut InitialAndFloorGas,
    ) -> Result<(), Self::Error> {
        // Refresh the L1BlockInfo from the L1 gas price oracle for every fee-charged transaction
        // (neither an L1 message nor a system transaction): oracle values may change between
        // transactions in a block.
        if !evm.ctx().tx().is_l1_msg() && !evm.ctx().tx().is_system_tx() {
            let spec = evm.ctx().cfg().spec();
            let l1_block_info = L1BlockInfo::try_fetch_from_journal(evm.ctx().journal_mut(), spec)?;
            evm.ctx().chain_mut().l1_block_info = l1_block_info;
        }

        // load caller's account.
        let ctx_ref = evm.ctx_ref();
        let caller = ctx_ref.tx().caller();
        let is_l1_msg = ctx_ref.tx().is_l1_msg();
        let is_system_tx = ctx_ref.tx().is_system_tx();
        let spec = ctx_ref.cfg().spec();
        let is_eip3607_disabled = ctx_ref.cfg().is_eip3607_disabled();

        let ctx = if !spec.is_enabled_in(ScrollSpecId::TSUKI_V2) {
            // Before TsukiV2, the mainnet check and deduction run first and the L1 fee is then
            // checked against the remaining balance.
            if !is_l1_msg {
                validate_and_deduct_caller::<_, ERROR>(evm.ctx())?;
            }

            let ctx = evm.ctx();
            if !is_l1_msg && !is_system_tx {
                let tx_l1_cost = tx_l1_cost::<_, ERROR>(ctx, spec)?;
                let mut caller_account = ctx.journal_mut().load_account_mut(caller)?;

                if tx_l1_cost > *caller_account.balance() {
                    return Err(InvalidTransaction::LackOfFundForMaxFee {
                        fee: tx_l1_cost.into(),
                        balance: (*caller_account.balance()).into(),
                    }
                    .into());
                }

                caller_account.decr_balance(tx_l1_cost);
            }
            ctx
        } else {
            // Validate total spending against the original balance before any deduction.
            let tx_l1_cost = if !is_l1_msg && !is_system_tx {
                let ctx = evm.ctx();
                let balance = *ctx.journal_mut().load_account_mut(caller)?.balance();
                let tx_l1_cost = tx_l1_cost::<_, ERROR>(ctx, spec)?;

                let required_balance = ctx
                    .tx()
                    .max_balance_spending()?
                    .checked_add(tx_l1_cost)
                    .ok_or(InvalidTransaction::OverflowPaymentInTransaction)?;

                if required_balance > balance {
                    return Err(InvalidTransaction::LackOfFundForMaxFee {
                        fee: required_balance.into(),
                        balance: balance.into(),
                    }
                    .into());
                }

                tx_l1_cost
            } else {
                U256::ZERO
            };

            // execute normal checks and transaction processing logic for non-l1-msgs
            if !is_l1_msg {
                validate_and_deduct_caller::<_, ERROR>(evm.ctx())?;
            }

            let ctx = evm.ctx();
            if !is_l1_msg && !is_system_tx {
                // Deduct the L1 data fee after validating total spending.
                ctx.journal_mut().load_account_mut(caller)?.decr_balance(tx_l1_cost);
            }
            ctx
        };

        // execute l1 msg checks
        if is_l1_msg {
            // Load caller's account (with code for EIP-3607 check).
            let (tx, journal) = ctx.tx_journal_mut();
            let mut caller_account = journal.load_account_with_code_mut(caller)?;

            // Note: we skip the balance check at pre-execution level if the transaction is a
            // L1 message and Euclid is enabled. This means the L1 message will reach execution
            // stage in revm and revert with `OutOfFunds` in the first frame, but still be included
            // in the block.
            let skip_balance_check = tx.is_l1_msg() && spec.is_enabled_in(ScrollSpecId::EUCLID);
            if !skip_balance_check {
                let max_balance_spending = tx.max_balance_spending()?;
                if max_balance_spending > *caller_account.balance() {
                    return Err(InvalidTransaction::LackOfFundForMaxFee {
                        fee: Box::new(max_balance_spending),
                        balance: Box::new(*caller_account.balance()),
                    }
                    .into());
                }
            }

            // EIP-3607: Reject transactions from senders with deployed code.
            //
            // We check the sender of the L1 message is a EOA on the L2.
            // If the sender is a (delegated) EOA on the L1, it should be a (delegated) EOA
            // on the L2.
            // If the sender is a contract on the L1, address aliasing assures with high probability
            // that the L2 sender would be an EOA.
            if !is_eip3607_disabled {
                // Allow EOAs whose code is a valid delegation designation,
                // i.e. 0xef0100 || address, to continue to originate transactions.
                if caller_account.code().map(|b| !b.is_empty() && !b.is_eip7702()).unwrap_or(false)
                {
                    return Err(InvalidTransaction::RejectCallerWithCode.into());
                }
            }

            // Bump the nonce for calls. Nonce for CREATE will be bumped in `make_create_frame`.
            if tx.kind().is_call() {
                // Nonce is already checked
                caller_account.bump_nonce();
            }
            // touch account so we know it is changed.
            caller_account.touch();
        }
        Ok(())
    }

    #[inline]
    fn last_frame_result(
        &mut self,
        evm: &mut Self::Evm,
        frame_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
        parent_gas: &mut GasTracker,
    ) -> Result<(), Self::Error> {
        let instruction_result = frame_result.interpreter_result().result;
        let gas = frame_result.gas_mut();
        let remaining = gas.remaining();
        let refunded = gas.refunded();

        // Spend the gas limit. Gas is reimbursed when the tx returns successfully.
        *gas = Gas::new_spent_with_reservoir(evm.ctx().tx().gas_limit(), 0);

        if instruction_result.is_ok_or_revert() {
            gas.erase_cost(remaining);
        }

        // do not refund l1 messages.
        if !evm.ctx().tx().is_l1_msg() && instruction_result.is_ok() {
            gas.record_refund(refunded);
        }

        // Both revm execution paths carry the settled frame gas into post-execution. Keep the
        // transaction tracker consistent; it must not charge or settle the frame a second time.
        *parent_gas = *gas.tracker();
        Ok(())
    }

    #[inline]
    fn eip7623_check_gas_floor(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
        init_and_floor_gas: InitialAndFloorGas,
    ) {
        // skip floor gas check for l1 messages.
        if evm.ctx().tx().is_l1_msg() {
            return;
        }
        self.mainnet.eip7623_check_gas_floor(evm, exec_result, init_and_floor_gas)
    }

    #[inline]
    fn refund(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
        eip7702_refund: i64,
    ) -> Result<(), Self::Error> {
        // skip refund for l1 messages
        if evm.ctx().tx().is_l1_msg() {
            return Ok(());
        }
        post_execution::refund(
            evm.ctx_ref().cfg().gas_params(),
            exec_result.gas_mut(),
            eip7702_refund,
        );
        Ok(())
    }

    #[inline]
    fn reimburse_caller(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
    ) -> Result<(), Self::Error> {
        // L1 messages are not charged for gas upfront, so there is no unused gas to return.
        if evm.ctx().tx().is_l1_msg() {
            return Ok(());
        }
        self.mainnet.reimburse_caller(evm, exec_result)
    }

    fn reward_beneficiary(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
    ) -> Result<(), Self::Error> {
        let ctx = evm.ctx();

        // If the transaction is an L1 message, we do not need to reward the beneficiary as the
        // transaction has already been paid for on L1.
        if ctx.tx().is_l1_msg() {
            return Ok(());
        }

        // fetch the effective gas price.
        let block = ctx.block();
        let effective_gas_price = U256::from(ctx.tx().effective_gas_price(block.basefee() as u128));

        // load beneficiary's account.
        let beneficiary = block.beneficiary();

        // calculate the L1 cost of the transaction.
        let l1_cost = if !ctx.tx().is_system_tx() {
            tx_l1_cost::<_, ERROR>(ctx, ctx.cfg().spec())?
        } else {
            U256::from(0)
        };

        // reward the beneficiary with the gas fee including the L1 cost of the transaction and mark
        // the account as touched.
        let gas = exec_result.gas();

        let reward =
            effective_gas_price.saturating_mul(U256::from(gas.used())).saturating_add(l1_cost);
        ctx.journal_mut().balance_incr(beneficiary, reward)?;

        Ok(())
    }

    #[inline]
    fn execution_result(
        &mut self,
        evm: &mut Self::Evm,
        result: <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
        mut result_gas: ResultGas,
    ) -> Result<ExecutionResult<Self::HaltReason>, Self::Error> {
        // L1 messages are exempt from EIP-7623: zero the floor gas on the returned
        // gas object so `ExecutionResult::gas_used()` reports the spent gas.
        if evm.ctx().tx().is_l1_msg() {
            result_gas.set_floor_gas(0);
        }
        self.mainnet.execution_result(evm, result, result_gas)
    }
}

impl<EVM, ERROR> InspectorHandler for ScrollHandler<EVM, ERROR, EthFrame<EthInterpreter>>
where
    EVM: InspectorEvmTr<
        Context: ScrollContextTr,
        Frame = EthFrame<EthInterpreter>,
        Inspector: Inspector<<<Self as Handler>::Evm as EvmTr>::Context, EthInterpreter>,
    >,
    ERROR: EvmTrError<EVM>,
{
    type IT = EthInterpreter;
}

/// Validates and deducts ordinary caller fees with revm 36's nonce boundary behavior.
#[inline]
fn validate_and_deduct_caller<CTX: ScrollContextTr, ERROR>(ctx: &mut CTX) -> Result<(), ERROR>
where
    ERROR: From<InvalidTransaction> + From<<CTX::Db as revm::Database>::Error>,
{
    let (block, tx, cfg, journal, _, _) = ctx.all_mut();
    let mut caller = journal.load_account_with_code_mut(tx.caller())?.data;
    // Revm 43 newly rejects matching MAX nonces before deduction. Preserve revm 36's historical
    // behavior: CALL keeps the nonce at MAX, while CREATE returns without creating an account.
    // Every other nonce and the EIP-3607 code check still use upstream validation.
    let matching_max_nonce = tx.nonce() == u64::MAX && caller.account().info.nonce == u64::MAX;
    pre_execution::validate_account_nonce_and_code(
        &caller.account().info,
        tx.nonce(),
        cfg.is_eip3607_disabled(),
        cfg.is_nonce_check_disabled() || matching_max_nonce,
    )?;
    let new_balance = pre_execution::calculate_caller_fee(*caller.balance(), tx, block, cfg)?;
    caller.set_balance(new_balance);
    if tx.kind().is_call() {
        caller.bump_nonce();
    }
    Ok(())
}

/// Calculates the L1 data fee of a fee-charged transaction.
#[inline]
fn tx_l1_cost<CTX: ScrollContextTr, ERROR: FromStringError>(
    ctx: &CTX,
    spec: ScrollSpecId,
) -> Result<U256, ERROR> {
    let Some(rlp_bytes) = ctx.tx().rlp_bytes() else {
        return Err(ERROR::from_string(
            "[SCROLL] Failed to load transaction rlp_bytes.".to_string(),
        ));
    };

    ctx.chain()
        .l1_block_info
        .try_calculate_tx_l1_cost(
            rlp_bytes,
            spec,
            ctx.tx().compression_ratio(),
            ctx.tx().compressed_size(),
        )
        .map_err(|err| ERROR::from_string(format!("[SCROLL] Failed to calculate L1 fee: {err}")))
}

// Mirrors revm v103 `crates/handler/src/validation.rs::validate_priority_fee_for_tx`.
#[inline]
fn validate_priority_fee_for_tx<TX: Transaction>(
    tx: &TX,
    base_fee: Option<u128>,
    disable_priority_fee_check: bool,
) -> Result<(), InvalidTransaction> {
    validation::validate_priority_fee_tx(
        tx.max_fee_per_gas(),
        tx.max_priority_fee_per_gas().unwrap_or_default(),
        base_fee,
        disable_priority_fee_check,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::ScrollBuilder,
        l1block::{L1_BASE_FEE_SLOT, L1_GAS_PRICE_ORACLE_ADDRESS},
        test_utils::{
            context, context_with_spec, ScrollContextTestUtils, BENEFICIARY, CALLER, L1_DATA_COST,
            MIN_TRANSACTION_COST, TO,
        },
    };
    use std::boxed::Box;

    use revm::{
        context::result::EVMError,
        handler::EthFrame,
        interpreter::{CallOutcome, InstructionResult, InterpreterResult},
        state::{AccountInfo, Bytecode},
        Database, ExecuteEvm,
    };
    use revm_primitives::{bytes, TxKind};
    use rstest::rstest;

    #[rstest]
    #[case::call(TxKind::Call(TO), 21_000)]
    #[case::create(TxKind::Create, 53_000)]
    fn test_validate_lacking_funds(
        #[case] kind: TxKind,
        #[case] gas_limit: u64,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let value = U256::from(100);
        let required_balance = U256::from(gas_limit) + value + L1_DATA_COST;
        let initial_balance = required_balance - U256::ONE;
        let ctx = context_with_spec(ScrollSpecId::TSUKI_V2)
            .with_funds(initial_balance)
            .modify_tx_chained(|tx| {
                tx.base.kind = kind;
                tx.base.gas_limit = gas_limit;
                tx.base.value = value;
            });
        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();

        assert_eq!(
            crate::test_utils::validate_and_prepare(&handler, &mut evm),
            Err(EVMError::Transaction(InvalidTransaction::LackOfFundForMaxFee {
                fee: Box::new(required_balance),
                balance: Box::new(initial_balance),
            }))
        );
        let caller = evm.ctx_mut().journal_mut().load_account(CALLER)?;
        assert_eq!(caller.info.balance, initial_balance);
        assert_eq!(caller.info.nonce, 0);

        Ok(())
    }

    #[test]
    fn test_load_account() -> Result<(), Box<dyn core::error::Error>> {
        let ctx = context().with_funds(MIN_TRANSACTION_COST + L1_DATA_COST);
        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
        crate::test_utils::validate_and_prepare(&handler, &mut evm)?;

        let l1_block_info = evm.ctx().chain.l1_block_info.clone();
        assert_ne!(l1_block_info, L1BlockInfo::default());

        // Fetching the L1 block info must not load the oracle into the journal, which would
        // make it warm for the transaction.
        assert!(!evm.ctx().journal_mut().evm_state().contains_key(&L1_GAS_PRICE_ORACLE_ADDRESS));

        Ok(())
    }

    #[test]
    fn test_l1_block_info_sees_uncommitted_oracle_update() -> Result<(), Box<dyn core::error::Error>>
    {
        // Oracle code that sets the L1 base fee slot to 1_000_000.
        let oracle_code = Bytecode::new_raw(bytes!("620f424060015500"));
        let ctx = context().with_funds(U256::from(1_000_000)).modify_db_chained(|db| {
            db.insert_account_info(
                L1_GAS_PRICE_ORACLE_ADDRESS,
                AccountInfo {
                    code_hash: oracle_code.hash_slow(),
                    code: Some(oracle_code),
                    ..Default::default()
                },
            )
        });
        let mut update_tx = ctx.tx.clone();
        update_tx.base.kind = TxKind::Call(L1_GAS_PRICE_ORACLE_ADDRESS);
        update_tx.base.gas_limit = 100_000;
        let mut next_tx = ctx.tx.clone();
        next_tx.base.nonce = 1;
        let mut evm = ctx.build_scroll();

        // Execute both transactions without committing the first one to the database.
        assert!(evm.transact_one(update_tx)?.is_success());
        assert!(evm.transact_one(next_tx)?.is_success());
        let db_base_fee =
            evm.ctx().db_mut().storage(L1_GAS_PRICE_ORACLE_ADDRESS, L1_BASE_FEE_SLOT)?;
        assert_eq!(db_base_fee, U256::from(10_000));

        assert_eq!(evm.ctx().chain.l1_block_info.l1_base_fee, U256::from(1_000_000));

        Ok(())
    }

    #[rstest]
    #[case::call(TxKind::Call(TO), 21_000)]
    #[case::create(TxKind::Create, 53_000)]
    fn test_exact_upfront_balance(
        #[case] kind: TxKind,
        #[case] gas_limit: u64,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let value = U256::from(100);
        let initial_balance = U256::from(gas_limit) + value + L1_DATA_COST;
        let ctx = context_with_spec(ScrollSpecId::TSUKI_V2)
            .with_funds(initial_balance)
            .modify_tx_chained(|tx| {
                tx.base.kind = kind;
                tx.base.gas_limit = gas_limit;
                tx.base.value = value;
            });
        let tx = ctx.tx.clone();
        let mut evm = ctx.build_scroll();

        let result = evm.transact(tx)?;

        assert!(result.result.is_success());
        let caller = &result.state[&CALLER].info;
        assert_eq!(caller.balance, U256::ZERO);
        assert_eq!(caller.nonce, 1);

        Ok(())
    }

    #[test]
    fn test_last_frame_result() -> Result<(), Box<dyn core::error::Error>> {
        let ctx = context();

        let mut evm = ctx.build_scroll();
        let mut handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
        let mut gas = Gas::new(21000);
        gas.set_refund(10);
        gas.set_spent(10);
        let mut result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: InstructionResult::Return,
                output: Default::default(),
                gas,
            },
            0..0,
        ));
        handler.last_frame_result(&mut evm, &mut result, &mut Default::default())?;

        assert_eq!(result.gas(), &gas);

        Ok(())
    }

    #[test]
    fn test_refund() -> Result<(), Box<dyn core::error::Error>> {
        let ctx = context();

        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
        let mut gas = Gas::new(21000);
        gas.set_refund(10);
        gas.set_spent(10);
        let mut result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: InstructionResult::Return,
                output: Default::default(),
                gas,
            },
            0..0,
        ));
        handler.refund(&mut evm, &mut result, 0)?;

        gas.set_refund(2);
        assert_eq!(result.gas(), &gas);

        Ok(())
    }

    #[test]
    fn test_reward_beneficiary() -> Result<(), Box<dyn core::error::Error>> {
        let ctx = context().with_funds(MIN_TRANSACTION_COST + L1_DATA_COST);

        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();
        let gas = Gas::new_spent_with_reservoir(21000, 0);
        let mut result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: InstructionResult::Return,
                output: Default::default(),
                gas,
            },
            0..0,
        ));
        crate::test_utils::validate_and_prepare(&handler, &mut evm)?;
        handler.reward_beneficiary(&mut evm, &mut result)?;

        let ctx = evm.ctx_mut();
        let beneficiary = ctx.journal_mut().load_account(BENEFICIARY)?;
        assert_eq!(beneficiary.info.balance, MIN_TRANSACTION_COST + L1_DATA_COST);

        Ok(())
    }

    #[rstest]
    #[case::call(TxKind::Call(TO), 21_000)]
    #[case::create(TxKind::Create, 53_000)]
    fn test_upfront_balance_overflow(
        #[case] kind: TxKind,
        #[case] gas_limit: u64,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let ctx = context_with_spec(ScrollSpecId::TSUKI_V2)
            .with_funds(U256::MAX)
            .modify_tx_chained(|tx| {
                tx.base.kind = kind;
                tx.base.gas_limit = gas_limit;
                // Gas and value fit exactly, but adding the L1 fee overflows.
                tx.base.value = U256::MAX - U256::from(gas_limit);
            });
        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();

        assert_eq!(
            crate::test_utils::validate_and_prepare(&handler, &mut evm),
            Err(EVMError::Transaction(InvalidTransaction::OverflowPaymentInTransaction))
        );
        let caller = evm.ctx_mut().journal_mut().load_account(CALLER)?;
        assert_eq!(caller.info.balance, U256::MAX);
        assert_eq!(caller.info.nonce, 0);

        Ok(())
    }

    #[rstest]
    #[case::call(TxKind::Call(TO), 21_000)]
    #[case::create(TxKind::Create, 53_000)]
    fn test_upfront_balance_overflow_before_tsuki_v2(
        #[case] kind: TxKind,
        #[case] gas_limit: u64,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let ctx =
            context_with_spec(ScrollSpecId::TSUKI).with_funds(U256::MAX).modify_tx_chained(|tx| {
                tx.base.kind = kind;
                tx.base.gas_limit = gas_limit;
                tx.base.value = U256::MAX - U256::from(gas_limit);
            });
        let mut evm = ctx.build_scroll();
        let handler = ScrollHandler::<_, EVMError<_>, EthFrame<_>>::new();

        // The mainnet check never adds the L1 fee, and the remaining balance covers it.
        crate::test_utils::validate_and_prepare(&handler, &mut evm)?;
        let caller = evm.ctx_mut().journal_mut().load_account(CALLER)?;
        assert_eq!(caller.info.balance, U256::MAX - U256::from(gas_limit) - L1_DATA_COST);
        assert_eq!(caller.info.nonce, u64::from(kind.is_call()));

        Ok(())
    }
}
