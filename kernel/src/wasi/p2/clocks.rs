//! `wasi:clocks`.

use super::Call;
use super::io::Pollable;
use super::wasi::clocks::{monotonic_clock, wall_clock};
use crate::resource::clock;
use wasmtime::Result;
use wasmtime::component::Resource;

impl monotonic_clock::Host for Call<'_> {
    fn now(&mut self) -> Result<u64> {
        Ok(clock::monotonic())
    }

    fn resolution(&mut self) -> Result<u64> {
        Ok(clock::resolution())
    }

    fn subscribe_instant(&mut self, when: u64) -> Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::at(when))?)
    }

    fn subscribe_duration(&mut self, span: u64) -> Result<Resource<Pollable>> {
        let when = clock::monotonic().saturating_add(span);
        Ok(self.table.push(Pollable::at(when))?)
    }
}

fn datetime(nanoseconds: u64) -> wall_clock::Datetime {
    wall_clock::Datetime {
        seconds: nanoseconds / 1_000_000_000,
        nanoseconds: (nanoseconds % 1_000_000_000) as u32,
    }
}

impl wall_clock::Host for Call<'_> {
    fn now(&mut self) -> Result<wall_clock::Datetime> {
        Ok(datetime(clock::realtime()))
    }

    fn resolution(&mut self) -> Result<wall_clock::Datetime> {
        Ok(datetime(clock::resolution()))
    }
}
