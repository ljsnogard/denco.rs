//! 对比驱动：用同一组协议脚本驱动 A（组合式）与 B（扁平式）两套实现，
//! 比较动作序列、输出、错误类别与偏移，并打印手写期望序列。
//!
//! 探针用「事件序号 + 1」模拟绝对字节偏移；二者共用同一驱动，因此偏移比较
//! 只反映复合层产生错误的时机，不涉及 token 层。

use crate::primitives_::{
    DecodeAction, EncodeAck, EncodeAction, FieldKey, TokenEvent, TokenKind, TrMessageDecoder,
    TrMessageEncoder, TrMessageError, Value,
};
use crate::schema_::{
    INNER_FIELD_CODE, INNER_FIELD_COUNT, INNER_KIND_TAG_A, INNER_KIND_TAG_B, INNER_TAG_CODE,
    INNER_TAG_WIDTH, InnerKind, KIND_TAG_DEEP, KIND_TAG_NESTED, KIND_TAG_NUM, KIND_TAG_WIDTH, Kind,
    OUTER_FIELD_COUNT, OUTER_FIELD_ID, OUTER_FIELD_ITEMS, OUTER_FIELD_KIND, OUTER_FIELD_META,
    OUTER_TAG_ID, OUTER_TAG_ITEMS, OUTER_TAG_KIND, OUTER_TAG_META, OUTER_TAG_WIDTH, Outer,
    UNION_ARITY, inner_field_ref_, outer_field_ref_, sample_values_,
};
use crate::{a_, b_};

/// 一次成功解码的记录。
struct DecodedRun<O> {
    actions_: Vec<DecodeAction>,
    output_: O,
}

/// 用语义事件脚本驱动一个解码 parser；错误偏移取事件序号 + 1。
fn drive_decoder_<D: TrMessageDecoder>(
    mut machine: D,
    events: &[TokenEvent],
) -> Result<DecodedRun<D::Output>, (TrMessageError, usize)> {
    let mut actions_ = vec![machine.start()];
    for (index, event) in events.iter().enumerate() {
        match machine.on_event(*event) {
            Ok(action) => actions_.push(action),
            Err(error) => return Err((error, index + 1usize)),
        }
    }
    match machine.finish() {
        Ok(output_) => Ok(DecodedRun { actions_, output_ }),
        Err(_) => Err((TrMessageError::UnexpectedToken, events.len())),
    }
}

/// 用「动作 → ack」自动推进一个编码 generator，记录动作序列。
fn drive_encoder_<G: TrMessageEncoder>(mut machine: G) -> Vec<EncodeAction> {
    let mut actions_ = Vec::new();
    for _ in 0..1024usize {
        let action = machine.next();
        let ack = ack_for_(action);
        actions_.push(action);
        match ack {
            Some(ack) => machine.ack(ack),
            None => return actions_,
        }
    }
    panic!("编码动作序列超过 1024，疑似 generator 未收敛");
}

/// 动作对应的 ack；`Done` 没有 ack。
fn ack_for_(action: EncodeAction) -> Option<EncodeAck> {
    match action {
        EncodeAction::WriteSeqBegin { .. } => Some(EncodeAck::SeqBegin),
        EncodeAction::WriteSeqEnd => Some(EncodeAck::SeqEnd),
        EncodeAction::WriteStructBegin { .. } => Some(EncodeAck::StructBegin),
        EncodeAction::WriteStructEnd => Some(EncodeAck::StructEnd),
        EncodeAction::WriteVariantTag { .. } => Some(EncodeAck::VariantTag),
        EncodeAction::WriteFieldBegin { .. } => Some(EncodeAck::FieldBegin),
        EncodeAction::WriteFieldEnd => Some(EncodeAck::FieldEnd),
        EncodeAction::WriteField { .. } => Some(EncodeAck::Field),
        EncodeAction::WriteValue { .. } => Some(EncodeAck::Value),
        EncodeAction::Done => None,
    }
}

fn check_(failures: &mut usize, label: &str, ok: bool) {
    if ok {
        println!("  [ok] {label}");
    } else {
        println!("  [FAIL] {label}");
        *failures += 1usize;
    }
}

fn check_actions_<T: core::fmt::Debug + PartialEq>(
    failures: &mut usize,
    label: &str,
    left: &[T],
    right: &[T],
) {
    if left == right {
        println!("  [ok] {label}（{} 个动作）", left.len());
        return;
    }
    println!("  [FAIL] {label}");
    println!("    A = {left:?}");
    println!("    B = {right:?}");
    *failures += 1usize;
}

fn print_actions_<T: core::fmt::Debug>(title: &str, actions: &[T]) {
    println!("  {title}（{} 个）:", actions.len());
    for (index, action) in actions.iter().enumerate() {
        println!("    {index:>2}: {action:?}");
    }
}

/// 编码动作序列的容器栈平衡检查。
fn balanced_(actions: &[EncodeAction]) -> bool {
    let mut depth = 0usize;
    for action in actions {
        match action {
            EncodeAction::WriteStructBegin { .. } | EncodeAction::WriteSeqBegin { .. } => {
                depth += 1usize;
            }
            EncodeAction::WriteStructEnd | EncodeAction::WriteSeqEnd => {
                if depth == 0usize {
                    return false;
                }
                depth -= 1usize;
            }
            _ => {}
        }
    }
    depth == 0usize && actions.last() == Some(&EncodeAction::Done)
}

/// 把样本值展开成 MP 语义事件脚本（独立于两套 parser 的「oracle 输入」）。
fn events_for_(value: &Outer) -> Vec<TokenEvent> {
    let mut events = vec![
        TokenEvent::StructBegin {
            count: OUTER_FIELD_COUNT,
        },
        TokenEvent::FieldKey(FieldKey::Tag(OUTER_TAG_ID)),
        TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(value.id),
        },
        TokenEvent::FieldKey(FieldKey::Tag(OUTER_TAG_KIND)),
        TokenEvent::SeqBegin { count: UNION_ARITY },
    ];
    match value.kind {
        Kind::Num(number) => {
            events.push(TokenEvent::VariantTag(KIND_TAG_NUM));
            events.push(TokenEvent::Value {
                kind: TokenKind::U64,
                value: Value::U64(number),
            });
        }
        Kind::Nested(ref inner) => {
            events.push(TokenEvent::VariantTag(KIND_TAG_NESTED));
            events.push(TokenEvent::StructBegin {
                count: INNER_FIELD_COUNT,
            });
            events.push(TokenEvent::FieldKey(FieldKey::Tag(INNER_TAG_CODE)));
            events.push(TokenEvent::Value {
                kind: TokenKind::U64,
                value: Value::U64(inner.code),
            });
            events.push(TokenEvent::StructEnd);
        }
        Kind::Deep(ref inner_kind) => {
            events.push(TokenEvent::VariantTag(KIND_TAG_DEEP));
            events.push(TokenEvent::SeqBegin { count: UNION_ARITY });
            match inner_kind {
                InnerKind::A => {
                    events.push(TokenEvent::VariantTag(INNER_KIND_TAG_A));
                    events.push(TokenEvent::Value {
                        kind: TokenKind::Unit,
                        value: Value::Null,
                    });
                }
                InnerKind::B(number) => {
                    events.push(TokenEvent::VariantTag(INNER_KIND_TAG_B));
                    events.push(TokenEvent::Value {
                        kind: TokenKind::U64,
                        value: Value::U64(*number),
                    });
                }
            }
            events.push(TokenEvent::SeqEnd);
        }
    }
    events.push(TokenEvent::SeqEnd);
    events.push(TokenEvent::FieldKey(FieldKey::Tag(OUTER_TAG_ITEMS)));
    events.push(TokenEvent::SeqBegin {
        count: value.items.len(),
    });
    for item in &value.items {
        events.push(TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(*item),
        });
    }
    events.push(TokenEvent::SeqEnd);
    events.push(TokenEvent::FieldKey(FieldKey::Tag(OUTER_TAG_META)));
    events.push(TokenEvent::StructBegin {
        count: INNER_FIELD_COUNT,
    });
    events.push(TokenEvent::FieldKey(FieldKey::Tag(INNER_TAG_CODE)));
    events.push(TokenEvent::Value {
        kind: TokenKind::U64,
        value: Value::U64(value.meta.code),
    });
    events.push(TokenEvent::StructEnd);
    events.push(TokenEvent::StructEnd);
    events
}

/// 样本 #0 的手写解码动作期望。
fn expected_decode_nested_() -> Vec<DecodeAction> {
    vec![
        DecodeAction::NeedStructBegin {
            key_width: OUTER_TAG_WIDTH,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedVariantTag {
            tag_width: KIND_TAG_WIDTH,
        },
        DecodeAction::NeedStructBegin {
            key_width: INNER_TAG_WIDTH,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqEnd,
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedSeqBegin,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedSeqEnd,
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedStructBegin {
            key_width: INNER_TAG_WIDTH,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        },
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::NeedFieldOrEnd,
        DecodeAction::Done,
    ]
}

/// 样本 #0 的手写编码动作期望。
fn expected_encode_nested_() -> Vec<EncodeAction> {
    vec![
        EncodeAction::WriteStructBegin {
            count: OUTER_FIELD_COUNT,
            key_width: OUTER_TAG_WIDTH,
        },
        EncodeAction::WriteField {
            field: outer_field_ref_(OUTER_FIELD_ID),
            key_width: OUTER_TAG_WIDTH,
            kind: TokenKind::U64,
            value: crate::primitives_::ValueRef::U64(42u64),
        },
        EncodeAction::WriteFieldBegin {
            field: outer_field_ref_(OUTER_FIELD_KIND),
            key_width: OUTER_TAG_WIDTH,
        },
        EncodeAction::WriteSeqBegin { count: UNION_ARITY },
        EncodeAction::WriteVariantTag {
            tag: KIND_TAG_NESTED,
            width: KIND_TAG_WIDTH,
        },
        EncodeAction::WriteStructBegin {
            count: INNER_FIELD_COUNT,
            key_width: INNER_TAG_WIDTH,
        },
        EncodeAction::WriteField {
            field: inner_field_ref_(INNER_FIELD_CODE),
            key_width: INNER_TAG_WIDTH,
            kind: TokenKind::U64,
            value: crate::primitives_::ValueRef::U64(7u64),
        },
        EncodeAction::WriteStructEnd,
        EncodeAction::WriteSeqEnd,
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteFieldBegin {
            field: outer_field_ref_(OUTER_FIELD_ITEMS),
            key_width: OUTER_TAG_WIDTH,
        },
        EncodeAction::WriteSeqBegin { count: 2usize },
        EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: crate::primitives_::ValueRef::U64(8u64),
        },
        EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: crate::primitives_::ValueRef::U64(9u64),
        },
        EncodeAction::WriteSeqEnd,
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteFieldBegin {
            field: outer_field_ref_(OUTER_FIELD_META),
            key_width: OUTER_TAG_WIDTH,
        },
        EncodeAction::WriteStructBegin {
            count: INNER_FIELD_COUNT,
            key_width: INNER_TAG_WIDTH,
        },
        EncodeAction::WriteField {
            field: inner_field_ref_(INNER_FIELD_CODE),
            key_width: INNER_TAG_WIDTH,
            kind: TokenKind::U64,
            value: crate::primitives_::ValueRef::U64(11u64),
        },
        EncodeAction::WriteStructEnd,
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteStructEnd,
        EncodeAction::Done,
    ]
}

/// 错误用例：同一路脚本做单点破坏，比较 A/B 的错误类别与偏移。
fn error_cases_() -> Vec<(&'static str, Vec<TokenEvent>)> {
    let base = events_for_(&sample_values_()[0]);
    let mut cases = Vec::new();

    // 1. 未知 variant tag。
    let mut events = base.clone();
    let position = events
        .iter()
        .position(|event| matches!(event, TokenEvent::VariantTag(KIND_TAG_NESTED)))
        .expect("样本 #0 必须包含 Nested variant tag");
    events[position] = TokenEvent::VariantTag(0xdead_u32);
    cases.push(("未知 variant tag", events));

    // 2. Inner 未知字段 tag。
    let mut events = base.clone();
    let position = events
        .iter()
        .position(|event| matches!(event, TokenEvent::FieldKey(FieldKey::Tag(INNER_TAG_CODE))))
        .expect("样本 #0 必须包含 Inner 字段 tag");
    events[position] = TokenEvent::FieldKey(FieldKey::Tag(0x0099_u32));
    cases.push(("Inner 未知字段", events));

    // 3. Inner 缺字段：删掉 code 的 key + value。
    let mut events = base.clone();
    let inner_begin = events
        .iter()
        .position(|event| {
            matches!(
                event,
                TokenEvent::StructBegin {
                    count: INNER_FIELD_COUNT
                }
            )
        })
        .expect("样本 #0 必须包含 Inner StructBegin");
    events.drain(inner_begin + 1usize..inner_begin + 3usize);
    cases.push(("Inner 缺字段", events));

    // 4. Inner count 不匹配。
    let mut events = base.clone();
    let inner_begin = events
        .iter()
        .position(|event| {
            matches!(
                event,
                TokenEvent::StructBegin {
                    count: INNER_FIELD_COUNT
                }
            )
        })
        .expect("样本 #0 必须包含 Inner StructBegin");
    events[inner_begin] = TokenEvent::StructBegin { count: 2usize };
    cases.push(("Inner count 不匹配", events));

    // 5. id 类型不符。
    let mut events = base.clone();
    let position = events
        .iter()
        .position(|event| {
            matches!(
                event,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(42u64),
                }
            )
        })
        .expect("样本 #0 必须包含 id = 42");
    events[position] = TokenEvent::Value {
        kind: TokenKind::Unit,
        value: Value::Null,
    };
    cases.push(("id 类型不符", events));

    // 6. 重复字段 id：在第一个 id 值之后插入第二组 key + value。
    let mut events = base.clone();
    let position = events
        .iter()
        .position(|event| {
            matches!(
                event,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: Value::U64(42u64),
                }
            )
        })
        .expect("样本 #0 必须包含 id = 42");
    events.insert(
        position + 1usize,
        TokenEvent::FieldKey(FieldKey::Tag(OUTER_TAG_ID)),
    );
    events.insert(
        position + 2usize,
        TokenEvent::Value {
            kind: TokenKind::U64,
            value: Value::U64(99u64),
        },
    );
    cases.push(("重复字段 id", events));

    cases
}

/// 打印代码形状指标（状态数以源码为准，这里人工同步）。
fn print_shape_() {
    println!("\n-- 代码形状 --");
    println!(
        "A: 8 个独立机器类型（Inner/Kind/InnerKind/Outer 的 parser 与 generator），\
         每类型自己的状态 enum；父机持有 Option<子机>，无 dyn、无堆分配。"
    );
    println!("   状态 enum 变体数：decode 4+6+7+9=26，encode 4+6+9+11=30。");
    println!(
        "B: 2 个扁平 state enum（decode 20 个状态 / encode 21 个状态）+ Vec 栈；\
         类型图与宽度硬编码，子类型不可独立复用。"
    );
}

pub(crate) fn run_() {
    let mut failures = 0usize;
    println!("== parser/generator 组合方式对比探针 ==");
    println!(
        "类型图：Outer(u16){{id:u64, kind:Kind, items:Vec<u64>, meta:Inner}}; \
         Kind(u32){{Num(u64), Nested(Inner), Deep(InnerKind)}}; \
         Inner(u32){{code:u64}}; InnerKind(u32){{A, B(u64)}}"
    );
    println!(
        "宽度：Outer.TagWidth=u16({} 字节)，Kind/Inner/InnerKind.TagWidth=u32({} 字节)",
        OUTER_TAG_WIDTH.bytes_(),
        KIND_TAG_WIDTH.bytes_()
    );

    let samples = sample_values_();

    println!("\n-- 解码：A vs B --");
    let mut nested_decode = None;
    for (index, value) in samples.iter().enumerate() {
        let events = events_for_(value);
        let left = drive_decoder_(a_::OuterParser::new_(), &events);
        let right = drive_decoder_(b_::FlatParser::new_(), &events);
        match (left, right) {
            (Ok(left), Ok(right)) => {
                let label = format!("decode #{index}");
                check_actions_(
                    &mut failures,
                    &format!("{label} 动作序列 A==B"),
                    &left.actions_,
                    &right.actions_,
                );
                check_(
                    &mut failures,
                    &format!("{label} 输出 A==B"),
                    left.output_ == right.output_,
                );
                check_(
                    &mut failures,
                    &format!("{label} 输出==期望值"),
                    left.output_ == *value,
                );
                check_(
                    &mut failures,
                    &format!("{label} 末动作为 Done"),
                    left.actions_.last() == Some(&DecodeAction::Done),
                );
                if index == 0usize {
                    nested_decode = Some(left.actions_);
                }
            }
            (Err((error_left, offset_left)), Err((error_right, offset_right))) => {
                println!(
                    "  [info] decode #{index} 两侧均报错：A={error_left:?}@{offset_left}，\
                     B={error_right:?}@{offset_right}"
                );
                check_(
                    &mut failures,
                    &format!("decode #{index} 失败时 A/B 错误一致"),
                    error_left == error_right && offset_left == offset_right,
                );
            }
            _ => check_(
                &mut failures,
                &format!("decode #{index} 两侧都未成功（A/B 行为不一致）"),
                false,
            ),
        }
    }
    if let Some(actions) = &nested_decode {
        check_actions_(
            &mut failures,
            "decode #0 动作序列 == 手写期望",
            actions,
            &expected_decode_nested_(),
        );
        print_actions_("解码动作序列（样本 #0；A/B 完全相同）", actions);
    }

    println!("\n-- 编码：A vs B --");
    let mut nested_encode = None;
    for (index, value) in samples.iter().enumerate() {
        let actions = drive_encoder_(a_::OuterGen::new_(value));
        let other = drive_encoder_(b_::FlatGen::new_(value));
        let label = format!("encode #{index}");
        check_actions_(
            &mut failures,
            &format!("{label} 动作序列 A==B"),
            &actions,
            &other,
        );
        check_(
            &mut failures,
            &format!("{label} 容器栈平衡"),
            balanced_(&actions),
        );
        if index == 0usize {
            nested_encode = Some(actions);
        }
    }
    if let Some(actions) = &nested_encode {
        check_actions_(
            &mut failures,
            "encode #0 动作序列 == 手写期望",
            actions,
            &expected_encode_nested_(),
        );
        print_actions_("编码 action/ack 序列（样本 #0；A/B 完全相同）", actions);
    }

    println!("\n-- 解码错误：错误类别 + 绝对偏移 --");
    for (name, events) in error_cases_() {
        let left = drive_decoder_(a_::OuterParser::new_(), &events);
        let right = drive_decoder_(b_::FlatParser::new_(), &events);
        match (left, right) {
            (Err((error_left, offset_left)), Err((error_right, offset_right))) => {
                check_(
                    &mut failures,
                    &format!(
                        "用例「{name}」：A={error_left:?}@{offset_left}，\
                         B={error_right:?}@{offset_right}"
                    ),
                    error_left == error_right && offset_left == offset_right,
                );
            }
            _ => check_(
                &mut failures,
                &format!("用例「{name}」A/B 未同时报错"),
                false,
            ),
        }
    }

    print_shape_();

    println!("\n== 对比结论 ==");
    if failures == 0usize {
        println!(
            "全部检查通过：两种组合方式产生完全相同的 action/event/ack 序列、\
             相同输出与相同错误偏移；差别只在代码组织与可派生性。"
        );
    } else {
        println!("{failures} 项检查失败");
        std::process::exit(1);
    }
}
