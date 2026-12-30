use std::fmt::{self, Display};

use boa_heap::Trace;
use boa_string::JsString;
use thin_vec::ThinVec;

use super::{
    Lent,
    source_info::{NativeSourceInfo, SourceInfo},
};
#[derive(Debug, Default, Clone, Trace)]
pub struct Backtrace {
    // SAFETY: Nothing in `ShadowEntry` requires trace, so this is safe.
    #[boa_heap(ignore)]
    stack: ThinVec<ShadowEntry>,
}

impl Backtrace {
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &ShadowEntry> {
        self.stack.iter()
    }
}
#[derive(Debug, Clone, Trace)]
pub enum ErrorStack {
    Position(#[boa_heap(ignore)] ShadowEntry),
    Backtrace(#[boa_heap(ignore)] Backtrace),
}

impl ErrorStack {
    pub fn backtrace(&self) -> Option<&Backtrace> {
        match self {
            Self::Backtrace(bt) => Some(bt),
            Self::Position(_) => None,
        }
    }

    pub fn position(&self) -> Option<&ShadowEntry> {
        match self {
            Self::Position(position) => Some(position),
            Self::Backtrace(bt) => bt.iter().next(),
        }
    }

    pub fn is_backtrace(&self) -> bool {
        matches!(self, Self::Backtrace(_))
    }
}
#[derive(Debug)]
pub enum ShadowEntry {
    Native {
        function_name: Option<JsString>,
        source_info: NativeSourceInfo,
    },
    Bytecode {
        pc: u32,
        /// Lent by the code block of the frame the entry stands for while it is on the stack
        /// of the VM (which pops the entry with the frame), and counted in a copy that is kept.
        source_info: Lent<SourceInfo>,
    },
}

impl Clone for ShadowEntry {
    /// An entry that owns what it holds, as a backtrace that outlives the frames must.
    fn clone(&self) -> Self {
        match self {
            Self::Native {
                function_name,
                source_info,
            } => Self::Native {
                function_name: function_name.clone(),
                source_info: *source_info,
            },
            Self::Bytecode { pc, source_info } => Self::Bytecode {
                pc: *pc,
                source_info: source_info.duplicate(),
            },
        }
    }
}

impl ShadowEntry {
    /// Create a display wrapper for this entry.
    ///
    /// # Arguments
    ///
    /// * `show_function_name` - Whether to include the function name in the output.
    pub fn display(&self, show_function_name: bool) -> DisplayShadowEntry<'_> {
        DisplayShadowEntry {
            entry: self,
            show_function_name,
        }
    }
}

/// Helper struct to format a shadow entry for display.
pub struct DisplayShadowEntry<'a> {
    entry: &'a ShadowEntry,
    show_function_name: bool,
}

impl Display for DisplayShadowEntry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.entry {
            ShadowEntry::Native {
                function_name,
                source_info,
            } => {
                if self.show_function_name {
                    if let Some(function_name) = function_name {
                        write!(f, "{}", function_name.to_std_string_escaped())?;
                    } else {
                        f.write_str("<anonymous>")?;
                    }
                }

                if let Some(loc) = source_info.as_location() {
                    write!(
                        f,
                        " (native at {}:{}:{})",
                        loc.file(),
                        loc.line(),
                        loc.column()
                    )?;
                } else {
                    f.write_str(" (native)")?;
                }
            }
            ShadowEntry::Bytecode { pc, source_info } => {
                if self.show_function_name {
                    let has_function_name = !source_info.function_name().is_empty();
                    if has_function_name {
                        write!(f, "{}", source_info.function_name().to_std_string_escaped())?;
                    } else {
                        f.write_str("<main>")?;
                    }
                }
                f.write_str(" (")?;

                source_info.map().path().fmt(f)?;

                if let Some(position) = source_info.map().find(*pc) {
                    write!(
                        f,
                        ":{}:{}",
                        position.line_number(),
                        position.column_number()
                    )?;
                } else {
                    f.write_str(":?:?")?;
                }
                f.write_str(")")?;
            }
        }
        Ok(())
    }
}
#[derive(Debug, Default, Clone)]
pub struct ShadowStack {
    stack: ThinVec<ShadowEntry>,
}

impl ShadowStack {
    pub fn push_native(
        &mut self,
        last_pc: u32,
        function_name: JsString,
        native_source_info: NativeSourceInfo,
    ) {
        // NOTE: pc points to the next opcode, so we offset by -1 to put it within range.
        let last_pc = last_pc.saturating_sub(1);

        match self.stack.last_mut() {
            Some(ShadowEntry::Bytecode { pc, .. }) => *pc = last_pc,
            Some(ShadowEntry::Native { source_info, .. }) => *source_info = native_source_info,
            _ => {}
        }
        self.stack.push(ShadowEntry::Native {
            function_name: Some(function_name),
            source_info: native_source_info,
        });
    }

    pub fn push_bytecode(&mut self, last_pc: u32, source_info: Lent<SourceInfo>) {
        // NOTE: pc points to the next opcode, so we offset by -1 to put it within range.
        let last_pc = last_pc.saturating_sub(1);

        if let Some(ShadowEntry::Bytecode { pc, .. }) = self.stack.last_mut() {
            *pc = last_pc;
        }
        self.stack
            .push(ShadowEntry::Bytecode { pc: 0, source_info });
    }

    /// 原生调用链从当前帧向外读取，影子栈从外向内保存。新帧的 PC 都为零，
    /// 只反转这次追加的后缀即可，避免为每次同步分配临时指针列表。
    #[cfg(any(feature = "jit", test))]
    #[doc(hidden)]
    pub fn push_native_chain(
        &mut self,
        newest_first: impl Iterator<Item = Lent<SourceInfo>>,
    ) -> usize {
        let start = self.stack.len();
        for info in newest_first {
            self.push_bytecode(0, info);
        }
        self.stack[start..].reverse();
        self.stack.len() - start
    }

    /// Pops the newest entry. It is not handed back: a lent entry must not leave the stack.
    pub fn pop(&mut self) {
        self.stack.pop();
    }

    /// The entries, outermost first, for a sample of the stack to read where it is.
    pub fn entries(&self) -> &[ShadowEntry] {
        &self.stack
    }

    pub fn take(&self, n: usize, last_pc: u32) -> Backtrace {
        let mut stack = self
            .stack
            .iter()
            .rev()
            .take(n)
            .rev()
            .cloned()
            .collect::<ThinVec<_>>();

        if let Some(ShadowEntry::Bytecode { pc, .. }) = stack.last_mut() {
            // NOTE: pc points to the next opcode, so we offset by -1 to put it within range.
            *pc = last_pc.saturating_sub(1);
        }
        Backtrace { stack }
    }

    pub fn take_and_push(&self, n: usize, last_pc: u32, value: ShadowEntry) -> Backtrace {
        let mut stack = self
            .stack
            .iter()
            .rev()
            .take(n)
            .rev()
            .cloned()
            .chain(std::iter::once(value))
            .collect::<ThinVec<_>>();

        let last = stack.len() - 2;
        if let Some(ShadowEntry::Bytecode { pc, .. }) = stack.get_mut(last) {
            // NOTE: pc points to the next opcode, so we offset by -1 to put it within range.
            *pc = last_pc.saturating_sub(1);
        }
        Backtrace { stack }
    }

    pub fn caller_position(&self, n: usize) -> Backtrace {
        // NOTE: We push the function that is currently executing, so skip the last one.
        let stack = self
            .stack
            .iter()
            .rev()
            .skip(1)
            .take(n)
            .rev()
            .cloned()
            .collect::<ThinVec<_>>();

        Backtrace { stack }
    }

    /// The stack below the native function that is running, as `Error.captureStackTrace` sees
    /// it: at most `n` frames, and with `skip_until`, without the newest frame of that code and
    /// those above it — or without any frame if that code is not on the stack (as V8).
    pub fn capture(&self, n: usize, skip_until: Option<&SourceInfo>) -> Backtrace {
        // NOTE: We push the function that is currently executing, so skip the last one.
        let mut frames = &self.stack[..self.stack.len().saturating_sub(1)];
        if let Some(skip_until) = skip_until {
            let found = frames.iter().rposition(|entry| {
                matches!(entry, ShadowEntry::Bytecode { source_info, .. } if source_info.ptr_eq(skip_until))
            });
            frames = &frames[..found.unwrap_or(0)];
        }
        let start = frames.len().saturating_sub(n);
        Backtrace {
            stack: frames[start..].iter().cloned().collect(),
        }
    }

    #[cfg(feature = "native-backtrace")]
    pub fn patch_last_native(&mut self, new_source_info: NativeSourceInfo) {
        let Some(ShadowEntry::Native { source_info, .. }) = self.stack.last_mut() else {
            return;
        };
        *source_info = new_source_info;
    }
}

#[test]
fn native_shadow_chain_preserves_prefix_and_source_order() {
    let mut stack = ShadowStack::default();
    let roots = [SourceInfo::default(), SourceInfo::default()];
    stack.push_bytecode(0, Lent::owned(roots[0].clone()));
    stack.push_bytecode(12, Lent::owned(roots[1].clone()));
    for length in [0, 1, 3, 8, 9, 16, 48] {
        let frames = (0..length)
            .map(|_| SourceInfo::default())
            .collect::<Vec<_>>();
        let count = stack.push_native_chain(frames.iter().rev().cloned().map(Lent::owned));
        assert_eq!(count, length);
        assert_eq!(stack.entries().len(), roots.len() + length);
        for (i, expected) in roots.iter().chain(&frames).enumerate() {
            let ShadowEntry::Bytecode { pc, source_info } = &stack.entries()[i] else {
                panic!("expected bytecode frame");
            };
            assert!(source_info.ptr_eq(expected));
            assert_eq!(*pc, if i == 0 { 11 } else { 0 });
        }
        for _ in 0..count {
            stack.pop();
        }
    }
}
