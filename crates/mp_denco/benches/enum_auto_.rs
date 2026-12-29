//! enum 自动识别（`Auto`）与各 pinned 表示的解码开销基准（C2 场景 2）。
//!
//! Scenario 2: decode overhead of the `Auto` enum representation versus pinned
//! representations. 自写 `std::time` harness，无第三方依赖。
//!
//! 用同一份 `FourShapes::Named` 值分别生成 `{Array2, Name, Null}`（pinned）与
//! `{Map1, Name, Bare}`（H）wire，然后对**同一份输入字节**比较 pinned 解码与
//! `Auto` 解码；再测 `{Bare, IndexMin, Bare}` 的 pinned 解码，用于观察首字节
//! 探测与裸标识路径的开销差。
//!
//! One and the same `FourShapes::Named` value is encoded as `{Array2, Name,
//! Null}` and `{Map1, Name, Bare}` (H) wires; each wire is decoded both pinned
//! and with `Auto` on the same input bytes. A `{Bare, IndexMin, Bare}` pinned
//! decode is also measured to expose the bare-identifier path.
//!
//! # 数字的解释 / How to read the numbers
//!
//! 只输出**同一台机器、同一次构建内**的相对数字（尤其 `Auto/pinned` 比值）。
//! 绝对 `ns/op` 随机器、编译选项与后台负载变化，**不作为性能承诺**。
//!
//! Only relative numbers within the same machine and build (especially the
//! `Auto/pinned` ratio) are meaningful. Absolute `ns/op` values are not
//! performance promises.
//!
//! 运行 / Run：`cargo bench -p mp_denco --offline --bench enum_auto_`

use std::{hint::black_box, time::Instant};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{
    MpDecoder, MpEncoder, MpEnumIdentity, MpEnumRepr, MpEnumWrap, MpFormatConfig, MpUnitPayload,
};

/// 四种 variant 形态 + 显式整数索引（= 声明顺序）。
/// All four variant shapes with explicit integer indices (declaration order).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum FourShapes {
    /// unit variant。
    #[denco(tag = 0)]
    Unit,
    /// newtype variant（标量 payload）。
    #[denco(tag = 1)]
    Num(u64),
    /// tuple variant（定长数组 payload）。
    #[denco(tag = 2)]
    Pair(u64, bool),
    /// struct variant（payload 是 struct 容器）。
    #[denco(tag = 3)]
    Named { id: u64, tags: Vec<u64> },
}

/// 整块输出窗口的编码。
/// Encode with a full output window.
fn encode_(value: &FourShapes, config: MpFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    let mut machine = TrEncoder::<FourShapes>::machine(&mut encoder);
    let mut tx = [0u8; 1024usize];
    let mut out = Vec::new();
    loop {
        match machine.feed(&mut tx[..]).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

/// 整块输入窗口的解码。
/// Decode with a full input window.
fn decode_(bytes: &[u8], config: MpFormatConfig) -> FourShapes {
    let mut decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
    {
        let mut machine = TrDecoder::<FourShapes>::machine(&mut decoder);
        let mut pos = 0usize;
        loop {
            match machine.feed(&bytes[pos..]).expect("解码不应失败") {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && pos < bytes.len() {
                        panic!("输入未耗尽时解码必须前进");
                    }
                    pos += read;
                }
                DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    TrDecoder::<FourShapes>::try_into_output(decoder)
        .map_err(|_| ())
        .expect("Success 后必须能取走输出")
}

/// 计时一个解码用例并打印 `ns/op`，返回 `ns/op`。
/// Time one decode case, print `ns/op`, and return it.
fn bench_<F>(label: &str, iters: usize, mut f: F) -> f64
where
    F: FnMut() -> usize,
{
    // 预热一次，排除首次分配与分支预测的冷启动影响。
    // Warm up once to exclude first-allocation/branch-predictor effects.
    let _ = black_box(f());
    // 并行会话可能同时在编译，单轮计时容易被抢占；取多轮最小值作为「最不受
    // 干扰」的估计，并打印该轮的吞吐。
    // Other sessions may compile in parallel; the best of several rounds is the
    // least-disturbed estimate, and its throughput is printed.
    const ROUNDS: usize = 3usize;
    let mut best_ns = f64::INFINITY;
    let mut best_mib = 0.0f64;
    for _ in 0usize..ROUNDS {
        let start = Instant::now();
        let mut bytes = 0usize;
        for _ in 0usize..iters {
            bytes += f();
        }
        let elapsed = start.elapsed();
        let ns_per_op = elapsed.as_nanos() as f64 / iters as f64;
        if ns_per_op < best_ns {
            best_ns = ns_per_op;
            best_mib = bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0);
        }
    }
    println!(
        "{label:<34} {best_ns:>10.1} ns/op {best_mib:>8.1} MiB/s (best of {ROUNDS} x {iters})"
    );
    best_ns
}

fn main() {
    /// 每个用例的迭代次数：解码是纳秒级，用较多迭代压低计时噪声。
    /// Iterations per case: decode is nanosecond-scale, so use more iterations
    /// to reduce timing noise.
    const ITERS: usize = 20_000usize;

    let value = FourShapes::Named {
        id: 7u64,
        tags: (0u64..8u64).collect(),
    };
    let name_array = MpFormatConfig::array_default().with_enum_repr(MpEnumRepr::name_array());
    let external_name = MpFormatConfig::array_default().with_enum_repr(MpEnumRepr::external_name());
    let bare = MpFormatConfig::array_default().with_enum_repr(MpEnumRepr {
        wrap: MpEnumWrap::Bare,
        identity: MpEnumIdentity::IndexMin,
        unit: MpUnitPayload::Bare,
    });
    let auto = MpFormatConfig::array_default().with_enum_repr(MpEnumRepr::auto());

    let name_array_wire = encode_(&value, name_array);
    let external_name_wire = encode_(&value, external_name);
    let bare_wire = encode_(&value, bare);

    // 正确性自检：同一份 wire 在 pinned 与 Auto 下都必须解回原值。
    // Correctness check: each wire must decode back under both pinned and Auto.
    assert_eq!(decode_(&name_array_wire, name_array), value);
    assert_eq!(decode_(&name_array_wire, auto), value);
    assert_eq!(decode_(&external_name_wire, external_name), value);
    assert_eq!(decode_(&external_name_wire, auto), value);
    assert_eq!(decode_(&bare_wire, bare), value);

    println!(
        "== C2 场景 2：enum 解码开销（FourShapes::Named，name_array wire = {} B）==",
        name_array_wire.len()
    );
    println!("说明：同机同构建内的相对数字；绝对数字不作为性能承诺。");
    let pinned_name_array = bench_("pinned {Array2,Name,Null}", ITERS, || {
        black_box(decode_(&name_array_wire, name_array));
        name_array_wire.len()
    });
    let auto_name_array = bench_("Auto   {Auto,Auto,Null}", ITERS, || {
        black_box(decode_(&name_array_wire, auto));
        name_array_wire.len()
    });
    let pinned_external_name = bench_("pinned H {Map1,Name,Bare}", ITERS, || {
        black_box(decode_(&external_name_wire, external_name));
        external_name_wire.len()
    });
    let auto_external_name = bench_("Auto   H  {Auto,Auto,Null}", ITERS, || {
        black_box(decode_(&external_name_wire, auto));
        external_name_wire.len()
    });
    let pinned_bare = bench_("pinned {Bare,IndexMin,Bare}", ITERS, || {
        black_box(decode_(&bare_wire, bare));
        bare_wire.len()
    });
    println!(
        "比值：Auto/pinned name_array = {:.3}，Auto/pinned H = {:.3}",
        auto_name_array / pinned_name_array,
        auto_external_name / pinned_external_name
    );
    println!(
        "比值：pinned bare / pinned name_array = {:.3}",
        pinned_bare / pinned_name_array
    );
}
