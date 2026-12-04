use bitflags::bitflags;

pub(crate) type SlotIndex = u32;

bitflags! {
    /// Attributes of a property slot.
    #[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) struct SlotAttributes: u8 {
        const WRITABLE = 0b0000_0001;
        const ENUMERABLE = 0b0000_0010;
        const CONFIGURABLE = 0b0000_0100;
        const GET = 0b0000_1000;
        const SET = 0b0001_0000;

        const INLINE_CACHE_BITS = 0b1110_0000;
        const PROTOTYPE    = 0b0010_0000;
        const FOUND        = 0b0100_0000;
        const NOT_CACHEABLE = 0b1000_0000;
    }
}

impl SlotAttributes {
    #[inline]
    pub(crate) const fn is_accessor_descriptor(self) -> bool {
        self.contains(Self::GET) || self.contains(Self::SET)
    }

    #[inline]
    pub(crate) const fn has_get(self) -> bool {
        self.contains(Self::GET)
    }

    #[inline]
    pub(crate) const fn has_set(self) -> bool {
        self.contains(Self::SET)
    }

    #[inline]
    pub(crate) const fn writable(self) -> bool {
        self.contains(Self::WRITABLE)
    }

    #[inline]
    pub(crate) const fn enumerable(self) -> bool {
        self.contains(Self::ENUMERABLE)
    }

    #[inline]
    pub(crate) const fn configurable(self) -> bool {
        self.contains(Self::CONFIGURABLE)
    }

    /// Unified `1 property = 1 slot` storage width (accessors store one `AccessorPairCell`).
    #[inline]
    #[allow(dead_code, clippy::unused_self)]
    pub(crate) const fn width(self) -> u32 {
        1
    }

    #[inline]
    pub(crate) const fn is_cacheable(self) -> bool {
        !self.contains(Self::NOT_CACHEABLE) && self.contains(Self::FOUND)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) const fn in_prototype(self) -> bool {
        self.contains(Self::PROTOTYPE)
    }
}

/// Logical slot index (`0..property_count`) and descriptor attributes for a named property.
///
/// With unified `1 property = 1 slot`, indices `0..inobject_capacity` map directly to inline slots
/// and indices `>= inobject_capacity` map to `SlotArrayCell[index - inobject_capacity]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) index: SlotIndex,
    pub(crate) attributes: SlotAttributes,
}

impl Slot {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            index: 0,
            attributes: SlotAttributes::empty(),
        }
    }

    #[inline]
    pub(crate) const fn is_cacheable(self) -> bool {
        self.attributes.is_cacheable()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) const fn in_prototype(self) -> bool {
        self.attributes.in_prototype()
    }

    #[inline]
    pub(crate) fn set_not_cacheable_if_already_prototype(&mut self) {
        self.attributes |= SlotAttributes::from_bits_retain(
            (self.attributes.bits() & SlotAttributes::PROTOTYPE.bits()) << 2,
        );
    }
}
