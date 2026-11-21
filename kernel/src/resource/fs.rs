//! Files and directories.
//!
//! The guest sees one tree, kept in memory. It starts out as the contents of
//! a read-only image supplied by the host (a tar archive on the second block
//! device), and everything the guest changes stays in memory: the image is
//! never written. A file's bytes are used straight from the image until the
//! guest writes to that file, at which point it gets a copy of its own.
//!
//! The image is read in full, on the first operation that needs the tree, so
//! a guest that touches no files costs nothing, and once it is read no file
//! operation leaves the VM.
//!
//! FIXME: symbolic links in the image are skipped; timestamps are not kept
//! for directories; the image is held in memory whole.

use super::Error;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

type NodeId = usize;
const ROOT: NodeId = 0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Directory,
}

/// What can be asked about a file or directory.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub kind: Kind,
    /// Identifies the file within the tree.
    pub id: u64,
    pub size: u64,
    /// Nanoseconds since the Unix epoch.
    pub modified: u64,
}

/// How to open a path.
#[derive(Clone, Copy, Default)]
pub struct Open {
    /// Create a file if nothing is there.
    pub create: bool,
    /// Fail if something is there.
    pub exclusive: bool,
    /// Empty the file.
    pub truncate: bool,
    /// Fail unless it is a directory.
    pub directory: bool,
}

enum Contents {
    /// A range of the image.
    Image { start: usize, len: usize },
    /// The guest's own copy.
    Memory(Vec<u8>),
}

enum Body {
    File(Contents),
    Directory(BTreeMap<String, NodeId>),
}

struct Node {
    body: Body,
    /// The directory holding this node; the root holds itself.
    parent: NodeId,
    modified: u64,
    /// False once the node has been removed from its directory.
    linked: bool,
    /// Open descriptors. A removed node lives on until this reaches zero.
    opens: u32,
}

struct Tree {
    /// Slots are reused; `None` is a free one.
    nodes: Vec<Option<Node>>,
    image: Vec<u8>,
    /// Supplies the image the first time the tree is needed.
    load: Option<fn() -> Option<Vec<u8>>>,
}

/// A tree of files, shared by every descriptor opened in it.
#[derive(Clone)]
pub struct Filesystem(Arc<Mutex<Tree>>);

impl Filesystem {
    /// A tree that fills itself from the tar archive `load` returns, the
    /// first time anything looks inside. It starts empty if `load` has
    /// nothing to give.
    pub fn lazy(load: fn() -> Option<Vec<u8>>) -> Self {
        let root = Node {
            body: Body::Directory(BTreeMap::new()),
            parent: ROOT,
            modified: 0,
            linked: true,
            // Never freed.
            opens: 1,
        };
        Self(Arc::new(Mutex::new(Tree {
            nodes: alloc::vec![Some(root)],
            image: Vec::new(),
            load: Some(load),
        })))
    }

    /// The root directory.
    pub fn root(&self) -> Descriptor {
        self.0.lock().node_mut(ROOT).opens += 1;
        Descriptor {
            filesystem: self.clone(),
            node: ROOT,
        }
    }

    fn tree(&self) -> spin::MutexGuard<'_, Tree> {
        let mut tree = self.0.lock();
        if let Some(load) = tree.load.take()
            && let Some(image) = load()
        {
            tree.populate(image);
        }
        tree
    }
}

/// An open file or directory.
pub struct Descriptor {
    filesystem: Filesystem,
    node: NodeId,
}

impl Clone for Descriptor {
    /// Another descriptor for the same file or directory.
    fn clone(&self) -> Self {
        self.filesystem.0.lock().node_mut(self.node).opens += 1;
        Self {
            filesystem: self.filesystem.clone(),
            node: self.node,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        let mut tree = self.filesystem.0.lock();
        let node = tree.node_mut(self.node);
        node.opens -= 1;
        if node.opens == 0 && !node.linked {
            tree.nodes[self.node] = None;
        }
    }
}

impl Descriptor {
    pub fn stat(&self) -> Stat {
        self.filesystem.tree().stat(self.node)
    }

    /// Reads from `offset`, returning how many bytes; zero at the end.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        let tree = self.filesystem.tree();
        let bytes = tree.bytes(self.node)?;
        let Some(rest) = usize::try_from(offset).ok().and_then(|at| bytes.get(at..)) else {
            return Ok(0);
        };
        let len = rest.len().min(buffer.len());
        buffer[..len].copy_from_slice(&rest[..len]);
        Ok(len)
    }

    /// Writes at `offset`, growing the file as needed. `None` appends.
    /// Returns the offset just past what was written.
    pub fn write_at(&self, offset: Option<u64>, bytes: &[u8]) -> Result<u64, Error> {
        let mut tree = self.filesystem.tree();
        let data = tree.own(self.node)?;
        let start = match offset {
            Some(offset) => usize::try_from(offset).map_err(|_| Error::NoSpace)?,
            None => data.len(),
        };
        let end = start.checked_add(bytes.len()).ok_or(Error::NoSpace)?;
        if end > data.len() {
            reserve(data, end - data.len())?;
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(bytes);
        tree.node_mut(self.node).modified = super::clock::realtime();
        Ok(end as u64)
    }

    pub fn set_size(&self, size: u64) -> Result<(), Error> {
        let mut tree = self.filesystem.tree();
        let data = tree.own(self.node)?;
        let size = usize::try_from(size).map_err(|_| Error::NoSpace)?;
        if size > data.len() {
            reserve(data, size - data.len())?;
        }
        data.resize(size, 0);
        tree.node_mut(self.node).modified = super::clock::realtime();
        Ok(())
    }

    /// Says when this was last modified, for a guest that knows better than
    /// the clock does: one that copies a file together with its date.
    pub fn set_modified(&self, modified: u64) {
        self.filesystem.tree().node_mut(self.node).modified = modified;
    }

    /// The same for what is at `path`, relative to this directory.
    pub fn set_modified_at(&self, path: &str, modified: u64) -> Result<(), Error> {
        let mut tree = self.filesystem.tree();
        let node = tree.resolve(self.node, path)?;
        tree.node_mut(node).modified = modified;
        Ok(())
    }

    /// Opens `path`, relative to this directory.
    pub fn open_at(&self, path: &str, open: Open) -> Result<Descriptor, Error> {
        let mut tree = self.filesystem.tree();
        let node = match tree.resolve(self.node, path) {
            Ok(node) => {
                if open.exclusive {
                    return Err(Error::Exists);
                }
                node
            }
            Err(Error::NotFound) if open.create && !open.directory => {
                let (parent, name) = tree.resolve_parent(self.node, path)?;
                tree.insert(parent, name, Body::File(Contents::Memory(Vec::new())))?
            }
            Err(error) => return Err(error),
        };
        let is_directory = matches!(tree.node(node).body, Body::Directory(_));
        if open.directory && !is_directory {
            return Err(Error::NotDirectory);
        }
        if open.truncate {
            if is_directory {
                return Err(Error::IsDirectory);
            }
            tree.own(node)?.clear();
        }
        tree.node_mut(node).opens += 1;
        Ok(Descriptor {
            filesystem: self.filesystem.clone(),
            node,
        })
    }

    pub fn stat_at(&self, path: &str) -> Result<Stat, Error> {
        let tree = self.filesystem.tree();
        let node = tree.resolve(self.node, path)?;
        Ok(tree.stat(node))
    }

    pub fn create_directory_at(&self, path: &str) -> Result<(), Error> {
        let mut tree = self.filesystem.tree();
        if tree.resolve(self.node, path).is_ok() {
            return Err(Error::Exists);
        }
        let (parent, name) = tree.resolve_parent(self.node, path)?;
        tree.insert(parent, name, Body::Directory(BTreeMap::new()))?;
        Ok(())
    }

    /// Removes the file (or, with `directory`, the empty directory) at `path`.
    pub fn remove_at(&self, path: &str, directory: bool) -> Result<(), Error> {
        let mut tree = self.filesystem.tree();
        let node = tree.resolve(self.node, path)?;
        match &tree.node(node).body {
            Body::Directory(_) if !directory => return Err(Error::IsDirectory),
            Body::Directory(entries) if !entries.is_empty() => return Err(Error::NotEmpty),
            Body::File(_) if directory => return Err(Error::NotDirectory),
            _ => {}
        }
        if node == ROOT {
            return Err(Error::Invalid);
        }
        tree.unlink(node);
        Ok(())
    }

    /// Moves `from`, relative to this directory, to `to`, relative to
    /// `to_directory`, replacing a file that is already there.
    pub fn rename_at(&self, from: &str, to_directory: &Descriptor, to: &str) -> Result<(), Error> {
        let mut tree = self.filesystem.tree();
        let node = tree.resolve(self.node, from)?;
        let (parent, name) = tree.resolve_parent(to_directory.node, to)?;
        if node == ROOT {
            return Err(Error::Invalid);
        }
        // A directory cannot move inside itself.
        let mut ancestor = parent;
        loop {
            if ancestor == node {
                return Err(Error::Invalid);
            }
            if ancestor == ROOT {
                break;
            }
            ancestor = tree.node(ancestor).parent;
        }
        if let Ok(existing) = tree.resolve(parent, name) {
            if existing == node {
                return Ok(());
            }
            let moving_directory = matches!(tree.node(node).body, Body::Directory(_));
            match &tree.node(existing).body {
                Body::Directory(entries) if !moving_directory || !entries.is_empty() => {
                    return Err(if moving_directory {
                        Error::NotEmpty
                    } else {
                        Error::IsDirectory
                    });
                }
                Body::File(_) if moving_directory => return Err(Error::NotDirectory),
                _ => {}
            }
            tree.unlink(existing);
        }
        let name = name.to_string();
        tree.detach(node);
        tree.attach(parent, name, node);
        Ok(())
    }

    /// The directory's entries, with their names, in name order.
    pub fn entries(&self) -> Result<Vec<(String, Stat)>, Error> {
        let tree = self.filesystem.tree();
        let Body::Directory(entries) = &tree.node(self.node).body else {
            return Err(Error::NotDirectory);
        };
        Ok(entries
            .iter()
            .map(|(name, &node)| (name.clone(), tree.stat(node)))
            .collect())
    }
}

impl Tree {
    fn node(&self, id: NodeId) -> &Node {
        self.nodes[id].as_ref().expect("a live node")
    }

    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.nodes[id].as_mut().expect("a live node")
    }

    fn stat(&self, id: NodeId) -> Stat {
        let node = self.node(id);
        let (kind, size) = match &node.body {
            Body::Directory(_) => (Kind::Directory, 0),
            Body::File(Contents::Image { len, .. }) => (Kind::File, *len),
            Body::File(Contents::Memory(data)) => (Kind::File, data.len()),
        };
        Stat {
            kind,
            id: id as u64,
            size: size as u64,
            modified: node.modified,
        }
    }

    /// A file's bytes.
    fn bytes(&self, id: NodeId) -> Result<&[u8], Error> {
        match &self.node(id).body {
            Body::Directory(_) => Err(Error::IsDirectory),
            Body::File(Contents::Image { start, len }) => Ok(&self.image[*start..*start + *len]),
            Body::File(Contents::Memory(data)) => Ok(data),
        }
    }

    /// A file's bytes for changing, copied out of the image if they were
    /// still there.
    fn own(&mut self, id: NodeId) -> Result<&mut Vec<u8>, Error> {
        if let Body::File(Contents::Image { start, len }) = self.node(id).body {
            let mut copy = Vec::new();
            reserve(&mut copy, len)?;
            copy.extend_from_slice(&self.image[start..start + len]);
            self.node_mut(id).body = Body::File(Contents::Memory(copy));
        }
        match &mut self.node_mut(id).body {
            Body::File(Contents::Memory(data)) => Ok(data),
            _ => Err(Error::IsDirectory),
        }
    }

    /// Follows `path` from the directory `from`. A path cannot climb above
    /// the root, and a leading `/` means nothing: every path is relative.
    fn resolve(&self, from: NodeId, path: &str) -> Result<NodeId, Error> {
        let mut at = from;
        for name in path.split('/') {
            let Body::Directory(entries) = &self.node(at).body else {
                return Err(Error::NotDirectory);
            };
            at = match name {
                "" | "." => at,
                ".." => self.node(at).parent,
                name => *entries.get(name).ok_or(Error::NotFound)?,
            };
        }
        Ok(at)
    }

    /// Splits `path` into the directory its last name is in, which must
    /// exist, and that name.
    fn resolve_parent<'a>(&self, from: NodeId, path: &'a str) -> Result<(NodeId, &'a str), Error> {
        let path = path.trim_end_matches('/');
        let (directory, name) = match path.rsplit_once('/') {
            Some((directory, name)) => (directory, name),
            None => ("", path),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(Error::Invalid);
        }
        let parent = self.resolve(from, directory)?;
        if !matches!(self.node(parent).body, Body::Directory(_)) {
            return Err(Error::NotDirectory);
        }
        Ok((parent, name))
    }

    /// Creates a node named `name` in the directory `parent`.
    fn insert(&mut self, parent: NodeId, name: &str, body: Body) -> Result<NodeId, Error> {
        let node = Node {
            body,
            parent,
            modified: super::clock::realtime(),
            linked: true,
            opens: 0,
        };
        let id = match self.nodes.iter().position(Option::is_none) {
            Some(free) => {
                self.nodes[free] = Some(node);
                free
            }
            None => {
                self.nodes.try_reserve(1).map_err(|_| Error::NoSpace)?;
                self.nodes.push(Some(node));
                self.nodes.len() - 1
            }
        };
        self.attach(parent, name.to_string(), id);
        Ok(id)
    }

    fn attach(&mut self, parent: NodeId, name: String, id: NodeId) {
        let Body::Directory(entries) = &mut self.node_mut(parent).body else {
            unreachable!("the parent was checked to be a directory");
        };
        entries.insert(name, id);
        let node = self.node_mut(id);
        node.parent = parent;
        node.linked = true;
    }

    /// Takes a node out of its directory, leaving the node itself alone.
    fn detach(&mut self, id: NodeId) {
        let parent = self.node(id).parent;
        if let Body::Directory(entries) = &mut self.node_mut(parent).body {
            entries.retain(|_, entry| *entry != id);
        }
        self.node_mut(id).linked = false;
    }

    /// Removes a node, freeing it unless it is still open.
    fn unlink(&mut self, id: NodeId) {
        self.detach(id);
        if self.node(id).opens == 0 {
            self.nodes[id] = None;
        }
    }

    /// Fills the tree from a tar archive.
    fn populate(&mut self, image: Vec<u8>) {
        self.image = image;
        let mut at = 0;
        // A name too long for the header comes in an entry of its own, ahead
        // of the entry it belongs to.
        let mut long_name: Option<String> = None;
        while let Some(header) = self.image.get(at..at + 512) {
            if header.iter().all(|&byte| byte == 0) {
                break;
            }
            let size = octal(&header[124..136]);
            let data = at + 512;
            at = data + size.div_ceil(512) * 512;
            if data + size > self.image.len() {
                break;
            }
            let kind = header[156];
            match kind {
                // GNU long name.
                b'L' => {
                    long_name = Some(text(&self.image[data..data + size]).to_string());
                    continue;
                }
                // POSIX extended header: records of "<length> <key>=<value>\n".
                b'x' => {
                    for record in text(&self.image[data..data + size]).lines() {
                        if let Some((_, path)) = record.split_once(" path=") {
                            long_name = Some(path.to_string());
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let name = long_name.take().unwrap_or_else(|| {
                let name = text(&header[0..100]);
                let prefix = text(&header[345..500]);
                if prefix.is_empty() {
                    name.to_string()
                } else {
                    alloc::format!("{prefix}/{name}")
                }
            });
            let modified = octal(&header[136..148]) as u64 * 1_000_000_000;
            let body = match kind {
                b'0' | 0 => Body::File(Contents::Image {
                    start: data,
                    len: size,
                }),
                b'5' => Body::Directory(BTreeMap::new()),
                // Links, devices and the like.
                _ => continue,
            };
            self.place(&name, body, modified);
        }
    }

    /// Puts an archive entry at `path`, creating the directories leading to
    /// it. An entry for something that already exists is ignored.
    fn place(&mut self, path: &str, body: Body, modified: u64) {
        let mut at = ROOT;
        let mut names = path
            .split('/')
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .peekable();
        while let Some(name) = names.next() {
            let existing = match &self.node(at).body {
                Body::Directory(entries) => entries.get(name).copied(),
                Body::File(_) => return,
            };
            let last = names.peek().is_none();
            at = match existing {
                Some(node) => node,
                None => {
                    let body = if last {
                        // `body` is used at most once: `last` ends the loop.
                        match &body {
                            Body::File(Contents::Image { start, len }) => {
                                Body::File(Contents::Image {
                                    start: *start,
                                    len: *len,
                                })
                            }
                            _ => Body::Directory(BTreeMap::new()),
                        }
                    } else {
                        Body::Directory(BTreeMap::new())
                    };
                    let Ok(node) = self.insert(at, name, body) else {
                        return;
                    };
                    self.node_mut(node).modified = modified;
                    node
                }
            };
        }
    }
}

/// A NUL-padded field of a tar header as text.
/// Makes room for `more` bytes of a file's contents, if memory can be spared
/// for them.
fn reserve(data: &mut Vec<u8>, more: usize) -> Result<(), Error> {
    if !crate::heap::spare(more) {
        return Err(Error::NoSpace);
    }
    data.try_reserve(more).map_err(|_| Error::NoSpace)
}

fn text(field: &[u8]) -> &str {
    let len = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    core::str::from_utf8(&field[..len]).unwrap_or("")
}

/// A number field of a tar header: octal digits, padded with spaces or NULs.
fn octal(field: &[u8]) -> usize {
    field
        .iter()
        .filter(|byte| (b'0'..=b'7').contains(byte))
        .fold(0, |value, digit| value * 8 + (digit - b'0') as usize)
}

/// A file read from a position onwards, as a stream.
pub struct Reader {
    pub file: Descriptor,
    pub position: u64,
}

impl super::stream::InputStream for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        let count = self.file.read_at(self.position, buffer)?;
        self.position += count as u64;
        Ok(count)
    }

    fn readable(&self) -> bool {
        true
    }
}

/// A file written from a position onwards, or at its end wherever that is
/// by then, as a stream.
pub struct Writer {
    pub file: Descriptor,
    pub position: Option<u64>,
}

impl super::stream::OutputStream for Writer {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        let end = self.file.write_at(self.position, bytes)?;
        if let Some(position) = &mut self.position {
            *position = end;
        }
        Ok(bytes.len())
    }

    fn room(&self) -> Result<usize, Error> {
        Ok(usize::MAX)
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}
