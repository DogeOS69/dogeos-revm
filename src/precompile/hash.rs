use super::{addresses, precompile_not_implemented};

use revm::precompile::hash;

pub mod sha256 {
    use super::*;
    use revm::precompile::{Precompile, PrecompileId};

    /// The SHA256 precompile is not implemented in the Shanghai hardfork.
    pub const SHANGHAI: Precompile =
        precompile_not_implemented(PrecompileId::Sha256, addresses::SHA256);

    /// The bernoulli SHA256 precompile implementation with address.
    pub const BERNOULLI: Precompile = hash::SHA256;
}

pub mod ripemd160 {
    use super::*;
    use revm::precompile::{Precompile, PrecompileHalt, PrecompileId};

    /// The shanghai RIPEMD160 precompile is not implemented in the Shanghai hardfork.
    ///
    /// This precompile is not implemented and will return `PrecompileHalt::Other("Precompile not
    /// implemented".into())`.
    pub const SHANGHAI: Precompile =
        precompile_not_implemented(PrecompileId::Ripemd160, addresses::RIPEMD160);

    /// The maximum length of the input for the RIPEMD160 precompile in the TSUKI hardfork.
    ///
    /// The only use case is for calculating the P2PKH address of a public key, which is hashed by
    /// RIPEMD160 after being hashed by SHA256. The length of the input is therefore limited to 32
    /// bytes, which is the length of a SHA256 hash.
    ///
    /// Though the RIPEMD160 precompile can accept inputs of arbitrary length, the TSUKI hardfork
    /// limits the input length to 32 bytes to prevent potential denial-of-service attacks.
    pub const TSUKI_LEN_LIMIT: usize = 32;

    /// The TSUKI RIPEMD160 is enabled.
    pub const TSUKI: Precompile = Precompile::new(
        PrecompileId::Ripemd160,
        addresses::RIPEMD160,
        |input, gas_limit, reservoir| {
            if input.len() > TSUKI_LEN_LIMIT {
                return Ok(revm::precompile::PrecompileOutput::halt(
                    PrecompileHalt::other_static(
                        "Ripemd160InputOverflow: ripemd160 input overflow",
                    ),
                    reservoir,
                ));
            }
            Ok(revm::precompile::call_eth_precompile(
                hash::ripemd160_run,
                input,
                gas_limit,
                reservoir,
            ))
        },
    );
}
