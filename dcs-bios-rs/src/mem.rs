use std::{ops::RangeInclusive, vec::Vec};

use crate::error::Error;

pub trait MemoryMap {
    fn write(&mut self, address: u16, data: &[u8]) -> Result<RangeInclusive<u16>, Error>;
    fn read(&self, range: RangeInclusive<u16>) -> Option<&[u8]>;
}

pub struct VecMemoryMap {
    map: Vec<u8>,
}

impl VecMemoryMap {
    pub fn new() -> Self {
        Self { map: Vec::new() }
    }
}

impl Default for VecMemoryMap {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryMap for VecMemoryMap {
    fn write(&mut self, address: u16, data: &[u8]) -> Result<RangeInclusive<u16>, Error> {
        if data.is_empty() {
            // An inclusive range cannot represent an empty write; returning a
            // reversed range (address..=address - 1) hides the invalid request.
            return Err(Error::MemoryMapError());
        }

        let start = usize::from(address);
        let end = start
            .checked_add(data.len())
            .ok_or(Error::MemoryMapError())?;
        let last = end
            .checked_sub(1)
            .and_then(|value| u16::try_from(value).ok())
            .ok_or(Error::MemoryMapError())?;

        if self.map.len() < end {
            self.map.resize(end, 0);
        }

        self.map[start..end].copy_from_slice(data);

        Ok(address..=last)
    }

    fn read(&self, range: RangeInclusive<u16>) -> Option<&[u8]> {
        let start = usize::from(*range.start());
        let end = usize::from(*range.end()).checked_add(1)?;
        self.map.get(start..end)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn write_supports_the_last_two_bytes_of_the_address_space() {
        let mut memory = VecMemoryMap::new();

        let range = memory
            .write(0xfffe, &[0x38, 0x03])
            .expect("top-of-space write should be valid");

        assert_eq!(range, 0xfffe..=0xffff);
        assert_eq!(memory.read(0xfffe..=0xffff), Some(&[0x38, 0x03][..]));
    }

    #[test]
    fn write_rejects_data_that_exceeds_the_address_space() {
        let mut memory = VecMemoryMap::new();

        assert!(memory.write(0xffff, &[0x38, 0x03]).is_err());
    }

    #[test]
    fn write_rejects_empty_slices_instead_of_returning_a_reversed_range() {
        let mut memory = VecMemoryMap::new();

        assert!(memory.write(0x1000, &[]).is_err());
        assert!(memory.write(0x0000, &[]).is_err());
        assert!(memory.read(0x1000..=0x1000).is_none());
    }

    #[test]
    fn write_accepts_the_last_address() {
        let mut memory = VecMemoryMap::new();

        let range = memory.write(0xffff, &[0x42]).unwrap();
        assert_eq!(range, 0xffff..=0xffff);
        assert_eq!(memory.read(0xffff..=0xffff), Some(&[0x42][..]));
    }
}
