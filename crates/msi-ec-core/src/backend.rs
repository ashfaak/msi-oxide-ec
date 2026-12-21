//! Raw EC access abstraction plus a deterministic in-memory mock.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::error::{EcError, Result};

/// Byte-level access to the embedded controller.
///
/// Implementations do **no** verification, pacing or retries; that is the
/// job of [`crate::controller::EcController`].
pub trait EcBackend: Send + Sync {
    fn read_firmware_version(&self) -> Result<String>;
    fn read_byte(&self, reg: u8) -> Result<u8>;
    fn write_byte(&self, reg: u8, val: u8) -> Result<()>;

    /// Like `write_byte`, but for urgent safety writes (e.g. emergency Cooler Boost ON):
    /// if the caller times out while queued behind a stuck call, the write is NOT cancelled.
    fn write_byte_uncancelled(&self, reg: u8, val: u8) -> Result<()> {
        self.write_byte(reg, val)
    }
}

impl<B: EcBackend + ?Sized> EcBackend for &B {
    fn read_firmware_version(&self) -> Result<String> {
        (**self).read_firmware_version()
    }
    fn read_byte(&self, reg: u8) -> Result<u8> {
        (**self).read_byte(reg)
    }
    fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte(reg, val)
    }
    fn write_byte_uncancelled(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte_uncancelled(reg, val)
    }
}

impl<B: EcBackend + ?Sized> EcBackend for std::sync::Arc<B> {
    fn read_firmware_version(&self) -> Result<String> {
        (**self).read_firmware_version()
    }
    fn read_byte(&self, reg: u8) -> Result<u8> {
        (**self).read_byte(reg)
    }
    fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte(reg, val)
    }
    fn write_byte_uncancelled(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte_uncancelled(reg, val)
    }
}

impl<B: EcBackend + ?Sized> EcBackend for Box<B> {
    fn read_firmware_version(&self) -> Result<String> {
        (**self).read_firmware_version()
    }
    fn read_byte(&self, reg: u8) -> Result<u8> {
        (**self).read_byte(reg)
    }
    fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte(reg, val)
    }
    fn write_byte_uncancelled(&self, reg: u8, val: u8) -> Result<()> {
        (**self).write_byte_uncancelled(reg, val)
    }
}

// ---------------------------------------------------------------------------
// Mock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct StickyBits {
    mask: u8,
    value: u8,
}

#[derive(Debug, Clone, Copy)]
struct ReadCorruption {
    remaining: u32,
    xor: u8,
}

#[derive(Debug)]
struct MockState {
    regs: [u8; 256],
    firmware: String,
    fail_writes: u32,
    fail_reads: u32,
    fail_firmware: bool,
    sticky: HashMap<u8, StickyBits>,
    dropped_writes: HashMap<u8, u32>,
    corrupt_reads: HashMap<u8, ReadCorruption>,
    write_log: Vec<(u8, u8)>,
    read_count: u64,
}

/// Thread-safe fake EC with a 256-byte register file and fault injection.
///
/// Fault hooks (all deterministic, consumed in call order):
/// * [`fail_next_writes`](Self::fail_next_writes) / [`fail_next_reads`](Self::fail_next_reads):
///   the next N calls return `EcError::Backend`.
/// * [`set_sticky_bits`](Self::set_sticky_bits): after every write to `reg`, the
///   bits in `mask` are forced to `value` (models read-only / firmware-owned bits).
/// * [`drop_next_writes`](Self::drop_next_writes): the next N writes to `reg`
///   report success but don't latch (models an EC ignoring a write).
/// * [`corrupt_next_reads`](Self::corrupt_next_reads): the next N reads of `reg`
///   are XOR'd with a pattern (models a transient read mismatch).
#[derive(Debug)]
pub struct MockEcBackend {
    state: Mutex<MockState>,
}

impl Default for MockEcBackend {
    fn default() -> Self {
        Self::new("14C4EMS1.116")
    }
}

impl MockEcBackend {
    pub fn new(firmware: impl Into<String>) -> Self {
        Self {
            state: Mutex::new(MockState {
                regs: [0; 256],
                firmware: firmware.into(),
                fail_writes: 0,
                fail_reads: 0,
                fail_firmware: false,
                sticky: HashMap::new(),
                dropped_writes: HashMap::new(),
                corrupt_reads: HashMap::new(),
                write_log: Vec::new(),
                read_count: 0,
            }),
        }
    }

    pub fn with_registers(firmware: impl Into<String>, regs: [u8; 256]) -> Self {
        let m = Self::new(firmware);
        m.lock().regs = regs;
        m
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        // A panicking test thread must not wedge the rest of the suite.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reads a register directly, bypassing faults and counters.
    pub fn peek(&self, reg: u8) -> u8 {
        self.lock().regs[reg as usize]
    }

    /// Sets a register directly, bypassing faults, sticky bits and the write log.
    pub fn poke(&self, reg: u8, val: u8) {
        self.lock().regs[reg as usize] = val;
    }

    pub fn snapshot(&self) -> [u8; 256] {
        self.lock().regs
    }

    pub fn set_firmware(&self, fw: impl Into<String>) {
        self.lock().firmware = fw.into();
    }

    pub fn fail_firmware_reads(&self, fail: bool) {
        self.lock().fail_firmware = fail;
    }

    pub fn fail_next_writes(&self, n: u32) {
        self.lock().fail_writes = n;
    }

    pub fn fail_next_reads(&self, n: u32) {
        self.lock().fail_reads = n;
    }

    pub fn set_sticky_bits(&self, reg: u8, mask: u8, value: u8) {
        let mut s = self.lock();
        s.sticky.insert(reg, StickyBits { mask, value });
        let cur = s.regs[reg as usize];
        s.regs[reg as usize] = (cur & !mask) | (value & mask);
    }

    pub fn clear_sticky_bits(&self, reg: u8) {
        self.lock().sticky.remove(&reg);
    }

    pub fn drop_next_writes(&self, reg: u8, n: u32) {
        self.lock().dropped_writes.insert(reg, n);
    }

    pub fn corrupt_next_reads(&self, reg: u8, n: u32, xor: u8) {
        self.lock()
            .corrupt_reads
            .insert(reg, ReadCorruption { remaining: n, xor });
    }

    /// Every `(reg, val)` passed to `write_byte` that reached the register
    /// file stage (including dropped ones, excluding failed ones).
    pub fn write_log(&self) -> Vec<(u8, u8)> {
        self.lock().write_log.clone()
    }

    pub fn clear_write_log(&self) {
        self.lock().write_log.clear();
    }

    pub fn read_count(&self) -> u64 {
        self.lock().read_count
    }
}

impl EcBackend for MockEcBackend {
    fn read_firmware_version(&self) -> Result<String> {
        let s = self.lock();
        if s.fail_firmware {
            return Err(EcError::Backend(
                "mock: injected firmware read failure".into(),
            ));
        }
        Ok(s.firmware.clone())
    }

    fn read_byte(&self, reg: u8) -> Result<u8> {
        let mut s = self.lock();
        if s.fail_reads > 0 {
            s.fail_reads -= 1;
            return Err(EcError::Backend(format!(
                "mock: injected read failure at 0x{reg:02X}"
            )));
        }
        s.read_count += 1;
        let mut v = s.regs[reg as usize];
        if let Some(c) = s.corrupt_reads.get_mut(&reg) {
            if c.remaining > 0 {
                c.remaining -= 1;
                v ^= c.xor;
            }
        }
        Ok(v)
    }

    fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
        let mut s = self.lock();
        if s.fail_writes > 0 {
            s.fail_writes -= 1;
            return Err(EcError::Backend(format!(
                "mock: injected write failure at 0x{reg:02X}"
            )));
        }
        s.write_log.push((reg, val));
        if let Some(n) = s.dropped_writes.get_mut(&reg) {
            if *n > 0 {
                *n -= 1;
                return Ok(());
            }
        }
        let v = match s.sticky.get(&reg) {
            Some(st) => (val & !st.mask) | (st.value & st.mask),
            None => val,
        };
        s.regs[reg as usize] = v;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn basic_read_write() {
        let m = MockEcBackend::default();
        assert_eq!(m.read_firmware_version().unwrap(), "14C4EMS1.116");
        m.write_byte(0x10, 0xAB).unwrap();
        assert_eq!(m.read_byte(0x10).unwrap(), 0xAB);
        assert_eq!(m.peek(0x10), 0xAB);
        assert_eq!(m.write_log(), vec![(0x10, 0xAB)]);
        assert_eq!(m.read_count(), 1);
        m.write_byte(0xFF, 1).unwrap();
        assert_eq!(m.read_byte(0xFF).unwrap(), 1);
    }

    #[test]
    fn injected_failures_are_consumed() {
        let m = MockEcBackend::default();
        m.fail_next_writes(2);
        assert!(m.write_byte(1, 1).is_err());
        assert!(m.write_byte(1, 1).is_err());
        m.write_byte(1, 1).unwrap();
        m.fail_next_reads(1);
        assert!(m.read_byte(1).is_err());
        assert_eq!(m.read_byte(1).unwrap(), 1);
        m.fail_firmware_reads(true);
        assert!(m.read_firmware_version().is_err());
    }

    #[test]
    fn sticky_dropped_and_corrupted() {
        let m = MockEcBackend::default();
        m.set_sticky_bits(0x98, 0x01, 0x01);
        m.write_byte(0x98, 0x80).unwrap();
        assert_eq!(m.peek(0x98), 0x81);

        m.poke(0x20, 0x11);
        m.drop_next_writes(0x20, 1);
        m.write_byte(0x20, 0x22).unwrap();
        assert_eq!(m.peek(0x20), 0x11);
        m.write_byte(0x20, 0x22).unwrap();
        assert_eq!(m.peek(0x20), 0x22);

        m.corrupt_next_reads(0x20, 1, 0xFF);
        assert_eq!(m.read_byte(0x20).unwrap(), 0xDD);
        assert_eq!(m.read_byte(0x20).unwrap(), 0x22);
    }

    #[test]
    fn is_send_sync_and_shareable() {
        fn assert_backend<B: EcBackend + 'static>() {}
        assert_backend::<MockEcBackend>();
        assert_backend::<Arc<MockEcBackend>>();
        assert_backend::<Box<dyn EcBackend>>();

        let m = Arc::new(MockEcBackend::default());
        let handles: Vec<_> = (0..8u8)
            .map(|i| {
                let m = Arc::clone(&m);
                std::thread::spawn(move || m.write_byte(i, i).unwrap())
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        for i in 0..8u8 {
            assert_eq!(m.peek(i), i);
        }
    }
}
