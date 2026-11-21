//! `wasi:cli`: what a command is started with, its standard streams, and how
//! it ends.

use super::Call;
use super::io::{Input, Output};
use super::wasi::cli::{
    environment, exit, stderr, stdin, stdout, terminal_input, terminal_output, terminal_stderr,
    terminal_stdin, terminal_stdout,
};
use crate::resource::Error;
use crate::resource::stream::{LineBuffered, OutputStream};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use wasmtime::component::Resource;
use wasmtime::{Result, format_err};

/// A standard output stream as the guest holds it.
///
/// Its bytes leave the VM a line at a time, however the guest cuts them up
/// and whenever it asks for them to be flushed: programs flush after every
/// piece they write, and each trip out costs. What is held back goes out
/// when the guest waits for anything, and when it ends.
struct Lines(Arc<Mutex<LineBuffered>>);

impl OutputStream for Lines {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        self.0.lock().write(bytes)
    }

    fn room(&self) -> Result<usize, Error> {
        self.0.lock().room()
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

impl environment::Host for Call<'_> {
    fn get_environment(&mut self) -> Result<Vec<(String, String)>> {
        Ok(self.env.clone())
    }

    fn get_arguments(&mut self) -> Result<Vec<String>> {
        Ok(self.args.clone())
    }

    fn initial_cwd(&mut self) -> Result<Option<String>> {
        Ok(None)
    }
}

impl exit::Host for Call<'_> {
    fn exit(&mut self, status: Result<(), ()>) -> Result<()> {
        self.exit_code = Some(if status.is_ok() { 0 } else { 1 });
        // Unwinds out of the guest; the caller reads the code from `Ctx`.
        Err(format_err!("guest called exit"))
    }

    fn exit_with_code(&mut self, code: u8) -> Result<()> {
        self.exit_code = Some(code.into());
        Err(format_err!("guest called exit"))
    }
}

impl stdin::Host for Call<'_> {
    fn get_stdin(&mut self) -> Result<Resource<Input>> {
        let stream = Input(self.stdin.clone());
        Ok(self.table.push(stream)?)
    }
}

impl stdout::Host for Call<'_> {
    fn get_stdout(&mut self) -> Result<Resource<Output>> {
        let stream = Output(Arc::new(Mutex::new(Lines(self.stdout.clone()))));
        Ok(self.table.push(stream)?)
    }
}

impl stderr::Host for Call<'_> {
    fn get_stderr(&mut self) -> Result<Resource<Output>> {
        let stream = Output(Arc::new(Mutex::new(Lines(self.stderr.clone()))));
        Ok(self.table.push(stream)?)
    }
}

// Nothing is a terminal: there are no terminal resources to hand out.
impl terminal_input::Host for Call<'_> {}

impl terminal_input::HostTerminalInput for Call<'_> {
    fn drop(&mut self, terminal: Resource<terminal_input::TerminalInput>) -> Result<()> {
        self.table.delete(terminal)?;
        Ok(())
    }
}

impl terminal_output::Host for Call<'_> {}

impl terminal_output::HostTerminalOutput for Call<'_> {
    fn drop(&mut self, terminal: Resource<terminal_output::TerminalOutput>) -> Result<()> {
        self.table.delete(terminal)?;
        Ok(())
    }
}

impl terminal_stdin::Host for Call<'_> {
    fn get_terminal_stdin(&mut self) -> Result<Option<Resource<terminal_input::TerminalInput>>> {
        Ok(None)
    }
}

impl terminal_stdout::Host for Call<'_> {
    fn get_terminal_stdout(&mut self) -> Result<Option<Resource<terminal_output::TerminalOutput>>> {
        Ok(None)
    }
}

impl terminal_stderr::Host for Call<'_> {
    fn get_terminal_stderr(&mut self) -> Result<Option<Resource<terminal_output::TerminalOutput>>> {
        Ok(None)
    }
}
