//! Finding the addresses that go with a name.
//!
//! The name servers to ask are told at boot (`config::Network`). A name
//! that is an address written out needs nobody asked.

use super::Error;
use crate::net;
use alloc::vec::Vec;
use smoltcp::socket::dns::{self, GetQueryResultError, QueryHandle};
use smoltcp::wire::{DnsQueryType, IpAddress};

/// A question put to the name servers, and its answer once it is in.
pub struct Lookup {
    /// The question, while it is open.
    query: Option<QueryHandle>,
    /// The answer, once known.
    outcome: Option<Result<Vec<[u8; 4]>, Error>>,
}

/// Parses an IPv4 address in dotted form.
fn literal(text: &str) -> Option<[u8; 4]> {
    let mut address = [0; 4];
    let mut parts = text.split('.');
    for byte in &mut address {
        *byte = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(address)
}

impl Lookup {
    /// Starts finding the IPv4 addresses of `name`. Does not wait for the
    /// answer: see `outcome`.
    pub fn start(name: &str) -> Result<Self, Error> {
        if let Some(address) = literal(name) {
            return Ok(Self {
                query: None,
                outcome: Some(Ok(alloc::vec![address])),
            });
        }
        net::with(|stack| {
            let resolver = stack.resolver.ok_or(Error::NotFound)?;
            let socket = stack.sockets.get_mut::<dns::Socket>(resolver);
            let query = socket
                .start_query(stack.interface.context(), name, DnsQueryType::A)
                .map_err(|_| Error::Invalid)?;
            Ok(Self {
                query: Some(query),
                outcome: None,
            })
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Looks whether the answer is in. Afterwards, `answered` says.
    fn look(&mut self) {
        let Some(query) = self.query else {
            return;
        };
        let result = net::quietly(|stack| {
            let socket = stack.sockets.get_mut::<dns::Socket>(stack.resolver?);
            Some(socket.get_query_result(query))
        })
        .flatten();
        let outcome = match result {
            Some(Err(GetQueryResultError::Pending)) => return,
            Some(Ok(addresses)) => Ok(addresses
                .iter()
                .map(|&IpAddress::Ipv4(address)| address.octets())
                .collect()),
            Some(Err(GetQueryResultError::Failed)) | None => Err(Error::NotFound),
        };
        // The stack has let go of the question along with the answer.
        self.query = None;
        self.outcome = Some(outcome);
    }

    /// Whether the answer is in.
    pub fn answered(&mut self) -> bool {
        self.look();
        self.outcome.is_some()
    }

    /// The addresses, `Error::NotFound` if the name has none or nobody
    /// could say, or `Error::WouldBlock` while the answer is not in.
    pub fn answer(&mut self) -> Result<&[[u8; 4]], Error> {
        self.look();
        match &self.outcome {
            None => Err(Error::WouldBlock),
            Some(Ok(addresses)) => Ok(addresses),
            Some(Err(error)) => Err(*error),
        }
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        if let Some(query) = self.query {
            net::with(|stack| {
                if let Some(resolver) = stack.resolver {
                    stack
                        .sockets
                        .get_mut::<dns::Socket>(resolver)
                        .cancel_query(query);
                }
            });
        }
    }
}
