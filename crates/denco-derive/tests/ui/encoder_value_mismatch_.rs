//! 回归验证 #26 方案 B：`MpEncoder<G>` 只实现 `TrEncoder<G::Value>`，
//! 传入错误的 `T`（例如把 `u16` 编码器当成 `TrEncoder<()>` 或 `TrEncoder<u8>`）
//! 必须在编译期失败。

use abs_denco::{TrEncodeExt, en::TrEncoder};
use mp_denco::message::{MpEncoder, MpFormatConfig};

fn assert_encoder_for<T, E: TrEncoder<T>>(_encoder: &mut E) {}

fn main() {
    let config = MpFormatConfig::array_compat();
    let value: u16 = 42;
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    assert_encoder_for::<(), _>(&mut encoder);
    assert_encoder_for::<u8, _>(&mut encoder);
}
