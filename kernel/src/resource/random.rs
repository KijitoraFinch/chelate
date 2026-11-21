//! Random numbers.
//!
//! A generator inside the VM, seeded once from the host's entropy. After the
//! seed, producing random bytes is computation: it never leaves the VM.

use super::Error;
use crate::host;
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};

pub struct Random {
    /// Seeded on first use, so a guest that needs no randomness costs nothing.
    generator: Option<ChaCha20Rng>,
    /// The state of the generator for numbers nobody may rely on.
    casual: u64,
}

impl Random {
    pub const fn new() -> Self {
        Self {
            generator: None,
            casual: 0,
        }
    }

    /// Fills `buffer` with bytes that vary but that nothing secret may rest
    /// on: what a hash table salts itself with, say. If the host's entropy
    /// has not been asked for yet, this does not ask either, and so does not
    /// leave the VM.
    pub fn fill_casually(&mut self, buffer: &mut [u8]) {
        if let Some(generator) = &mut self.generator {
            return generator.fill_bytes(buffer);
        }
        if self.casual == 0 {
            self.casual = crate::arch::monotonic_nanos() | 1;
        }
        for chunk in buffer.chunks_mut(8) {
            // SplitMix64.
            self.casual = self.casual.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut mixed = self.casual;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            mixed ^= mixed >> 31;
            chunk.copy_from_slice(&mixed.to_le_bytes()[..chunk.len()]);
        }
    }

    /// Fills `buffer` with bytes fit for cryptographic use.
    pub fn fill(&mut self, buffer: &mut [u8]) -> Result<(), Error> {
        let generator = match &mut self.generator {
            Some(generator) => generator,
            None => {
                let mut seed = [0u8; 32];
                host::entropy(&mut seed).map_err(|_| Error::NoEntropy)?;
                self.generator.insert(ChaCha20Rng::from_seed(seed))
            }
        };
        generator.fill_bytes(buffer);
        Ok(())
    }
}
