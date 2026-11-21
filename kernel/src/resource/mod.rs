//! What a guest program can hold and use: streams, files, clocks, random
//! numbers and sockets.
//!
//! This layer is typed and knows nothing of any WASI version's calling
//! convention. Each WASI version is a thin skin over it (`crate::wasi`):
//! preview 1 flattens these types into numbered file descriptors, and
//! preview 2 hands them out much as they are.
//!
//! Operations here do not wait. A stream takes or gives what it can right
//! now, as in preview 2; waiting until it can do more is a separate step.

pub mod clock;
pub mod fs;
pub mod names;
pub mod random;
pub mod stream;
pub mod tcp;
pub mod udp;

/// Why an operation on a resource failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device or the host behind the resource failed.
    Io,
    /// The VM has no source of entropy attached.
    NoEntropy,
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    /// The request makes no sense for this resource.
    Invalid,
    /// Out of memory for file contents.
    NoSpace,
    /// Nothing can be done right now. Later there may be.
    WouldBlock,
    /// The other side of a connection is gone.
    Closed,
    /// The VM has no network, or was not told its address.
    NoNetwork,
    /// Too large to go in one piece.
    TooLarge,
}
