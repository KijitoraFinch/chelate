//! Boot-time configuration: what the VM's launcher says on the kernel command
//! line.
//!
//!   chelate.arg=<value>         an argument for the guest program; repeat
//!                               for more, in order
//!   chelate.env.<NAME>=<value>  an environment variable for it
//!
//!   chelate.net=<address>/<bits>[,<gateway>]
//!                               the VM's place on the network: its IPv4
//!                               address, how many bits of it name the
//!                               network, and where to send what is not on
//!                               that network
//!   chelate.dns=<address>       a server to ask for the addresses that go
//!                               with names; repeat for more
//!   chelate.listen=<port>       a TCP port to take connections on, for a
//!                               program that cannot make sockets itself
//!                               (WASI preview 1). It finds the listening
//!                               socket open as descriptor 4, in
//!                               non-blocking mode; repeat for 5, 6, ...
//!
//!   chelate.verbose             have the kernel say what it is doing on the
//!                               diagnostic serial port, and what the run
//!                               cost at the end. Without it the kernel only
//!                               speaks up there when something is wrong.
//!
//! A value with spaces goes in double quotes: `chelate.arg="two words"`.
//! Everything else on the line is ignored. VMMs add words of their own, in
//! places they choose, so nothing here depends on position.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub struct Config {
    /// The guest program's arguments, its name first.
    pub args: Vec<String>,
    /// Its environment, each entry as `NAME=value`.
    pub env: Vec<String>,
    pub network: Option<Network>,
    /// The TCP ports to listen on for it.
    pub listen: Vec<u16>,
}

pub struct Network {
    pub address: [u8; 4],
    /// How many leading bits of the address name the network.
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    /// Who to ask for the addresses that go with names.
    pub name_servers: Vec<[u8; 4]>,
}

/// Whether the command line asks for `chelate.verbose`. Separate from
/// `parse` because it is needed first, before there is a heap.
pub fn verbose(command_line: &str) -> bool {
    command_line
        .split(' ')
        .any(|word| word == "chelate.verbose")
}

/// What the guest program is told its own name is. It has no file name.
const PROGRAM_NAME: &str = "guest";

pub fn parse(command_line: &str) -> Config {
    let mut config = Config {
        args: alloc::vec![PROGRAM_NAME.to_string()],
        env: Vec::new(),
        network: None,
        listen: Vec::new(),
    };
    let mut name_servers = Vec::new();
    for word in words(command_line) {
        if let Some(value) = word.strip_prefix("chelate.arg=") {
            config.args.push(value.to_string());
        } else if let Some(variable) = word.strip_prefix("chelate.env.") {
            if variable.contains('=') {
                config.env.push(variable.to_string());
            }
        } else if let Some(value) = word.strip_prefix("chelate.net=") {
            config.network = network(value);
            if config.network.is_none() {
                println!("ignoring chelate.net={value}: not <address>/<bits>[,<gateway>]");
            }
        } else if let Some(value) = word.strip_prefix("chelate.dns=") {
            match address(value) {
                Some(server) => name_servers.push(server),
                None => println!("ignoring chelate.dns={value}: not an address"),
            }
        } else if let Some(value) = word.strip_prefix("chelate.listen=") {
            match value.parse() {
                Ok(port) => config.listen.push(port),
                Err(_) => println!("ignoring chelate.listen={value}: not a port number"),
            }
        }
    }
    match &mut config.network {
        Some(network) => network.name_servers = name_servers,
        None if !name_servers.is_empty() => println!("ignoring chelate.dns: no chelate.net"),
        None => {}
    }
    config
}

/// Splits a command line at spaces, except inside double quotes, which are
/// removed.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for character in line.chars() {
        match character {
            '"' => quoted = !quoted,
            ' ' if !quoted => {
                if !word.is_empty() {
                    words.push(core::mem::take(&mut word));
                }
            }
            _ => word.push(character),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Parses `<address>/<bits>[,<gateway>]`.
fn network(text: &str) -> Option<Network> {
    let (place, gateway) = match text.split_once(',') {
        Some((place, gateway)) => (place, Some(address(gateway)?)),
        None => (text, None),
    };
    let (host, prefix) = place.split_once('/')?;
    let prefix = prefix.parse().ok().filter(|&bits: &u8| bits <= 32)?;
    Some(Network {
        address: address(host)?,
        prefix,
        gateway,
        name_servers: Vec::new(),
    })
}

/// Parses an IPv4 address in dotted form.
fn address(text: &str) -> Option<[u8; 4]> {
    let mut address = [0; 4];
    let mut parts = text.split('.');
    for byte in &mut address {
        *byte = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(address)
}
