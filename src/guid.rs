//! GUID values in the little-endian binary layout used by DirectMusic.
use crate::{
    error::{ParseError, ParseErrorKind},
    riff::Reader,
};
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Guid([u8; 16]);

impl Guid {
    pub const NIL: Self = Self([0; 16]);
    pub const fn from_bytes_le(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
    pub const fn to_bytes_le(self) -> [u8; 16] {
        self.0
    }
    pub fn is_nil(self) -> bool {
        self == Self::NIL
    }
    /// Format stored bytes in the order used by C `DmGuid_toString`.
    ///
    /// Ordinary Display/FromStr use the conventional little-endian GUID fields.
    /// This alternative matches the C library's GUID string format, not FromStr.
    pub fn display_raw_bytes(&self) -> impl fmt::Display + '_ {
        struct RawGuid<'a>(&'a Guid);
        impl fmt::Display for RawGuid<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for (index, byte) in self.0.0.iter().enumerate() {
                    if matches!(index, 4 | 6 | 8 | 10) {
                        f.write_str("-")?;
                    }
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }
        RawGuid(self)
    }
    pub fn parse(reader: &mut Reader<'_, '_>) -> Result<Self, ParseError> {
        Ok(Self(
            reader.take(16)?.try_into().expect("checked GUID size"),
        ))
    }
}
impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = u32::from_le_bytes(self.0[..4].try_into().expect("GUID prefix"));
        let b = u16::from_le_bytes(self.0[4..6].try_into().expect("GUID middle"));
        let c = u16::from_le_bytes(self.0[6..8].try_into().expect("GUID middle"));
        write!(
            f,
            "{a:08x}-{b:04x}-{c:04x}-{:02x}{:02x}-",
            self.0[8], self.0[9]
        )?;
        for byte in &self.0[10..] {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}
impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Guid({self})")
    }
}

/// A GUID string must have the canonical 8-4-4-4-12 form, without braces.
impl FromStr for Guid {
    type Err = ParseError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let fail = || ParseError {
            asset: "<GUID>".into(),
            offset: 0,
            context: Vec::new(),
            kind: ParseErrorKind::InvalidValue(
                "expected GUID in 8-4-4-4-12 hexadecimal form".into(),
            ),
        };
        let input = value.as_bytes();
        if input.len() != 36 || [8, 13, 18, 23].iter().any(|i| input[*i] != b'-') {
            return Err(fail());
        }
        let mut canonical = [0_u8; 16];
        let mut position = 0;
        for (i, output) in canonical.iter_mut().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                position += 1;
            }
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            *output = (hex(input[position]).ok_or_else(fail)? << 4)
                | hex(input[position + 1]).ok_or_else(fail)?;
            position += 2;
        }
        canonical[..4].reverse();
        canonical[4..6].reverse();
        canonical[6..8].reverse();
        Ok(Self(canonical))
    }
}
