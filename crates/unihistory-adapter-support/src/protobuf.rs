//! Minimal schema-free protobuf wire decoder and encoder.

use std::str;

use anyhow::{Context, Result, bail};

/// A raw protobuf field value as stored on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    /// A varint-encoded integer.
    Varint(u64),
    /// A 64-bit little-endian value.
    Fixed64(u64),
    /// A length-delimited byte slice.
    Bytes(&'a [u8]),
    /// A 32-bit little-endian value.
    Fixed32(u32),
}

/// Decoded fields of a single protobuf message in wire order.
#[derive(Debug)]
pub struct Message<'a> {
    fields: Vec<(u32, Value<'a>)>,
}

impl<'a> Message<'a> {
    /// Parses a protobuf wire-format message from `bytes`.
    ///
    /// # Errors
    ///
    /// Returns an error if `bytes` is truncated, has an invalid varint or field number, or uses an unsupported wire type.
    pub fn parse(mut bytes: &'a [u8]) -> Result<Self> {
        let mut fields = Vec::new();
        while !bytes.is_empty() {
            let key = varint(&mut bytes)?;
            let number = u32::try_from(key >> 3).context("protobuf field number out of range")?;
            let value = match key & 7 {
                0 => Value::Varint(varint(&mut bytes)?),
                1 => Value::Fixed64(u64::from_le_bytes(take(&mut bytes, 8)?.try_into()?)),
                2 => {
                    let length = usize::try_from(varint(&mut bytes)?)?;
                    Value::Bytes(take(&mut bytes, length)?)
                }
                5 => Value::Fixed32(u32::from_le_bytes(take(&mut bytes, 4)?.try_into()?)),
                wire => bail!("unsupported protobuf wire type {wire}"),
            };
            fields.push((number, value));
        }
        Ok(Self { fields })
    }

    // A later occurrence of a singular field overrides earlier ones.
    fn last(&self, number: u32) -> Option<Value<'a>> {
        self.fields
            .iter()
            .rev()
            .find(|(field, _)| *field == number)
            .map(|(_, value)| *value)
    }

    /// Returns the last varint value stored for field `number`.
    #[must_use]
    pub fn varint(&self, number: u32) -> Option<u64> {
        match self.last(number)? {
            Value::Varint(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the last length-delimited byte slice stored for field `number`.
    #[must_use]
    pub fn bytes(&self, number: u32) -> Option<&'a [u8]> {
        match self.last(number)? {
            Value::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Returns the last UTF-8 string stored for field `number`.
    #[must_use]
    pub fn string(&self, number: u32) -> Option<&'a str> {
        str::from_utf8(self.bytes(number)?).ok()
    }

    /// Parses the last length-delimited field `number` as a nested message.
    #[must_use]
    pub fn message(&self, number: u32) -> Option<Self> {
        Self::parse(self.bytes(number)?).ok()
    }

    /// Iterates over every length-delimited occurrence of field `number` in wire order.
    pub fn repeated(&self, number: u32) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.fields
            .iter()
            .filter_map(move |(field, value)| match value {
                Value::Bytes(bytes) if *field == number => Some(*bytes),
                _ => None,
            })
    }
}

fn varint(bytes: &mut &[u8]) -> Result<u64> {
    let mut value = 0_u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first().context("truncated protobuf varint")?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("protobuf varint longer than 10 bytes")
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    if bytes.len() < length {
        bail!("truncated protobuf field");
    }
    let (taken, rest) = bytes.split_at(length);
    *bytes = rest;
    Ok(taken)
}

/// Incremental protobuf wire-format encoder.
#[derive(Debug, Default)]
pub struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    /// Appends a varint field `number`.
    #[must_use]
    pub fn varint(mut self, number: u32, value: u64) -> Self {
        self.key(number, 0);
        self.put_varint(value);
        self
    }

    /// Appends a length-delimited bytes field `number`.
    #[must_use]
    pub fn bytes(mut self, number: u32, value: &[u8]) -> Self {
        self.key(number, 2);
        self.put_varint(value.len() as u64);
        self.bytes.extend_from_slice(value);
        self
    }

    /// Appends a UTF-8 string field `number`.
    #[must_use]
    pub fn string(self, number: u32, value: &str) -> Self {
        self.bytes(number, value.as_bytes())
    }

    /// Appends a nested message field `number`.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "builder methods consume child encoders in fluent chains"
    )]
    pub fn message(self, number: u32, value: Self) -> Self {
        self.bytes(number, &value.bytes)
    }

    /// Returns the encoded protobuf bytes.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn key(&mut self, number: u32, wire: u64) {
        self.put_varint((u64::from(number) << 3) | wire);
    }

    fn put_varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            let chunk = u8::try_from(value & 0x7f).expect("masked to 7 bits");
            self.bytes.push(chunk | 0x80);
            value >>= 7;
        }
        self.bytes
            .push(u8::try_from(value).expect("remaining value fits in 7 bits"));
    }
}

#[cfg(test)]
mod tests {
    use super::{Encoder, Message};

    #[test]
    fn encoded_messages_parse_back() {
        let nested = Encoder::default().string(2, "héllo");
        let bytes = Encoder::default()
            .varint(1, 300)
            .message(140, nested)
            .bytes(8, b"a")
            .bytes(8, b"b")
            .finish();
        let message = Message::parse(&bytes).unwrap();
        assert_eq!(message.varint(1), Some(300));
        assert_eq!(message.message(140).unwrap().string(2), Some("héllo"));
        assert_eq!(message.repeated(8).collect::<Vec<_>>(), [b"a", b"b"]);
        assert!(
            Message::parse(&bytes[..bytes.len() - 1]).is_err(),
            "a truncated field is rejected"
        );
    }
}
