# scroll-revm

scroll-revm is an implementation of Scroll's EVM, utilizing the [revm](https://github.com/bluealloy/revm) library—a Rust-based Ethereum Virtual Machine (EVM) implementation. This project adopts an SDK-like pattern, allowing us to override and extend the EVM functionality with Scroll specific logic cleanly and efficiently.

## Overview

The goal of scroll-revm is to provide a flexible and maintainable solution for integrating [reth](https://github.com/paradigmxyz/reth) with the scroll-revm EVM, offering a seamless way to adapt and evolve the EVM implementation as required by Scroll's rollup environment. By leveraging revm's public API, scroll-revm makes it possible to introduce custom modifications and optimizations specific to Scroll, while maintaining compatibility with the original revm codebase.

## Features

- **Rust-based EVM:** Built on top of the revm EVM implementation, offering efficient performance and compatibility with the Ethereum ecosystem.
- **SDK-Like Structure:** Provides an easy-to-use interface for overriding and extending specific components of Scroll's EVM.
- **Modular and Maintainable:** Designed to keep the codebase clean, modular, and easy to maintain, making future updates and changes straightforward.

## Rust toolchains

CI uses Rust **1.99.1** for Clippy, documentation, feature checks, and the RISC-V
`no_std` check. Tests also run on 1.99.1. Rustfmt uses **nightly-2026-03-17**
for the repository's unstable formatting options. This matrix does not establish
compatibility with downstream prover guest toolchains; those require separate
guest builds and commitment regeneration when adopting this revision.

Use these explicit versions when reproducing CI, for example:

```sh
RUSTFLAGS=-Dwarnings cargo +1.99.1 clippy --locked --workspace --all-targets --all-features
cargo +1.99.1 test --locked --all-features
cargo +nightly-2026-03-17 fmt --all --check
```

Update the pins deliberately when the consuming repositories change toolchains;
floating `stable` or `nightly` channels can introduce new lints independently of
the execution/prover build environments.

## Reth v2.8.1 compatibility

The adapter pins `revm 43.0.3`, `revm-primitives 43.0.0`, `revm-inspector 43.0.3`,
and `alloy-evm 0.39.0` (Alloy 2; Rust 1.94.1 minimum). All Scroll fork mappings,
gas prices, and activation boundaries are retained. Amsterdam state gas and runtime
pricing are not enabled.

Consumers must update their dependency pins together. Instruction functions now
return `InstructionExecResult`, and static opcode costs are provided separately
by `make_scroll_gas_table`. Precompile failures use `PrecompileOutput::halt` for
non-fatal halts, while database failures remain fatal errors. The precompile
provider requires Alloy's `BlockEnvironment` and a `'static` transaction type;
`warm_addresses` returns an address set. `transfer::precompile()` returns an owned
dynamic precompile because Alloy no longer supports cloning or globally sharing
dynamic precompiles. Inspecting execution requires an inspector such as
`NoOpInspector` instead of `()`.

Revm now validates state and deducts the caller in `Handler::validate`, before
`pre_execution`. The L1 oracle refresh therefore runs in the state validation hook,
before the L1 fee balance check and deduction. L1 messages retain their entire
execution gas budget even when their gas limit exceeds the EIP-7825 admission cap.

## TsukiV2 BLOCKHASH pricing

TsukiV2 activates [EIP-7709](https://eips.ethereum.org/EIPS/eip-7709). An in-window
`BLOCKHASH` retains its 20 gas base cost and additionally pays the ordinary SLOAD
cost for the EIP-2935 history slot: 2120 gas total when cold, or 120 when warm.
The slot shares warming and revert semantics with SLOAD and transaction access
lists. The history account's warmth is unchanged, and no contract code is executed.
This follows EIP-7709's rule that only SLOAD effects apply, including when a client
internally resolves the value through the system contract's `get` entry point:
that internal resolution must not leave the account warm as a normal CALL would.
Queries outside the last 256 ancestors still return zero for 20 gas without a
storage access. Earlier forks, including Tsuki, retain the fixed 20 gas charge.

This uses the `TSUKI_V2` spec selection; no activation timestamp is added in
this crate. Chains must have EIP-2935 history populated for at least 256 blocks
before activation, or enable both EIPs at genesis as permitted by EIP-7709.
