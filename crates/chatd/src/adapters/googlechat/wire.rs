//! Binary protobuf, read and written by hand: varints, tags, length-delimited fields, and unknown
//! fields skipped. Field numbers come from the specification; every name here is ours.
//!
//! It is used only for the realtime event envelopes, each of which comes base64 inside a channel
//! chunk (live findings V8): `from_base64` gives the bytes, and `schema` reads the envelope through
//! `WireView`. Payloads sit in envelope field 8, each with its kind at payload field 12 (V22).
//! `/api` requests and replies are positional JSON arrays instead (V4, `arrays.rs`); the writer
//! stays for tests, which build envelopes with it.
//!
//! Every field we write is a plain int, bool, string, bytes or message (spec §4), so there is no
//! zigzag and no fixed-width writer. The reader borrows from the input and never allocates, so a
//! field we do not ask for costs nothing but a skip. Input is from the network: a bad length, a
//! varint that runs past ten bytes, or a group stops the reader instead of panicking.

/// Wire types, from the public protobuf encoding guide.
const VARINT: u8 = 0;
const FIXED64: u8 = 1;
const LEN: u8 = 2;
const FIXED32: u8 = 5;

/// The largest field number protobuf allows (2^29 - 1).
const MAX_FIELD: u64 = (1 << 29) - 1;

/// Builds one message, field by field. Requests are JSON, so only tests write protobuf.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Writer(Vec<u8>);

#[cfg(test)]
impl Writer {
    pub fn new() -> Writer {
        Writer(Vec::new())
    }

    fn raw_varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn tag(&mut self, field: u32, wire_type: u8) {
        self.raw_varint(u64::from(field) << 3 | u64::from(wire_type));
    }

    pub fn varint(&mut self, field: u32, value: u64) {
        self.tag(field, VARINT);
        self.raw_varint(value);
    }

    pub fn bool(&mut self, field: u32, value: bool) {
        self.varint(field, u64::from(value));
    }

    /// A negative int64 is written as its ten-byte two's complement, as protobuf does.
    pub fn int64(&mut self, field: u32, value: i64) {
        self.varint(field, value as u64);
    }

    pub fn string(&mut self, field: u32, value: &str) {
        self.bytes(field, value.as_bytes());
    }

    pub fn bytes(&mut self, field: u32, value: &[u8]) {
        self.tag(field, LEN);
        self.raw_varint(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    /// A nested message, built by `build` and written length-delimited.
    pub fn message(&mut self, field: u32, build: impl FnOnce(&mut Writer)) {
        // The length goes before the body, so the body is built on its own first.
        let mut inner = Writer::new();
        build(&mut inner);
        self.bytes(field, &inner.0);
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

/// One field's value as it sits on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(&'a [u8]),
}

/// Each `(field, value)` of a message in order. Stops at the end or at bytes that do not parse.
#[derive(Debug, Clone)]
pub struct Fields<'a> {
    rest: &'a [u8],
}

impl<'a> Fields<'a> {
    pub fn new(msg: &'a [u8]) -> Fields<'a> {
        Fields { rest: msg }
    }

    /// At most ten bytes; a tenth byte above 1 would overflow 64 bits.
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for i in 0..10 {
            let (&byte, rest) = self.rest.split_first()?;
            self.rest = rest;
            if i == 9 && byte > 1 {
                return None;
            }
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn take(&mut self, len: u64) -> Option<&'a [u8]> {
        // Compared as u64 so a huge length cannot wrap on a 32-bit target.
        if len > self.rest.len() as u64 {
            return None;
        }
        let (taken, rest) = self.rest.split_at(len as usize);
        self.rest = rest;
        Some(taken)
    }

    fn field(&mut self) -> Option<(u32, Value<'a>)> {
        let tag = self.varint()?;
        let field = tag >> 3;
        if field == 0 || field > MAX_FIELD {
            return None;
        }
        let value = match (tag & 7) as u8 {
            VARINT => Value::Varint(self.varint()?),
            FIXED64 => Value::Fixed64(u64::from_le_bytes(self.take(8)?.try_into().ok()?)),
            LEN => {
                let len = self.varint()?;
                Value::Bytes(self.take(len)?)
            }
            FIXED32 => Value::Fixed32(u32::from_le_bytes(self.take(4)?.try_into().ok()?)),
            // Groups (3 and 4) are deprecated and nothing in the spec uses them; 6 and 7 do not
            // exist. Skipping a group would mean nesting, so the message is taken as broken.
            _ => return None,
        };
        Some((field as u32, value))
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u32, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let found = self.field();
        if found.is_none() {
            // Once the bytes stop parsing, nothing after them can be trusted.
            self.rest = &[];
        }
        found
    }
}

/// The largest event envelope we decode. The envelopes in the capture were a few hundred bytes
/// to a few KB (live findings V8); a whole channel chunk is capped at 1 MiB of text anyway, so
/// this only stops one event from taking all of it.
pub const MAX_ENVELOPE: usize = 256 << 10;

/// The bytes of one event envelope, from the standard base64 text a channel event carries
/// (live findings V8). `None` for text that is not base64 or would decode past `MAX_ENVELOPE`.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    let text = text.trim();
    // Checked before decoding, so an oversized text costs nothing: 4 characters are 3 bytes, and
    // the last 2 or 3 of an unpadded text are 1 or 2 more. This bounds what is allocated; the
    // exact length is checked after.
    if text.len() / 4 * 3 > MAX_ENVELOPE {
        return None;
    }
    // The capture shows padded text; unpadded is taken too, since it means the same bytes.
    let bytes = STANDARD.decode(text).or_else(|_| STANDARD_NO_PAD.decode(text)).ok()?;
    (bytes.len() <= MAX_ENVELOPE).then_some(bytes)
}

/// The value of field `f`, if the message has it.
///
/// The last one wins, as protobuf says for a field that is written more than once.
pub fn get<'a>(msg: &'a [u8], f: u32) -> Option<Value<'a>> {
    all(msg, f).last()
}

/// Every value of field `f`, for repeated fields.
pub fn all<'a>(msg: &'a [u8], f: u32) -> impl Iterator<Item = Value<'a>> {
    Fields::new(msg).filter_map(move |(field, value)| (field == f).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint_bytes(value: u64) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.raw_varint(value);
        writer.finish()
    }

    #[test]
    fn varints_take_one_to_ten_bytes_and_read_back() {
        for len in 1..=10u32 {
            // The smallest and the largest value of each length.
            let low = if len == 1 { 0 } else { 1u64 << (7 * (len - 1)) };
            let high = if len == 10 { u64::MAX } else { (1u64 << (7 * len)) - 1 };
            for value in [low, high] {
                let mut writer = Writer::new();
                writer.varint(1, value);
                let bytes = writer.finish();
                assert_eq!(bytes.len() as u32, 1 + len, "value {value}");
                assert_eq!(get(&bytes, 1), Some(Value::Varint(value)));
            }
        }
    }

    #[test]
    fn a_varint_longer_than_ten_bytes_or_over_64_bits_is_refused() {
        let mut eleven = vec![0x08];
        eleven.extend([0x80; 10]);
        eleven.push(0x00);
        assert_eq!(Fields::new(&eleven).next(), None);
        let mut overflow = vec![0x08];
        overflow.extend([0xff; 9]);
        overflow.push(0x02);
        assert_eq!(Fields::new(&overflow).next(), None);
    }

    #[test]
    fn every_kind_of_field_round_trips() {
        let mut writer = Writer::new();
        writer.varint(1, 300);
        writer.bool(2, true);
        writer.bool(3, false);
        writer.int64(4, -1);
        writer.int64(5, 1_700_000_000_000_000);
        writer.string(6, "héllo");
        writer.bytes(7, &[0, 1, 255]);
        writer.message(8, |inner| {
            inner.string(1, "space");
            inner.message(2, |deeper| deeper.varint(1, 7));
        });
        writer.message(9, |_| {});
        let bytes = writer.finish();

        assert_eq!(get(&bytes, 1), Some(Value::Varint(300)));
        assert_eq!(get(&bytes, 2), Some(Value::Varint(1)));
        assert_eq!(get(&bytes, 3), Some(Value::Varint(0)));
        assert_eq!(get(&bytes, 4), Some(Value::Varint(u64::MAX)));
        assert_eq!(varint_bytes(u64::MAX).len(), 10);
        assert_eq!(get(&bytes, 5), Some(Value::Varint(1_700_000_000_000_000)));
        assert_eq!(get(&bytes, 6), Some(Value::Bytes("héllo".as_bytes())));
        assert_eq!(get(&bytes, 7), Some(Value::Bytes(&[0, 1, 255][..])));
        let Some(Value::Bytes(inner)) = get(&bytes, 8) else { panic!("no field 8") };
        assert_eq!(get(inner, 1), Some(Value::Bytes(&b"space"[..])));
        let Some(Value::Bytes(deeper)) = get(inner, 2) else { panic!("no field 8.2") };
        assert_eq!(get(deeper, 1), Some(Value::Varint(7)));
        assert_eq!(get(&bytes, 9), Some(Value::Bytes(&[][..])));
        assert_eq!(get(&bytes, 10), None);
        assert_eq!(Fields::new(&bytes).count(), 9);
    }

    #[test]
    fn known_bytes_match_the_public_encoding_guide() {
        // The guide's examples: field 1 = 150 is 08 96 01; field 2 = "testing" is 12 07 ...
        let mut writer = Writer::new();
        writer.varint(1, 150);
        writer.string(2, "testing");
        assert_eq!(writer.finish(), b"\x08\x96\x01\x12\x07testing");
    }

    #[test]
    fn repeated_fields_come_in_order_and_the_last_one_wins_for_get() {
        let mut writer = Writer::new();
        for value in [5, 6, 7] {
            writer.varint(3, value);
            writer.string(4, "between");
        }
        let bytes = writer.finish();
        let values: Vec<_> = all(&bytes, 3).collect();
        assert_eq!(values, [Value::Varint(5), Value::Varint(6), Value::Varint(7)]);
        assert_eq!(get(&bytes, 3), Some(Value::Varint(7)));
    }

    #[test]
    fn unknown_fixed_width_fields_are_skipped() {
        let mut bytes = Writer::new();
        bytes.varint(1, 1);
        let mut bytes = bytes.finish();
        // Field 2 as fixed64, field 3 as fixed32, then field 4 as a varint.
        bytes.push(2 << 3 | 1);
        bytes.extend(42u64.to_le_bytes());
        bytes.push(3 << 3 | 5);
        bytes.extend(9u32.to_le_bytes());
        bytes.extend([4 << 3, 99]);
        assert_eq!(get(&bytes, 2), Some(Value::Fixed64(42)));
        assert_eq!(get(&bytes, 3), Some(Value::Fixed32(9)));
        assert_eq!(get(&bytes, 4), Some(Value::Varint(99)));
        assert_eq!(get(&bytes, 1), Some(Value::Varint(1)));
    }

    #[test]
    fn groups_and_bad_wire_types_stop_the_reader() {
        for wire_type in [3u8, 4, 6, 7] {
            let bytes = [1 << 3, 1, 2 << 3 | wire_type, 0, 3 << 3, 1];
            let fields: Vec<_> = Fields::new(&bytes).collect();
            assert_eq!(fields, [(1, Value::Varint(1))], "wire type {wire_type}");
            assert_eq!(get(&bytes, 3), None);
        }
    }

    #[test]
    fn field_zero_is_refused() {
        assert_eq!(Fields::new(&[0x00, 0x01]).next(), None);
    }

    #[test]
    fn truncated_input_gives_none_never_a_panic() {
        let mut writer = Writer::new();
        writer.varint(1, u64::MAX);
        writer.string(2, "a string long enough to cut");
        writer.int64(3, 12);
        writer.message(4, |inner| inner.bytes(1, &[7; 40]));
        let whole = writer.finish();
        for cut in 0..whole.len() {
            let part = &whole[..cut];
            // Whatever reads must be a prefix of the whole message's fields.
            let read: Vec<_> = Fields::new(part).collect();
            let full: Vec<_> = Fields::new(&whole).collect();
            assert!(read.len() < full.len(), "cut at {cut}");
            assert_eq!(read[..], full[..read.len()]);
            assert_eq!(get(part, 4), None, "cut at {cut}");
        }
    }

    #[test]
    fn a_length_past_the_end_gives_none() {
        // Field 1, length-delimited, claiming 2^63 bytes.
        let mut bytes = vec![1 << 3 | 2];
        bytes.extend(varint_bytes(1 << 63));
        bytes.push(0);
        assert_eq!(get(&bytes, 1), None);
    }

    #[test]
    fn an_envelope_reads_from_standard_base64_padded_or_not() {
        let mut writer = Writer::new();
        writer.message(8, |payload| {
            payload.varint(12, 6);
            payload.message(6, |posted| posted.message(1, |message| message.string(10, "hi")));
        });
        let envelope = writer.finish();
        use base64::Engine;
        let padded = base64::engine::general_purpose::STANDARD.encode(&envelope);
        let unpadded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&envelope);
        assert_eq!(from_base64(&padded).as_deref(), Some(&envelope[..]));
        assert_eq!(from_base64(&unpadded).as_deref(), Some(&envelope[..]));
        let Some(Value::Bytes(payload)) = get(&envelope, 8) else { panic!("no field 8") };
        assert_eq!(get(payload, 12), Some(Value::Varint(6)));
    }

    #[test]
    fn base64_that_is_bad_or_too_large_gives_none() {
        assert_eq!(from_base64("not base64!"), None);
        assert_eq!(from_base64("-_-_"), None);
        assert_eq!(from_base64(""), Some(Vec::new()));
        let large = "A".repeat((MAX_ENVELOPE / 3 + 2) * 4);
        assert_eq!(from_base64(&large), None);
        let fits = "A".repeat(MAX_ENVELOPE / 3 * 4);
        assert_eq!(from_base64(&fits).map(|b| b.len()), Some(MAX_ENVELOPE / 3 * 3));
        // Unpadded, the last characters carry one or two bytes more than the whole groups. At
        // exactly the limit it is taken; one byte over is not.
        use base64::Engine;
        let at = base64::engine::general_purpose::STANDARD_NO_PAD.encode(vec![0u8; MAX_ENVELOPE]);
        assert_eq!(from_base64(&at).map(|b| b.len()), Some(MAX_ENVELOPE));
        let over = base64::engine::general_purpose::STANDARD_NO_PAD.encode(vec![0u8; MAX_ENVELOPE + 1]);
        assert!(over.len() / 4 * 3 <= MAX_ENVELOPE, "the cheap check alone lets it through");
        assert_eq!(from_base64(&over), None);
        let padded = base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_ENVELOPE + 1]);
        assert_eq!(from_base64(&padded), None);
    }

    #[test]
    fn a_varint_at_the_edges_of_its_ten_bytes() {
        // u64::MAX is ten bytes, the last one 1; a tenth byte of 0 is a long zero, which is
        // allowed; nine bytes all with the continuation bit are cut short.
        let mut max = vec![0x08];
        max.extend([0xff; 9]);
        max.push(0x01);
        assert_eq!(get(&max, 1), Some(Value::Varint(u64::MAX)));
        let mut long_zero = vec![0x08];
        long_zero.extend([0x80; 9]);
        long_zero.push(0x00);
        assert_eq!(get(&long_zero, 1), Some(Value::Varint(0)));
        let mut cut = vec![0x08];
        cut.extend([0x80; 9]);
        assert_eq!(get(&cut, 1), None);
        // A tag whose field number is past 2^29 - 1 is refused, not wrapped into a small one.
        let mut big_field = Writer::new();
        big_field.raw_varint((MAX_FIELD + 1) << 3);
        big_field.raw_varint(5);
        assert_eq!(Fields::new(&big_field.finish()).next(), None);
        let mut top_field = Writer::new();
        top_field.raw_varint(MAX_FIELD << 3);
        top_field.raw_varint(5);
        assert_eq!(get(&top_field.finish(), MAX_FIELD as u32), Some(Value::Varint(5)));
    }

    #[test]
    fn a_length_one_past_the_end_or_a_fixed_field_cut_short_gives_none() {
        // Field 1 claims 4 bytes and has 3; field 2 is fixed64 with 7; field 3 fixed32 with 3.
        assert_eq!(get(&[0x0a, 4, 1, 2, 3], 1), None);
        assert_eq!(get(&[0x11, 0, 0, 0, 0, 0, 0, 0], 2), None);
        assert_eq!(get(&[0x1d, 0, 0, 0], 3), None);
        // The same lengths, whole, read.
        assert_eq!(get(&[0x0a, 3, 1, 2, 3], 1), Some(Value::Bytes(&[1, 2, 3][..])));
    }

    /// A small xorshift generator, so the random inputs are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut buffer = Vec::with_capacity(64);
        for _ in 0..20_000 {
            buffer.clear();
            let len = rng.next() % 64;
            for _ in 0..len {
                buffer.push(rng.next() as u8);
            }
            let mut count = 0;
            for (field, value) in Fields::new(&buffer) {
                assert!(field >= 1);
                count += 1;
                if let Value::Bytes(inner) = value {
                    // Nested reads must hold up too.
                    count += Fields::new(inner).count();
                }
            }
            assert!(count <= buffer.len());
            let _ = get(&buffer, (rng.next() % 20) as u32);
        }
    }
}
