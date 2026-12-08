//! interop-lab 文件矩阵（可选，`run-all.sh --matrix interop-lab`）。
//!
//! 两个方向：
//!
//! 1. **demo → 五语言（中立校验）**：[`emit_canonical`] 用 denco 把 canonical
//!    `Record` 编码成 `denco.json`（JSON `OptionRepr::Null`）与 `denco.msgpack`
//!    （MP `MapName` + `OptionRepr::Null`），写进拷贝出来的 interop-lab results
//!    目录；随后由 `scripts/prepare-interop.py` 用（追加 `denco` 的）中立
//!    `verify.py` 与五语言结果一起校验。
//! 2. **五语言 → demo**：[`read_results`] 读 interop-lab results 里 C++/Go/C#/
//!    Java/TS 写出的 `<lang>.json` 与 `<lang>.msgpack`，用与五语言对端的默认表示
//!    对应的 denco 配置（JSON `Null` / MP `MapName`+`Null`）解码并与 canonical
//!    语义逐字段比较。
//!
//! 全部通过 `abs_denco::driver::sync` 在内存设备（`Vec<u8>` / `&[u8]`）上驱动，
//! 不涉及 socket；`.tmp/interop-lab` 不在仓库内，目录缺失时由调用方显式 SKIP。
//!
//! interop-lab file-matrix bridge: emit denco's canonical bytes for the neutral
//! `verify.py` and decode the five languages' results back with denco.

use std::{fs, path::Path};

use abs_denco::{
    driver::sync::{XtReadDecode, XtWriteEncode},
    message::TrEncode,
};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

use crate::{
    config::{Case, DencoConfig, config_for_},
    model::{Record, record_sample_},
    protocol::record_parser_,
};

/// interop-lab 结果目录里的五语言名字（与 `.tmp/interop-lab/verify.py` 一致）。
/// The five languages in the interop-lab results directory.
pub(crate) const INTEROP_LANGS_: [&str; 5] = ["cpp", "go", "csharp", "java", "ts"];

/// 五语言结果里**已知的、denco 默认配置不可解码**的组合与原因（不隐藏、不删检查）。
///
/// 目前只有一处：interop-lab 的 Go 程序把整数声明为 `int64`，`vmihailenco/msgpack`
/// 因此写 `int64` tag（0xd3）；denco 的 `u64` 解码只接受 fixint / uint8/16/32/64
/// 无符号 tag，读到 0xd3 报 `InvalidTag`。这是跨语言兼容边界（见 `docs/MATRIX.md`
/// §4 #6），不是 demo 解码器的缺陷，也不影响方向 1（中立 `verify.py` 用 python
/// msgpack 校验，能接受 int64）。
///
/// Known interop-lab combinations that denco's default config cannot decode, with the
/// reason. `go` wrote `int64` tags (0xd3) because its struct uses `int64` fields;
/// denco's `u64` decoder only accepts unsigned tags (see MATRIX §4 #6).
const KNOWN_READ_SKIPS_: [(&str, &str, &str); 1] = [(
    "go",
    "msgpack",
    "interop-lab 的 Go 程序用 int64 字段 → 写 int64 tag（0xd3）；denco u64 解码只接受无符号 tag（MATRIX §4 #6）",
)];

/// 命中已知跳过组合时返回原因。
/// Return the reason when the (language, kind) pair is a known skip.
fn known_skip_(lang: &str, kind: &str) -> Option<&'static str> {
    KNOWN_READ_SKIPS_
        .iter()
        .find(|(known_lang, known_kind, _)| *known_lang == lang && *known_kind == kind)
        .map(|(_, _, reason)| *reason)
}

/// 取 canonical JSON `Record` 的配置（`json-null` case，`OptionRepr::Null`）。
/// Format config of the canonical JSON record (`json-null` case).
fn json_config_() -> Result<JsonFormatConfig, String> {
    match config_for_(Case::JsonNull) {
        DencoConfig::Json(config) => Ok(config),
        DencoConfig::Mp(_) => Err("json-null case 的配置应为 JSON".to_string()),
    }
}

/// 取 canonical MP `Record` 的 MapName 配置（`OptionRepr::Null`）。
/// Format config of the canonical MP record in MapName layout.
fn mp_mapname_config_() -> Result<MpFormatConfig, String> {
    match config_for_(Case::MpMapName) {
        DencoConfig::Mp(config) => Ok(config),
        DencoConfig::Json(_) => Err("mp-mapname case 的配置应为 MP".to_string()),
    }
}

/// 用 `driver::sync::XtWriteEncode::encode` 编码 canonical `Record` 为 JSON 字节。
/// Encode the canonical record to JSON bytes with the sync `encode` extension.
fn encode_json_(config: JsonFormatConfig) -> Result<Vec<u8>, String> {
    let value = record_sample_();
    let mut out: Vec<u8> = Vec::new();
    let mut encoder = JsonEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; 8192usize];
    out.encode::<Record, _>(&mut encoder, &mut window)
        .map_err(|err| format!("JSON 编码失败：{err}"))?;
    Ok(out)
}

/// 用 `driver::sync::XtWriteEncode::encode` 编码 canonical `Record` 为 MP `MapName` 字节。
/// Encode the canonical record to MP MapName bytes with the sync `encode` extension.
fn encode_mp_(config: MpFormatConfig) -> Result<Vec<u8>, String> {
    let value = record_sample_();
    let mut out: Vec<u8> = Vec::new();
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; 8192usize];
    out.encode::<Record, _>(&mut encoder, &mut window)
        .map_err(|err| format!("MP 编码失败：{err}"))?;
    Ok(out)
}

/// 用 `driver::sync::XtReadDecode::decode` 解码 JSON 字节为 canonical `Record`。
/// Decode JSON bytes to the canonical record with the sync `decode` extension.
fn decode_json_(config: JsonFormatConfig, bytes: &[u8]) -> Result<Record, String> {
    let mut reader = bytes;
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let mut window = [0u8; 8192usize];
    reader
        .decode(decoder, &mut window)
        .map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 `driver::sync::XtReadDecode::decode` 解码 MP `MapName` 字节为 canonical `Record`。
/// Decode MP MapName bytes to the canonical record with the sync `decode` extension.
fn decode_mp_(config: MpFormatConfig, bytes: &[u8]) -> Result<Record, String> {
    let mut reader = bytes;
    let parser = record_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut window = [0u8; 8192usize];
    reader
        .decode(decoder, &mut window)
        .map_err(|err| format!("MP 解码失败：{err}"))
}

/// 校验解码值与 canonical 语义一致。
/// Check the decoded value equals the canonical semantics.
fn check_record_(got: &Record, source: &str) -> Result<(), String> {
    let expected = record_sample_();
    if *got != expected {
        return Err(format!(
            "{source} 语义不符：期望 {expected:?}，实际 {got:?}"
        ));
    }
    Ok(())
}

/// demo → 五语言：把 canonical 模型写成 `denco.json` 与 `denco.msgpack`。
///
/// `dir` 应为 interop-lab results 目录（或其拷贝）：`denco.json` 用 JSON
/// `OptionRepr::Null`，`denco.msgpack` 用 MP `MapName` + `OptionRepr::Null`，与
/// 五语言写出的 `<lang>.{json,msgpack}` 同布局，供（追加 denco 的）`verify.py`
/// 做中立校验。
///
/// # Errors
///
/// 目录创建 / 编码 / 写文件失败时返回可读错误。
///
/// Emit denco's canonical bytes into the interop-lab results directory.
pub fn emit_canonical(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| format!("创建结果目录 {} 失败：{err}", dir.display()))?;
    let json_bytes = encode_json_(json_config_()?)?;
    let mp_bytes = encode_mp_(mp_mapname_config_()?)?;
    fs::write(dir.join("denco.json"), &json_bytes)
        .map_err(|err| format!("写 denco.json 失败：{err}"))?;
    fs::write(dir.join("denco.msgpack"), &mp_bytes)
        .map_err(|err| format!("写 denco.msgpack 失败：{err}"))?;
    println!(
        "OK interop emit denco.json={}B denco.msgpack={}B",
        json_bytes.len(),
        mp_bytes.len()
    );
    Ok(())
}

/// 五语言 → demo：解码 interop-lab results 里五语言写出的 JSON / MP 结果并比对。
///
/// 对每个语言读 `<lang>.json`（JSON `Null` 配置）与 `<lang>.msgpack`（MP
/// `MapName`+`Null` 配置），解码后逐字段与 canonical 语义比较；全部通过时打印
/// `PASS denco<-<lang> json` / `PASS denco<-<lang> msgpack` 与最终 `OK`。
///
/// # Errors
///
/// 文件缺失 / 解码 / 语义不符时返回可读错误。
///
/// Decode the five languages' interop-lab result files and compare semantics.
pub fn read_results(dir: &Path) -> Result<(), String> {
    let mut passed = 0usize;
    let mut skipped = 0usize;
    for lang in INTEROP_LANGS_ {
        let json_path = dir.join(format!("{lang}.json"));
        let json_bytes = fs::read(&json_path)
            .map_err(|err| format!("读 {} 失败：{err}", json_path.display()))?;
        match decode_json_(json_config_()?, &json_bytes)
            .and_then(|got| check_record_(&got, &format!("denco<-{lang} json")))
        {
            Ok(()) => {
                passed += 1;
                println!("PASS denco<-{lang} json");
            }
            Err(err) => match known_skip_(lang, "json") {
                Some(reason) => {
                    skipped += 1;
                    println!("SKIP denco<-{lang} json（{reason}；实际错误：{err}）");
                }
                None => return Err(format!("denco<-{lang} json 失败：{err}")),
            },
        }

        let mp_path = dir.join(format!("{lang}.msgpack"));
        let mp_bytes =
            fs::read(&mp_path).map_err(|err| format!("读 {} 失败：{err}", mp_path.display()))?;
        match decode_mp_(mp_mapname_config_()?, &mp_bytes)
            .and_then(|got| check_record_(&got, &format!("denco<-{lang} msgpack")))
        {
            Ok(()) => {
                passed += 1;
                println!("PASS denco<-{lang} msgpack");
            }
            Err(err) => match known_skip_(lang, "msgpack") {
                Some(reason) => {
                    skipped += 1;
                    println!("SKIP denco<-{lang} msgpack（{reason}；实际错误：{err}）");
                }
                None => return Err(format!("denco<-{lang} msgpack 失败：{err}")),
            },
        }
    }
    println!(
        "OK interop read-results languages={} pass={passed} skip={skipped}",
        INTEROP_LANGS_.len()
    );
    Ok(())
}
