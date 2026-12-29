//! 大对象在不同输出/输入窗口下的编码/解码吞吐基准（C2 场景 1）。
//!
//! Scenario 1: encode/decode throughput of a large value under different
//! output/input window sizes. 自写 `std::time` harness，无第三方依赖。
//!
//! # 数字的解释 / How to read the numbers
//!
//! 只输出**同一台机器、同一次构建内**的相对数字：`window=1` 与 `bulk` 的差距
//! 说明「1 字节窗口的固定 per-feed 开销」。绝对 `ns/op` 随机器、编译选项与
//! 后台负载变化，**不作为性能承诺**；回归跟踪请用同机同构建的前后对比。
//!
//! The numbers are relative within the same machine and build; the `window=1`
//! versus `bulk` gap shows the fixed per-feed cost of a 1-byte window. Absolute
//! `ns/op` values are not performance promises; compare before/after on the
//! same machine and build to track regressions.
//!
//! 运行 / Run：`cargo bench -p mp_denco --offline --bench window_`

use std::{hint::black_box, time::Instant};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

/// 大对象：整数、数字序列、字符串与字符串序列。
/// A big value: an integer, a numeric vector, a string, and a string vector.
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct Big {
    id: u64,
    payload: Vec<u64>,
    name: String,
    tags: Vec<String>,
}

/// 用给定大小的输出窗口编码，结果写入复用的 `out`。
/// Encode with the given output-window size into the reused `out` buffer.
fn encode_into_(value: &Big, config: MpFormatConfig, tx: &mut [u8], out: &mut Vec<u8>) {
    out.clear();
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    let mut machine = TrEncoder::<Big>::machine(&mut encoder);
    loop {
        match machine.feed(&mut *tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return;
            }
        }
    }
}

/// 用给定大小的输入窗口解码。
/// Decode with the given input-window size.
fn decode_(bytes: &[u8], config: MpFormatConfig, window: usize) -> Big {
    let mut decoder = MpDecoder::new(Big::denco_decoder(&config.message), config);
    {
        let mut machine = TrDecoder::<Big>::machine(&mut decoder);
        let mut pos = 0usize;
        loop {
            let end = (pos + window).min(bytes.len());
            match machine.feed(&bytes[pos..end]).expect("解码不应失败") {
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
    TrDecoder::<Big>::try_into_output(decoder)
        .map_err(|_| ())
        .expect("Success 后必须能取走输出")
}

/// 计时一个用例并打印 `ns/op` 与 `MiB/s`，返回 `ns/op`。
/// Time one case, print `ns/op` and `MiB/s`, and return `ns/op`.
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
        "{label:<24} {best_ns:>12.1} ns/op {best_mib:>9.1} MiB/s (best of {ROUNDS} x {iters})"
    );
    best_ns
}

fn main() {
    let value = Big {
        id: 42u64,
        payload: (0u64..4096u64).collect(),
        name: String::from("denco window benchmark"),
        tags: (0u32..64u32)
            .map(|index| format!("tag-{index:02}"))
            .collect(),
    };
    let config = MpFormatConfig::array_default();
    // bulk 窗口取 1 MiB：远大于本基准的 wire，用来近似「整块窗口」。
    // The bulk window is 1 MiB, far larger than this wire, approximating a
    // whole-buffer window.
    let bulk = 1usize << 20;
    let mut tx = vec![0u8; bulk];
    let mut out = Vec::new();

    encode_into_(&value, config, &mut tx, &mut out);
    let wire = out.clone();
    assert_eq!(
        decode_(&wire, config, bulk),
        value,
        "整块窗口往返必须等于原值"
    );

    println!("== C2 场景 1：大对象窗口基准（wire = {} B）==", wire.len());
    println!("说明：同机同构建内的相对数字；绝对数字不作为性能承诺。");
    for window in [1usize, 4usize, 64usize, bulk] {
        // 1/4 字节窗口的 per-feed 开销更高，用较少迭代控制总耗时。
        // The 1/4-byte windows pay a higher per-feed cost, so use fewer
        // iterations to bound the total runtime.
        let iters = if window <= 4usize { 30usize } else { 200usize };
        let label = if window == bulk {
            String::from("bulk(1MiB)")
        } else {
            window.to_string()
        };
        bench_(&format!("encode window={label}"), iters, || {
            encode_into_(&value, config, &mut tx[..window], &mut out);
            black_box(out.len())
        });
        bench_(&format!("decode window={label}"), iters, || {
            let decoded = decode_(&wire, config, window);
            black_box(decoded);
            wire.len()
        });
    }
}
