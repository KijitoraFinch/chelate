//! `wasi:random`.

use super::Call;
use super::wasi::random::{insecure, insecure_seed, random};
use alloc::vec::Vec;
use wasmtime::{Result, bail, format_err};

/// The most random bytes one call gives. The guest names the size, and the
/// bytes are made in the kernel's memory before they reach the guest's.
const LIMIT: u64 = 1 << 20;

fn buffer(length: u64) -> Result<Vec<u8>> {
    if length > LIMIT {
        bail!("the guest asked for {length} random bytes at once");
    }
    Ok(alloc::vec![0; length as usize])
}

impl random::Host for Call<'_> {
    fn get_random_bytes(&mut self, length: u64) -> Result<Vec<u8>> {
        let mut bytes = buffer(length)?;
        // The interface has no way to say that there is no entropy to be had.
        self.random
            .fill(&mut bytes)
            .map_err(|error| format_err!("no random numbers: {error:?}"))?;
        Ok(bytes)
    }

    fn get_random_u64(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.random
            .fill(&mut bytes)
            .map_err(|error| format_err!("no random numbers: {error:?}"))?;
        Ok(u64::from_le_bytes(bytes))
    }
}

impl insecure::Host for Call<'_> {
    fn get_insecure_random_bytes(&mut self, length: u64) -> Result<Vec<u8>> {
        let mut bytes = buffer(length)?;
        self.random.fill_casually(&mut bytes);
        Ok(bytes)
    }

    fn get_insecure_random_u64(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.random.fill_casually(&mut bytes);
        Ok(u64::from_le_bytes(bytes))
    }
}

impl insecure_seed::Host for Call<'_> {
    fn insecure_seed(&mut self) -> Result<(u64, u64)> {
        let mut bytes = [0; 16];
        self.random.fill_casually(&mut bytes);
        let (first, second) = bytes.split_at(8);
        Ok((
            u64::from_le_bytes(first.try_into().unwrap()),
            u64::from_le_bytes(second.try_into().unwrap()),
        ))
    }
}
