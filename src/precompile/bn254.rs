use revm::precompile::{
    bn254::{self, run_pair, PAIR_ELEMENT_LEN},
    EthPrecompileResult, PrecompileHalt,
};

pub mod pair {
    use super::*;

    use crate::precompile::addresses;
    pub use bn254::pair::{ISTANBUL_PAIR_BASE, ISTANBUL_PAIR_PER_POINT};
    use revm::precompile::{Precompile, PrecompileId};

    /// The number of pairing inputs per pairing operation. If the inputs provided to the precompile
    /// call are < 4, we append (G1::infinity, G2::generator) until we have the required no. of
    /// inputs.
    const BERNOULLI_LEN_LIMIT: usize = 4;

    /// The Bn254 pair precompile with BERNOULLI input rules.
    pub const BERNOULLI: Precompile =
        Precompile::new(PrecompileId::Bn254Pairing, addresses::BN254_PAIRING, bernoulli_precompile);

    revm::precompile::eth_precompile_fn!(bernoulli_precompile, bernoulli_run);

    /// The bernoulli Bn254 pair precompile implementation.
    ///
    /// # Errors
    /// - `PrecompileHalt::Other("BN128PairingInputOverflow: input overflow".into())` if the input
    ///   length is greater than 768 bytes.
    fn bernoulli_run(input: &[u8], gas_limit: u64) -> EthPrecompileResult {
        if input.len() > BERNOULLI_LEN_LIMIT * PAIR_ELEMENT_LEN {
            return Err(PrecompileHalt::Other("BN128PairingInputOverflow: input overflow".into()));
        }
        run_pair(input, ISTANBUL_PAIR_PER_POINT, ISTANBUL_PAIR_BASE, gas_limit)
    }

    /// The Bn254 pair precompile in FEYNMAN hardfork.
    pub const FEYNMAN: Precompile = bn254::pair::ISTANBUL;
}
