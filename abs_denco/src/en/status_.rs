/// 每步进后的编码器状态。
#[derive(Clone, Copy, Debug)]
pub enum EncodeMachineStatus {
    /// 编码未完成，需要继续调用 `feed` 喂入输出缓冲。
    Progress {
        /// 本次 `feed` 返回时写入了 `tx` 多少字节。
        written: usize,
        /// 仍需要的字节数量，用 `0` 表示不确定。
        needed: usize,
    },
    /// 编码已完成。
    Success {
        /// 本次 `feed` 返回时写入了 `tx` 多少字节。
        written: usize,
        /// 至完成时累计写入了多少字节。
        sum: usize,
    },
}

impl EncodeMachineStatus {
    /// 本次 `feed` 写入的字节数。
    pub const fn written_count(&self) -> usize {
        match self {
            Self::Progress { written, needed: _ } => *written,
            Self::Success { written, sum: _ } => *written,
        }
    }

    /// 仍需要的字节数；`Success` 时为 [`Option::None`]。
    ///
    /// `Progress` 返回 `Option::Some(0)` 表示“不确定还需要多少”。
    pub const fn needed_count(&self) -> Option<usize> {
        match self {
            Self::Progress { written: _, needed } => Option::Some(*needed),
            Self::Success { written: _, sum: _ } => Option::None,
        }
    }

    /// 成功时返回自编码开始以来累计写入的字节数。
    pub const fn total_consumed(&self) -> Option<usize> {
        if let Self::Success { written: _, sum } = self {
            Option::Some(*sum)
        } else {
            Option::None
        }
    }
}
