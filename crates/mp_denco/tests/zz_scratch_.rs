use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_macro::{Decode, Encode};
use abs_denco::TrEncode;
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[derive(Debug, PartialEq, Encode, Decode)]
struct One {
    x: u64,
}

#[derive(Debug, PartialEq, Encode, Decode)]
struct Two {
    a: u32,
    b: u64,
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum E {
    N(u16),
    O(Two),
}

fn enc<T: TrEncode>(value: &T, config: MpFormatConfig) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut machine = <MpEncoder<'_, _> as TrEncoder<T>>::machine(&mut encoder);
    loop {
        let mut buf = [0u8; 64];
        match machine.feed(&mut buf).unwrap() {
            EncodeMachineStatus::Progress { written, .. } => out.extend_from_slice(&buf[..written]),
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&buf[..written]);
                return out;
            }
        }
    }
}

#[test]
fn scratch() {
    for config in [MpFormatConfig::array_compat(), MpFormatConfig::map_tag_default(), MpFormatConfig::map_name_default()] {
        println!("one={:02x?}", enc(&One { x: 7 }, config));
        println!("two={:02x?}", enc(&Two { a: 1, b: 2 }, config));
        println!("n={:02x?}", enc(&E::N(7), config));
        println!("o={:02x?}", enc(&E::O(Two { a: 1, b: 2 }), config));
    }
}
