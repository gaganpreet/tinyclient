//! Binary protobuf, read and written by hand: varints, tags, length-delimited fields, and unknown
//! fields skipped. Field numbers come from the specification; every name here is ours.

/// Builds one message, field by field.
#[derive(Debug, Default)]
pub struct Writer(Vec<u8>);

impl Writer {
    pub fn new() -> Writer {
        Writer(Vec::new())
    }

    pub fn varint(&mut self, _field: u32, _value: u64) {
        todo!()
    }

    pub fn bool(&mut self, _field: u32, _value: bool) {
        todo!()
    }

    pub fn int64(&mut self, _field: u32, _value: i64) {
        todo!()
    }

    pub fn string(&mut self, _field: u32, _value: &str) {
        todo!()
    }

    pub fn bytes(&mut self, _field: u32, _value: &[u8]) {
        todo!()
    }

    /// A nested message, built by `build` and written length-delimited.
    pub fn message(&mut self, _field: u32, _build: impl FnOnce(&mut Writer)) {
        todo!()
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
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u32, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        todo!()
    }
}

/// The value of field `f`, if the message has it.
pub fn get<'a>(_msg: &'a [u8], _f: u32) -> Option<Value<'a>> {
    todo!()
}

/// Every value of field `f`, for repeated fields.
pub fn all<'a>(msg: &'a [u8], f: u32) -> impl Iterator<Item = Value<'a>> {
    Fields::new(msg).filter_map(move |(field, value)| (field == f).then_some(value))
}
