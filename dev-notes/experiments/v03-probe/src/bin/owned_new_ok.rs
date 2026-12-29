//! Positive probe: adapter-generated owned text when `next` borrows from `self`.

use abs_denco::message::{
    EncodeAck, EncodeAction, TokenKind, ValueRef,
};

/// Local prototype of a lifetime-shortened encoder trait.
trait OwnedAwareEncoder<'v> {
    type Value: ?Sized;

    fn next(&mut self) -> EncodeAction<'_>;

    fn ack(&mut self, ack: EncodeAck);
}

struct OwnedStringEncoder {
    source_: u16,
    scratch_: String,
    done_: bool,
}

impl<'v> OwnedAwareEncoder<'v> for OwnedStringEncoder {
    type Value = u16;

    fn next(&mut self) -> EncodeAction<'_> {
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

/// A parent generator that forwards the child's short-lived action.
struct ForwardingEncoder<D> {
    child_: D,
}

impl<'v, D> OwnedAwareEncoder<'v> for ForwardingEncoder<D>
where
    D: OwnedAwareEncoder<'v>,
{
    type Value = D::Value;

    fn next(&mut self) -> EncodeAction<'_> {
        self.child_.next()
    }

    fn ack(&mut self, ack: EncodeAck) {
        self.child_.ack(ack);
    }
}

fn drive<'v, G>(generator: &mut G) -> String
where
    G: OwnedAwareEncoder<'v>,
{
    let mut out = String::new();
    loop {
        let finished = match generator.next() {
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                out.push_str(text);
                generator.ack(EncodeAck::Value);
                false
            }
            EncodeAction::Done => true,
            _ => panic!("unexpected action"),
        };
        if finished {
            return out;
        }
    }
}

fn main() {
    let mut encoder = ForwardingEncoder {
        child_: OwnedStringEncoder {
            source_: 42,
            scratch_: String::new(),
            done_: false,
        },
    };
    assert_eq!(drive(&mut encoder), "42");
    println!("owned text probe passed");
}
