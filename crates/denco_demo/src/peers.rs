//! Rust 对端：`serde_json` 与 `rmp-serde`。
//!
//! 对端使用**平行的 serde 类型**（不给 demo 的用户类型强加 serde 依赖），作为
//! 「真实用户」侧独立编码/解码：先按对端库的默认表示写出自己的编码，再读 demo
//! 的响应直到 EOF，最后做语义校验并落证据文件。对端只实现 `--role client`，
//! demo 始终是 server。
//!
//! Rust peers (`serde_json` / `rmp-serde`). The peers use **parallel serde types**
//! (no serde on the demo user types), which is exactly how a real user would
//! integrate: each peer writes its own library's default encoding, then reads
//! the demo response until EOF and verifies the semantics.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

use crate::{
    cli::{Cli, Role, TransportKind, transport_id_},
    config::{Case, Peer, byte_equal_required_},
    transport,
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 与 demo 用户模型平行的 serde 类型（wire 字段名与 demo 模型一致）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// serde 侧 canonical 嵌套结构。
/// serde-side canonical nested struct.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SerdeMeta {
    /// 语言标识。
    /// Language tag.
    #[serde(rename = "lang")]
    lang_: String,
    /// 权重。
    /// Weight.
    #[serde(rename = "weight")]
    weight_: u64,
}

/// serde 侧 canonical 记录（字段顺序与 demo 模型一致，保证 MP Array 布局对齐）。
/// serde-side canonical record (field order matches the demo model so the MP
/// Array layout is aligned).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SerdeRecord {
    /// 记录 id。
    /// Record id.
    #[serde(rename = "id")]
    id_: u64,
    /// 名称。
    /// Name.
    #[serde(rename = "name")]
    name_: String,
    /// 是否激活。
    /// Whether the record is active.
    #[serde(rename = "active")]
    active_: bool,
    /// 分数。
    /// Score.
    #[serde(rename = "score")]
    score_: f64,
    /// 标签列表。
    /// Tag list.
    #[serde(rename = "tags")]
    tags_: Vec<String>,
    /// 嵌套元信息。
    /// Nested metadata.
    #[serde(rename = "meta")]
    meta_: SerdeMeta,
    /// 备注。
    /// Note.
    #[serde(rename = "note")]
    note_: Option<String>,
}

/// serde 侧 MP enum 四形态（serde 默认外部标签 = H：unit 裸名、payload 单 entry map）。
/// serde-side MP enum with the four shapes; serde's default external tagging is
/// exactly H (unit -> bare name, payload -> single-entry map).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum SerdeKind {
    /// unit variant。
    /// Unit variant.
    Unit,
    /// newtype variant。
    /// Newtype variant.
    Num(u64),
    /// tuple variant。
    /// Tuple variant.
    Pair(u64, bool),
    /// struct variant。
    /// Struct variant.
    Named {
        /// variant 内的 id。
        /// Id inside the variant.
        id: u64,
        /// variant 内的标签列表。
        /// Tags inside the variant.
        tags: Vec<u64>,
    },
}

/// serde 侧 MP enum 外层批容器。
/// serde-side outer batch container for the MP enum case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SerdeBatch {
    /// 批次 id。
    /// Batch id.
    #[serde(rename = "id")]
    id_: u64,
    /// 四个 variant 组成的序列。
    /// The sequence holding the four variants.
    #[serde(rename = "kinds")]
    kinds_: Vec<SerdeKind>,
}

/// 构造 serde 侧 canonical 记录样例。
/// Build the serde-side canonical record sample.
fn serde_record_sample_() -> SerdeRecord {
    SerdeRecord {
        id_: 42u64,
        name_: "denco 互操作".to_string(),
        active_: true,
        score_: 3.5f64,
        tags_: vec![
            "rust".to_string(),
            "json".to_string(),
            "msgpack".to_string(),
        ],
        meta_: SerdeMeta {
            lang_: "zh".to_string(),
            weight_: 7u64,
        },
        note_: None,
    }
}

/// 构造 serde 侧 MP enum 样例。
/// Build the serde-side MP-enum sample.
fn serde_batch_sample_() -> SerdeBatch {
    SerdeBatch {
        id_: 42u64,
        kinds_: vec![
            SerdeKind::Unit,
            SerdeKind::Num(7u64),
            SerdeKind::Pair(1u64, true),
            SerdeKind::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
        ],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 对端入口
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `peer_serde_json` bin 的入口：JSON 对端。
///
/// # Errors
///
/// case 不支持、设备/编解码/语义校验失败时返回可读错误；调用方应退出非 0。
///
/// Entry of the `peer_serde_json` bin: the JSON peer.
pub fn run_serde_json(cli: &Cli) -> Result<(), String> {
    if cli.case != Case::JsonNull {
        return Err(format!(
            "peer_serde_json 只支持 case=json-null，实际为 {}",
            cli.case.id()
        ));
    }
    let request = serde_json::to_vec(&serde_record_sample_())
        .map_err(|err| format!("serde_json 编码请求失败：{err}"))?;
    exchange_(cli, Peer::SerdeJson, &request, |response| {
        let got: SerdeRecord = serde_json::from_slice(response)
            .map_err(|err| format!("serde_json 解码 denco 响应失败：{err}"))?;
        let expected = serde_record_sample_();
        if got != expected {
            return Err(format!(
                "JSON 响应语义不符：期望 {expected:?}，实际 {got:?}"
            ));
        }
        Ok(())
    })
}

/// `peer_rmp_serde` bin 的入口：MessagePack 对端（struct Array/MapName + enum H）。
///
/// # Errors
///
/// case 不支持、设备/编解码/语义校验失败时返回可读错误；调用方应退出非 0。
///
/// Entry of the `peer_rmp_serde` bin: the MessagePack peer (Array/MapName struct
/// layouts plus enum H).
pub fn run_rmp_serde(cli: &Cli) -> Result<(), String> {
    match cli.case {
        Case::MpMapName => {
            let request = rmp_serde::to_vec_named(&serde_record_sample_())
                .map_err(|err| format!("rmp-serde 编码请求失败：{err}"))?;
            exchange_(cli, Peer::RmpSerde, &request, |response| {
                let got: SerdeRecord = rmp_serde::from_slice(response)
                    .map_err(|err| format!("rmp-serde 解码 denco 响应失败：{err}"))?;
                let expected = serde_record_sample_();
                if got != expected {
                    return Err(format!(
                        "MP MapName 响应语义不符：期望 {expected:?}，实际 {got:?}"
                    ));
                }
                Ok(())
            })
        }
        Case::MpArray => {
            let request = rmp_serde::to_vec(&serde_record_sample_())
                .map_err(|err| format!("rmp-serde 编码请求失败：{err}"))?;
            exchange_(cli, Peer::RmpSerde, &request, |response| {
                let got: SerdeRecord = rmp_serde::from_slice(response)
                    .map_err(|err| format!("rmp-serde 解码 denco 响应失败：{err}"))?;
                let expected = serde_record_sample_();
                if got != expected {
                    return Err(format!(
                        "MP Array 响应语义不符：期望 {expected:?}，实际 {got:?}"
                    ));
                }
                Ok(())
            })
        }
        Case::MpEnumH => {
            let request = rmp_serde::to_vec_named(&serde_batch_sample_())
                .map_err(|err| format!("rmp-serde 编码请求失败：{err}"))?;
            exchange_(cli, Peer::RmpSerde, &request, |response| {
                let got: SerdeBatch = rmp_serde::from_slice(response)
                    .map_err(|err| format!("rmp-serde 解码 denco 响应失败：{err}"))?;
                let expected = serde_batch_sample_();
                if got != expected {
                    return Err(format!(
                        "MP enum H 响应语义不符：期望 {expected:?}，实际 {got:?}"
                    ));
                }
                Ok(())
            })
        }
        _ => Err(format!(
            "peer_rmp_serde 只支持 case=mp-mapname|mp-array|mp-enum-h，实际为 {}",
            cli.case.id()
        )),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 「一连接一条消息」交换与证据落盘
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 客户端侧的单条消息交换：写请求 → 关闭写半部 → 读到 EOF → 语义校验 → 证据。
/// Client-side single-message exchange: write request → shutdown write half →
/// read to EOF → verify → evidence.
fn exchange_<F>(cli: &Cli, peer: Peer, request: &[u8], verify: F) -> Result<(), String>
where
    F: FnOnce(&[u8]) -> Result<(), String>,
{
    if cli.role != Role::Client {
        return Err("Rust 对端只实现 --role client（demo 是 server）".to_string());
    }
    let response = match cli.transport {
        TransportKind::Uds => {
            let path = cli
                .path
                .as_deref()
                .ok_or("--transport uds 时必须给 --path <sock>")?;
            let mut stream = transport::connect_uds_(path)?;
            transport::set_timeouts_(&stream)?;
            stream
                .write_all(request)
                .map_err(|err| format!("写请求失败：{err}"))?;
            stream
                .flush()
                .map_err(|err| format!("flush 请求失败：{err}"))?;
            // 请求写完后立即关闭写半部：demo 不需要 EOF 也能解码（自定界），
            // 但显式 shutdown 能让「对端写完」这一事件对双方都确定。
            transport::shutdown_write_(&stream)?;
            let mut response = Vec::new();
            stream
                .read_to_end(&mut response)
                .map_err(|err| format!("读响应失败：{err}"))?;
            response
        }
        TransportKind::Stdio => {
            let mut out = transport::stdout_lock_();
            out.write_all(request)
                .map_err(|err| format!("写请求失败：{err}"))?;
            out.flush()
                .map_err(|err| format!("flush 请求失败：{err}"))?;
            drop(out);
            let mut response = Vec::new();
            let mut input = transport::stdin_lock_();
            input
                .read_to_end(&mut response)
                .map_err(|err| format!("读响应失败：{err}"))?;
            response
        }
    };
    verify(&response)?;
    write_evidence_(cli, peer, request, &response)?;
    eprintln!(
        "OK peer={} case={} transport={} request_bytes={} response_bytes={} semantic=ok \
         expected_byte_equal={}",
        peer.id_(),
        cli.case.id(),
        transport_id_(cli.transport),
        request.len(),
        response.len(),
        byte_equal_required_(cli.case, peer),
    );
    Ok(())
}

/// 把对端请求与 demo 响应原始字节写入 `--evidence` 目录（供 `cmp` 与报告）。
/// Write the raw peer request and demo response into the `--evidence` directory
/// (consumed by `cmp` and the run report).
fn write_evidence_(cli: &Cli, peer: Peer, request: &[u8], response: &[u8]) -> Result<(), String> {
    let Some(dir) = cli.evidence.as_deref() else {
        return Ok(());
    };
    transport::write_evidence_(&dir.join(format!("{}-request.bin", peer.id_())), request)?;
    transport::write_evidence_(&dir.join(format!("{}-response.bin", peer.id_())), response)?;
    Ok(())
}
