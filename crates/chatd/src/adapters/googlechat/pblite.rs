//! Positional JSON arrays, where Google sends them instead of binary protobuf: elided entries,
//! a leading type tag, and a trailing object for high field numbers. The parsed value is
//! transient; nothing keeps it.

use serde_json::Value;

/// Parses the text, repairing elisions and leading junk. `None` when it cannot be read.
pub fn parse(_text: &str) -> Option<Value> {
    todo!()
}

/// Field `f`, counted from 1, looking in the trailing object when the array is too short.
pub fn field(_v: &Value, _f: u32) -> Option<&Value> {
    todo!()
}
