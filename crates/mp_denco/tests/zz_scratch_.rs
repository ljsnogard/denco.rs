use abs_denco::{
    TrEncode, TrEncodeExt,
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpEncoder, MpFormatConfig};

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

/// 打印几种布局下 `Encode` derive 的 wire 字节，供迁移后人工对照。
/// Print wire bytes for a few layouts after migration for manual comparison.
///
/// - 目标 / Goal：确认 `denco_derive` 在三种布局下的编码可运行并输出非空字节。
///   / Confirm `denco_derive` encoding runs for all three layouts and emits
///   non-empty bytes.
/// - 手段 / Method：分别用 Array/MapTag/MapName 配置编码三个示例值并打印。
///   / Encode three sample values under Array/MapTag/MapName configs and print.
/// - 判定 / Criteria：函数不 panic；输出仅供人工查看，不做精确字节断言。
///   / The function does not panic; output is for manual inspection without exact
///   byte assertions.
#[test]
fn scratch() {
    for config in [
        MpFormatConfig::array_compat(),
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
    ] {
        println!("one={:02x?}", enc(&One { x: 7 }, config));
        println!("two={:02x?}", enc(&Two { a: 1, b: 2 }, config));
        println!("n={:02x?}", enc(&E::N(7), config));
        println!("o={:02x?}", enc(&E::O(Two { a: 1, b: 2 }), config));
    }
}
