//! tag 碰撞解决探针：验证「显式 tag 优先 + FNV rehash + 值域检查」的确定性算法，
//! 以及最终 tag 进入 parser 的 key 匹配。
//!
//! 编译：rustc --edition 2024 tag_collision_probe.rs -o out/tag_collision_probe

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagWidth {
    U16,
    U32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKey {
    Name(&'static str),
    Tag(u32),
    Index(usize),
}

const fn fnv1a32_(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    let mut index = 0usize;
    while index < bytes.len() {
        hash ^= bytes[index] as u32;
        hash = hash.wrapping_mul(0x0100_0193u32);
        index += 1usize;
    }
    hash
}

fn mask_(width: TagWidth) -> u32 {
    match width {
        TagWidth::U16 => u16::MAX as u32,
        TagWidth::U32 => u32::MAX,
    }
}

fn truncate_(hash: u32, width: TagWidth) -> u32 {
    hash & mask_(width)
}

/// 第二轮 hash：在字段名后加域分隔符和 salt。
fn fnv_with_salt_(name: &str, salt: u32) -> u32 {
    let mut bytes = Vec::with_capacity(name.len() + 5usize);
    bytes.extend_from_slice(name.as_bytes());
    bytes.push(0x1fu8);
    bytes.extend_from_slice(&salt.to_be_bytes());
    fnv1a32_(&bytes)
}

/// 按声明顺序为字段分配 tag。
///
/// - 显式 tag 先占位；显式 tag 重复或超出值域直接报错；
/// - 计算 tag 与已分配 tag 冲突时，用 `(name, salt)` 做第二轮 hash；
/// - 值域耗尽报错。
fn resolve_tags_(
    width: TagWidth,
    names: &[&str],
    explicit: &[Option<u32>],
) -> Result<Vec<u32>, String> {
    assert_eq!(names.len(), explicit.len());
    let mask = mask_(width);
    let mut tags: Vec<Option<u32>> = vec![None; names.len()];

    // 1. 显式 tag 优先
    for (index, value) in explicit.iter().enumerate() {
        let Some(tag) = *value else {
            continue;
        };
        if tag & !mask != 0 {
            return Err(format!("显式 tag {tag} 超出 {width:?} 值域"));
        }
        if tags.iter().flatten().any(|assigned| *assigned == tag) {
            return Err(format!("显式 tag {tag} 重复"));
        }
        tags[index] = Some(tag);
    }

    // 2. 计算 tag；冲突时 rehash
    for index in 0..names.len() {
        if tags[index].is_some() {
            continue;
        }
        let name = names[index];
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                truncate_(fnv1a32_(name.as_bytes()), width)
            } else {
                truncate_(fnv_with_salt_(name, salt), width)
            };
            if tags.iter().flatten().all(|assigned| *assigned != candidate) {
                tags[index] = Some(candidate);
                break;
            }
            if salt == mask {
                return Err(format!("{width:?} tag 值域耗尽"));
            }
            salt += 1u32;
        }
    }

    Ok(tags.into_iter().map(|tag| tag.expect("所有 tag 已分配")).collect())
}

fn match_key_(key: FieldKey, tags: &[u32]) -> Option<usize> {
    match key {
        FieldKey::Name(name) => {
            let _ = name;
            None
        }
        FieldKey::Tag(tag) => tags.iter().position(|assigned| *assigned == tag),
        FieldKey::Index(index) => (index < tags.len()).then_some(index),
    }
}

fn main() {
    // f999 与 f1194 的 FNV-1a 32 低 16 位相同（11782）。
    let names = ["f999", "f1194", "f3000"];
    let naive16: Vec<u32> = names
        .iter()
        .map(|name| truncate_(fnv1a32_(name.as_bytes()), TagWidth::U16))
        .collect();
    println!("naive u16 = {:?}", naive16);
    assert_eq!(naive16[0], naive16[1], "探针需要一对 u16 碰撞");

    let resolved16 = resolve_tags_(TagWidth::U16, &names, &[None, None, None]).expect("u16 resolve");
    println!("resolved u16 = {:?}", resolved16);
    assert_ne!(resolved16[0], resolved16[1], "rehash 必须拆开碰撞");
    assert_ne!(resolved16[0], resolved16[2]);
    assert_ne!(resolved16[1], resolved16[2]);

    // 最终 tag 进入 parser 的 key 匹配
    assert_eq!(match_key_(FieldKey::Tag(resolved16[0]), &resolved16), Some(0usize));
    assert_eq!(match_key_(FieldKey::Tag(resolved16[1]), &resolved16), Some(1usize));
    assert_eq!(match_key_(FieldKey::Tag(naive16[0]), &resolved16), Some(0usize));

    // u32 下两者完整 hash 不同，不需要 rehash
    let naive32: Vec<u32> = names
        .iter()
        .map(|name| truncate_(fnv1a32_(name.as_bytes()), TagWidth::U32))
        .collect();
    println!("naive u32 = {:?}", naive32);
    assert_ne!(naive32[0], naive32[1]);
    let resolved32 = resolve_tags_(TagWidth::U32, &names, &[None, None, None]).expect("u32 resolve");
    assert_eq!(resolved32, naive32, "无碰撞时不应 rehash");

    // 显式 tag 优先，计算 tag 避开它
    let explicit = resolve_tags_(
        TagWidth::U16,
        &["alpha", "beta", "gamma"],
        &[Some(7u32), None, None],
    )
    .expect("显式 tag");
    println!("explicit u16 = {:?}", explicit);
    assert_eq!(explicit[0], 7u32);
    assert_ne!(explicit[1], 7u32);
    assert_ne!(explicit[2], 7u32);

    // 显式 tag 重复 -> 错误
    let err = resolve_tags_(
        TagWidth::U16,
        &["alpha", "beta"],
        &[Some(7u32), Some(7u32)],
    )
    .expect_err("显式 tag 重复必须报错");
    println!("explicit duplicate error = {err}");

    // 显式 tag 超出 u16 值域 -> 错误
    let err = resolve_tags_(TagWidth::U16, &["alpha"], &[Some(0x1_0000u32)])
        .expect_err("显式 tag 超值域必须报错");
    println!("explicit out-of-range error = {err}");

    println!("tag collision probe ok");
}
