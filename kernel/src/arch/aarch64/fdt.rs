//! Machine discovery from the devicetree.

use super::psci;
use crate::platform::{
    Console, Interrupt, InterruptController, Platform, Region, VirtioMmio, WallClock,
};
use arrayvec::ArrayVec;

/// Builds the platform description from the devicetree at `dtb`.
///
/// # Safety
///
/// `dtb` must point to a valid devicetree blob.
pub unsafe fn discover(dtb: *const u8) -> Platform {
    unsafe extern "C" {
        static _head: u8;
        static _end: u8;
    }
    let image = Region {
        start: &raw const _head as usize,
        size: &raw const _end as usize - &raw const _head as usize,
    };

    // Nothing can be reported this early: the console is found in here.
    let fdt = unsafe { fdt::Fdt::from_ptr(dtb) }.unwrap_or_else(|_| super::power_off());

    let mut ram = ArrayVec::new();
    for region in fdt.memory().regions() {
        let _ = ram.try_push(Region {
            start: region.starting_address as usize,
            size: region.size.unwrap_or(0),
        });
    }

    let mut reserved = ArrayVec::new();
    reserved.push(image);
    reserved.push(Region {
        start: dtb as usize,
        size: fdt.total_size(),
    });
    for region in fdt.memory_reservations() {
        let _ = reserved.try_push(Region {
            start: region.address() as usize,
            size: region.size(),
        });
    }

    let mut console = Console::None;
    let mut interrupt_controller = InterruptController::None;
    let mut wall_clock = None;
    let mut virtio_mmio = ArrayVec::new();
    for node in fdt.all_nodes() {
        let Some(compatible) = node.compatible() else {
            continue;
        };
        if compatible.all().any(|c| c == "arm,gic-v3") {
            // The distributor, then the redistributors.
            let mut regions = node.reg().into_iter().flatten();
            if let (Some(distributor), Some(redistributor)) = (regions.next(), regions.next()) {
                interrupt_controller = InterruptController::GicV3 {
                    distributor: distributor.starting_address as usize,
                    redistributor: redistributor.starting_address as usize,
                };
            }
            continue;
        }
        let Some(reg) = node.reg().and_then(|mut regions| regions.next()) else {
            continue;
        };
        let base = reg.starting_address as usize;
        if compatible.all().any(|c| c == "arm,pl011") {
            console = Console::Pl011 { base };
        } else if compatible.all().any(|c| c == "ns16550a") {
            // Firecracker's serial port.
            console = Console::Ns16550Mmio { base };
        } else if compatible.all().any(|c| c == "arm,pl031") {
            wall_clock = Some(WallClock::Pl031 { base });
        } else if compatible.all().any(|c| c == "virtio,mmio") {
            let _ = virtio_mmio.try_push(VirtioMmio {
                base,
                size: reg.size.unwrap_or(0),
                interrupt: node.property("interrupts").and_then(|p| interrupt(p.value)),
            });
        }
    }

    if let Some(method) = fdt
        .find_node("/psci")
        .and_then(|node| node.property("method"))
        .and_then(|property| property.as_str())
    {
        psci::set_conduit(match method {
            "smc" => psci::Conduit::Smc,
            _ => psci::Conduit::Hvc,
        });
    }

    // The devicetree stays where it is for the life of the kernel (it is in
    // `reserved`), so text inside it can be borrowed for as long.
    let command_line: &'static str = fdt
        .find_node("/chosen")
        .and_then(|node| node.property("bootargs"))
        .and_then(|property| property.as_str())
        .map(|text| unsafe { &*(text as *const str) })
        .unwrap_or("");

    Platform {
        ram,
        reserved,
        image,
        console,
        interrupt_controller,
        wall_clock,
        command_line,
        virtio_mmio,
        unusable_ram: 0,
    }
}

/// Reads an interrupt in the form a GIC's devicetree binding gives: three
/// big-endian words, for the kind, the number within the kind, and how the
/// line signals.
fn interrupt(cells: &[u8]) -> Option<Interrupt> {
    let word = |index: usize| {
        let bytes = cells.get(index * 4..index * 4 + 4)?;
        Some(u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    let (kind, number, flags) = (word(0)?, word(1)?, word(2)?);
    Some(Interrupt {
        // Shared interrupts come after the 32 private to each CPU.
        number: match kind {
            0 => 32 + number,
            _ => return None,
        },
        // 1 is "rising edge" and 2 "falling edge"; 4 and 8 are levels.
        edge: flags & 0x3 != 0,
    })
}
