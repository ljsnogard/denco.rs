//! Negative probe: adapter-generated owned text under the current encoder lifetime.

use abs_denco::message::{
    EncodeAck, EncodeAction, TagWidth, TokenKind, TrMessageEncoder, ValueRef,
};

struct OwnedStringEncoder {
    source_: u16,
    scratch_: String,
    done_: bool,
}

impl<'v> TrMessageEncoder<'v> for OwnedStringEncoder {
    type Value = u16;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            return EncodeAction::Done;
        }
        self.scratch_ = self.source_.to_string();
        EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: ValueRef::String(&self.scratch_),
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

fn main() {}
