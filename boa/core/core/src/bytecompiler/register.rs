use crate::vm::opcode::RegisterOperand;
use std::{cmp::Reverse, collections::BinaryHeap, mem::forget};

bitflags::bitflags! {
    #[derive(Debug, Default, Clone, Copy)]
    struct RegisterFlags: u8 {
        /// Whether the register is still in use (not deallocated).
        const USED       = 0b0000_0001;

        const PERSISTENT = 0b0000_0010;
    }
}

impl RegisterFlags {
    fn is_used(self) -> bool {
        self.contains(Self::USED)
    }
    fn is_persistent(self) -> bool {
        self.contains(Self::PERSISTENT)
    }
}

/// An entry in the [`RegisterAllocator`].
#[derive(Debug, Default)]
pub(crate) struct RegisterEntry {
    flags: RegisterFlags,
}

/// Represent a VM register.
///
/// This is intended to be passed by reference or to be moved, dropping this is a bug,
/// it should only be dropped though the [`RegisterAllocator::dealloc()`] method.
/// This doesn't apply to persistent registers.
///
/// A [`Register`] is index into the register allocator,
/// as well as an index into the per-frame register file on each [`CallFrame`](crate::vm::CallFrame).
#[derive(Debug)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct Register {
    index: u32,
    flags: RegisterFlags,
}

impl Register {
    /// The index of the [`Register`].
    pub(crate) fn index(&self) -> u32 {
        self.index
    }

    /// The index of the [`Register`] as a [`RegisterOperand`].
    pub(crate) fn variable(&self) -> RegisterOperand {
        self.index.into()
    }

    pub(crate) fn persistent(index: u32) -> Self {
        Self {
            index,
            flags: RegisterFlags::PERSISTENT,
        }
    }
}

/// Contiguous slice of temporary registers `[start .. start + count)` allocated for register-range
/// calls. Must be released through [`RegisterAllocator::dealloc_range`].
#[derive(Debug)]
pub(crate) struct RegRange {
    start: u32,
    count: u32,
}

impl RegRange {
    /// Returns the starting register operand (or register 0 when empty).
    #[inline]
    pub(crate) fn start_operand(&self) -> RegisterOperand {
        self.start.into()
    }

    /// Returns a borrowed non-owning [`Register`] handle for offset `offset < self.count`.
    #[inline]
    pub(crate) fn reg(&self, offset: u32) -> Register {
        debug_assert!(offset < self.count);
        // Persistent flag suppresses `Drop` check because `RegRange` owns deallocation.
        Register::persistent(self.start + offset)
    }
}

impl Drop for RegRange {
    fn drop(&mut self) {
        if self.count == 0 || std::thread::panicking() {
            return;
        }
        unreachable!("forgot to deallocate a register range!");
    }
}

impl Drop for Register {
    /// This method should never be called.
    /// It is used to detect when a register has not been deallocated.
    fn drop(&mut self) {
        if self.flags.is_persistent() {
            return;
        }

        // Prevent double panic.
        if std::thread::panicking() {
            return;
        }

        unreachable!("forgot to deallocate a register!")
    }
}

#[derive(Debug, Default)]
pub(crate) struct RegisterAllocator {
    registers: Vec<RegisterEntry>,
    /// High-water mark of allocated register count. `dealloc_range` may shrink `registers`
    /// back down so subsequent range calls reuse the same slots, while `finish()` must still
    /// report the maximum slot index ever emitted into bytecode.
    high_water: u32,
    /// The registers not in use, lowest first. Every local binding of a function holds a
    /// persistent register, so finding a free one by scanning `registers` made compiling a
    /// function with thousands of them (a bundle's top level) quadratic.
    free: BinaryHeap<Reverse<u32>>,
}

impl RegisterAllocator {
    pub(crate) fn alloc(&mut self) -> Register {
        if let Some(Reverse(i)) = self.free.pop() {
            let register = &mut self.registers[i as usize];
            assert!(!register.flags.is_used() && !register.flags.is_persistent());

            register.flags |= RegisterFlags::USED;
            return Register {
                index: i,
                flags: register.flags,
            };
        }

        let flags = RegisterFlags::USED;

        let index = self.registers.len() as u32;
        self.registers.push(RegisterEntry { flags });
        self.high_water = self.high_water.max(self.registers.len() as u32);

        Register { index, flags }
    }

    pub(crate) fn alloc_persistent(&mut self) -> Register {
        let mut reg = self.alloc();

        let index = reg.index();

        let register = &mut self.registers[index as usize];

        register.flags |= RegisterFlags::PERSISTENT;

        reg.flags = register.flags;
        reg
    }

    #[track_caller]
    pub(crate) fn dealloc(&mut self, reg: Register) {
        assert!(
            !reg.flags.is_persistent(),
            "Trying to deallocate a persistent register"
        );

        let register = &mut self.registers[reg.index as usize];

        assert!(
            register.flags.is_used(),
            "Cannot deallocate unused variable"
        );
        register.flags.set(RegisterFlags::USED, false);
        self.free.push(Reverse(reg.index));

        // NOTE: We should not drop it since, dropping it used to detect bugs.
        forget(reg);
    }

    /// Allocates `count` strictly contiguous temporary registers `[start .. start + count)`.
    pub(crate) fn alloc_range(&mut self, count: usize) -> RegRange {
        if count == 0 {
            return RegRange { start: 0, count: 0 };
        }
        let start = self.registers.len() as u32;
        let flags = RegisterFlags::USED;
        self.registers.reserve(count);
        for _ in 0..count {
            self.registers.push(RegisterEntry { flags });
        }
        self.high_water = self.high_water.max(self.registers.len() as u32);
        RegRange {
            start,
            count: count as u32,
        }
    }

    /// Releases a contiguous [`RegRange`] allocated by [`Self::alloc_range`].
    #[track_caller]
    pub(crate) fn dealloc_range(&mut self, range: RegRange) {
        if range.count == 0 {
            forget(range);
            return;
        }
        let start = range.start as usize;
        let end = start + range.count as usize;
        for idx in start..end {
            let entry = &mut self.registers[idx];
            assert!(
                entry.flags.is_used() && !entry.flags.is_persistent(),
                "Cannot deallocate invalid range register {idx}"
            );
            entry.flags.set(RegisterFlags::USED, false);
        }
        if end == self.registers.len() {
            self.registers.truncate(start);
        } else {
            for idx in start..end {
                self.free.push(Reverse(idx as u32));
            }
        }
        forget(range);
    }

    pub(crate) fn finish(self) -> u32 {
        for register in &self.registers {
            debug_assert!(
                !register.flags.is_used()
                    || (register.flags.is_used() && register.flags.is_persistent())
            );
        }

        self.high_water.max(self.registers.len() as u32)
    }
}
