//! Virtqueues: the memory a driver and its device pass buffers through.
//!
//! A queue here is the split layout of virtio 1.x. The driver offers chains
//! of buffers; the device fills or consumes them and hands them back. Offering
//! is a write to shared memory and costs nothing. Telling the device to look
//! is a VM exit, and it is a separate step, so that any number of offers can
//! share one (see the module above for when it is taken).
//!
//! Nothing here waits. The device is asked to interrupt only while something
//! sleeps on the queue (`arm`), because an interrupt nobody sleeps on still
//! costs the host a trip into the VM.

use super::Error;
use super::transport::{FEATURE_EVENT_INDEX, Transport};
use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{Ordering, fence};

/// One entry of the descriptor table.
#[repr(C)]
struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

/// The chain continues at `next`.
const DESCRIPTOR_NEXT: u16 = 1;
/// The device writes to this buffer rather than reading it.
const DESCRIPTOR_WRITE: u16 = 2;

/// In the driver's flags: do not interrupt when a chain comes back.
const NO_INTERRUPT: u16 = 1;
/// In the device's flags: do not notify when a chain is offered.
const NO_NOTIFY: u16 = 1;

// Where things are in the driver's part (the "available ring")...
const DRIVER_FLAGS: usize = 0;
const DRIVER_INDEX: usize = 2;
const DRIVER_RING: usize = 4;
// ...and in the device's part (the "used ring").
const DEVICE_FLAGS: usize = 0;
const DEVICE_INDEX: usize = 2;
const DEVICE_RING: usize = 4;

/// A piece of memory for the device to read or to write.
#[derive(Clone, Copy)]
pub struct Buffer {
    address: usize,
    length: usize,
    device_writes: bool,
}

impl Buffer {
    /// For the device to read.
    pub fn readable(bytes: &[u8]) -> Self {
        Self::new(bytes.as_ptr() as usize, bytes.len(), false)
    }

    /// For the device to write.
    pub fn writable(bytes: &mut [u8]) -> Self {
        Self::new(bytes.as_mut_ptr() as usize, bytes.len(), true)
    }

    fn new(address: usize, length: usize, device_writes: bool) -> Self {
        // The device takes physical addresses. Under the identity map a
        // kernel address is one. Memory in a `vm` mapping (a guest's linear
        // memory, say) is not, and is not even physically contiguous.
        assert!(
            address + length <= crate::vm::BASE,
            "I/O buffer outside the identity map"
        );
        assert!(length > 0 && length <= u32::MAX as usize);
        Self {
            address,
            length,
            device_writes,
        }
    }
}

pub struct Queue {
    index: u16,
    size: u16,
    /// Whether notifications are steered by event indexes rather than flags.
    event_index: bool,
    /// The descriptor table, then the driver's part, then the device's.
    memory: NonNull<u8>,
    layout: Layout,
    driver: usize,
    device: usize,
    /// The descriptors not in use, chained through `next`.
    free_head: u16,
    free: u16,
    /// How many chains have been offered, modulo 2^16...
    offered: u16,
    /// ...how many of them the device has been told about or did not need
    /// telling...
    announced: u16,
    /// ...and how many have been taken back.
    returned: u16,
}

// SAFETY: the queue owns its memory.
unsafe impl Send for Queue {}

impl Queue {
    /// Sets up queue `index` of the device behind `transport`, with `wanted`
    /// entries (a power of two) or as many as the device allows. `features`
    /// is what `Transport::negotiate` returned.
    pub fn new(
        transport: &mut Transport,
        features: u64,
        index: u16,
        wanted: u16,
    ) -> Result<Self, Error> {
        let size = wanted.min(transport.select_queue(index));
        if size == 0 || !size.is_power_of_two() {
            return Err(Error::Unsupported("the device lacks a queue"));
        }
        let entries = usize::from(size);
        let driver = entries * size_of::<Descriptor>();
        let device = (driver + DRIVER_RING + 2 * entries + 2).next_multiple_of(4);
        let end = device + DEVICE_RING + 8 * entries + 2;
        let layout = Layout::from_size_align(end, 4096).unwrap();
        // SAFETY: the layout has a non-zero size.
        let memory = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(Error::NoMemory)?;

        let mut queue = Self {
            index,
            size,
            event_index: features & FEATURE_EVENT_INDEX != 0,
            memory,
            layout,
            driver,
            device,
            free_head: 0,
            free: size,
            offered: 0,
            announced: 0,
            returned: 0,
        };
        for id in 0..size {
            // SAFETY: `id` is within the table.
            unsafe { (*queue.descriptor(id)).next = id + 1 };
        }
        // No interrupts, except while something sleeps on the queue.
        queue.disarm();

        let base = memory.as_ptr() as usize;
        transport.enable_queue(size, base, base + driver, base + device);
        Ok(queue)
    }

    pub fn index(&self) -> u16 {
        self.index
    }

    /// Offers the device a chain of buffers: those it reads first, then those
    /// it writes. Returns a token that `take` gives back with the chain, or
    /// `None` if the queue has no room for it.
    ///
    /// The device is not told (see `wants_notification`).
    ///
    /// # Safety
    ///
    /// The memory behind `buffers` must stay valid, and unused by anything
    /// else, until `take` returns the chain or the device is reset.
    pub unsafe fn offer(&mut self, buffers: &[Buffer]) -> Option<u16> {
        if buffers.is_empty() || buffers.len() > usize::from(self.free) {
            return None;
        }
        let head = self.free_head;
        for (i, buffer) in buffers.iter().enumerate() {
            let id = self.free_head;
            // SAFETY: the free list holds ids within the table.
            let descriptor = unsafe { &mut *self.descriptor(id) };
            self.free_head = descriptor.next;
            let mut flags = 0;
            if i + 1 < buffers.len() {
                // The next descriptor off the free list continues the chain.
                flags |= DESCRIPTOR_NEXT;
            }
            if buffer.device_writes {
                flags |= DESCRIPTOR_WRITE;
            }
            *descriptor = Descriptor {
                address: buffer.address as u64,
                length: buffer.length as u32,
                flags,
                next: self.free_head,
            };
        }
        self.free -= buffers.len() as u16;

        let slot = usize::from(self.offered % self.size);
        self.write_driver(DRIVER_RING + 2 * slot, head);
        self.offered = self.offered.wrapping_add(1);
        // The device runs on another host thread. It must see the entry
        // before it sees the index that covers it.
        fence(Ordering::SeqCst);
        self.write_driver(DRIVER_INDEX, self.offered);
        super::mark_pending();
        Some(head)
    }

    /// Whether the device has to be notified of what was offered since this
    /// was last asked. The caller notifies it if so.
    pub fn wants_notification(&mut self) -> bool {
        if self.announced == self.offered {
            return false;
        }
        // The device must see the offers before its wish is read, or both
        // sides could go to sleep on each other.
        fence(Ordering::SeqCst);
        let wanted = if self.event_index {
            // The device asks to be told once chain number `event` is
            // offered. That lies among the new offers if it is closer behind
            // `offered` than `announced` is.
            let event = self.read_device(DEVICE_RING + 8 * usize::from(self.size));
            self.offered.wrapping_sub(event).wrapping_sub(1)
                < self.offered.wrapping_sub(self.announced)
        } else {
            self.read_device(DEVICE_FLAGS) & NO_NOTIFY == 0
        };
        self.announced = self.offered;
        wanted
    }

    /// Takes back a chain the device is done with: its token, and how many
    /// bytes the device wrote into it.
    pub fn take(&mut self) -> Option<(u16, usize)> {
        fence(Ordering::SeqCst);
        if self.read_device(DEVICE_INDEX) == self.returned {
            return None;
        }
        let slot = DEVICE_RING + 8 * usize::from(self.returned % self.size);
        // SAFETY: the slot is within the device's part.
        let (head, written) = unsafe {
            let entry = self.memory.as_ptr().add(self.device + slot).cast::<u32>();
            (entry.read_volatile(), entry.add(1).read_volatile())
        };
        assert!(
            head < u32::from(self.size),
            "virtio device returned a bad chain"
        );
        let head = head as u16;
        self.returned = self.returned.wrapping_add(1);

        // Put the chain's descriptors back on the free list.
        let mut tail = head;
        let mut count = 1;
        // SAFETY: the driver wrote these descriptors, with ids within the
        // table.
        unsafe {
            while (*self.descriptor(tail)).flags & DESCRIPTOR_NEXT != 0 {
                tail = (*self.descriptor(tail)).next;
                count += 1;
            }
            (*self.descriptor(tail)).next = self.free_head;
        }
        self.free_head = head;
        self.free += count;
        Some((head, written as usize))
    }

    /// Asks the device to interrupt when it next hands a chain back. Returns
    /// false if one is waiting to be taken already, in which case there is
    /// nothing to sleep for.
    pub fn arm(&mut self) -> bool {
        if self.event_index {
            // Interrupt on handing back chain number `returned`: the next.
            self.write_driver(DRIVER_RING + 2 * usize::from(self.size), self.returned);
        } else {
            self.write_driver(DRIVER_FLAGS, 0);
        }
        // The device must see the wish before its progress is read, or both
        // sides could go to sleep on each other.
        fence(Ordering::SeqCst);
        self.read_device(DEVICE_INDEX) == self.returned
    }

    /// Takes back what `arm` asked for.
    pub fn disarm(&mut self) {
        if self.event_index {
            // As far away as it goes.
            let never = self.returned.wrapping_sub(1);
            self.write_driver(DRIVER_RING + 2 * usize::from(self.size), never);
        } else {
            self.write_driver(DRIVER_FLAGS, NO_INTERRUPT);
        }
    }

    /// Whether `take` would give a chain.
    pub fn has_returns(&self) -> bool {
        self.read_device(DEVICE_INDEX) != self.returned
    }

    /// Whether every chain offered has been taken back.
    pub fn is_idle(&self) -> bool {
        self.returned == self.offered
    }

    fn descriptor(&self, id: u16) -> *mut Descriptor {
        // SAFETY: callers pass ids within the table.
        unsafe {
            self.memory
                .as_ptr()
                .cast::<Descriptor>()
                .add(usize::from(id))
        }
    }

    fn write_driver(&mut self, offset: usize, value: u16) {
        // SAFETY: the offset is within the driver's part.
        unsafe {
            self.memory
                .as_ptr()
                .add(self.driver + offset)
                .cast::<u16>()
                .write_volatile(value)
        }
    }

    fn read_device(&self, offset: usize) -> u16 {
        // SAFETY: the offset is within the device's part.
        unsafe {
            self.memory
                .as_ptr()
                .add(self.device + offset)
                .cast::<u16>()
                .read_volatile()
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout. The device was reset
        // first (see `Transport`'s `drop`), so it no longer looks here.
        unsafe { dealloc(self.memory.as_ptr(), self.layout) };
    }
}

/// A queue for sending. It keeps each message until the device has read it,
/// so the sender does not have to wait for that.
pub struct Outbox {
    queue: Queue,
    /// What the device has yet to hand back, by token.
    held: Vec<Option<Vec<u8>>>,
}

impl Outbox {
    pub fn new(queue: Queue) -> Self {
        let held = (0..queue.size).map(|_| None).collect();
        Self { queue, held }
    }

    /// Queues `message`, which must not be empty. Gives it back if the queue
    /// is full: the device has to catch up first.
    pub fn push(&mut self, message: Vec<u8>) -> Result<(), Vec<u8>> {
        self.reclaim();
        // SAFETY: the message's memory does not move while `held` has it,
        // which is until the device hands the chain back or is reset.
        match unsafe { self.queue.offer(&[Buffer::readable(&message)]) } {
            Some(token) => {
                self.held[usize::from(token)] = Some(message);
                Ok(())
            }
            None => Err(message),
        }
    }

    /// Whether `push` would take a message.
    pub fn has_room(&mut self) -> bool {
        self.reclaim();
        self.queue.free > 0
    }

    /// Whether the device has read everything queued.
    pub fn is_idle(&mut self) -> bool {
        self.reclaim();
        self.queue.is_idle()
    }

    pub fn queue(&mut self) -> &mut Queue {
        &mut self.queue
    }

    /// Takes back the messages the device has read.
    pub fn reclaim(&mut self) {
        while let Some((token, _)) = self.queue.take() {
            self.held[usize::from(token)] = None;
        }
    }
}

/// A queue for receiving. It keeps the device supplied with buffers to write
/// messages into.
pub struct Inbox {
    queue: Queue,
    /// The buffers the device has, by token.
    lent: Vec<Option<Box<[u8]>>>,
    /// The buffers it does not have.
    spare: Vec<Box<[u8]>>,
    count: usize,
}

impl Inbox {
    /// Lends the device `count` buffers of `size` bytes each.
    pub fn new(queue: Queue, count: usize, size: usize) -> Self {
        let count = count.min(usize::from(queue.size));
        let mut inbox = Self {
            lent: (0..queue.size).map(|_| None).collect(),
            queue,
            spare: (0..count).map(|_| alloc::vec![0; size].into()).collect(),
            count,
        };
        inbox.lend();
        inbox
    }

    /// The next message, in the buffer it arrived in, with its length.
    /// Give the buffer to `recycle` afterwards.
    pub fn take(&mut self) -> Option<(Box<[u8]>, usize)> {
        let (token, written) = self.queue.take()?;
        let buffer = self.lent[usize::from(token)].take()?;
        let length = written.min(buffer.len());
        Some((buffer, length))
    }

    /// Returns a buffer from `take`. Buffers go back to the device half of
    /// them at a time, because the device has to be told about it.
    pub fn recycle(&mut self, buffer: Box<[u8]>) {
        self.spare.push(buffer);
        if self.spare.len() * 2 >= self.count {
            self.lend();
        }
    }

    pub fn queue(&mut self) -> &mut Queue {
        &mut self.queue
    }

    fn lend(&mut self) {
        while let Some(mut buffer) = self.spare.pop() {
            // SAFETY: the buffer's memory does not move while `lent` has it,
            // which is until the device hands the chain back or is reset.
            match unsafe { self.queue.offer(&[Buffer::writable(&mut buffer)]) } {
                Some(token) => self.lent[usize::from(token)] = Some(buffer),
                None => {
                    self.spare.push(buffer);
                    break;
                }
            }
        }
    }
}
