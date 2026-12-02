/// 每步进后的解码器状态。
#[derive(Debug)]
pub enum DecodeMachineStatus {
    /// 解码未完成，需要继续调用 `feed` 喂入输入数据。
    Progress {
        /// 本次返回时已从 `rx` 读取的字节数量。
        read: usize,
        /// 仍需要喂入的字节数量，用 `0` 表示不确定。
        needed: usize,
    },
    /// 解码失败，给出错误时输入的缓冲区的偏移位置。
    Failure {
        /// 本次失败时已从 `rx` 读取的字节数量（也即非法输入的偏移量）。
        read: usize,
        /// 自状态机开始以来至失败时累计消耗的字节数量。
        sum: usize,
    },
    /// 解码成功，给出累计消耗了多少字节，以及完成时输入的缓冲区消耗了多少。
    Success {
        /// 本次返回时已从 `rx` 读取的字节数量。
        read: usize,
        /// 自状态机开始以来累计消耗的字节数量。
        sum: usize,
    },
}

impl DecodeMachineStatus {
    /// 本次 `feed` 从输入读取的字节数。
    pub const fn read_count(&self) -> usize {
        match self {
            Self::Progress { read, needed: _ } => *read,
            Self::Failure { read, sum: _ } => *read,
            Self::Success { read, sum: _ } => *read,
        }
    }

    /// 仍需要的字节数；非 `Progress` 时为 [`Option::None`]。
    ///
    /// `Progress` 返回 `Option::Some(0)` 表示“不确定还需要多少”。
    pub const fn needed_count(&self) -> Option<usize> {
        if let Self::Progress { read: _, needed } = self {
            Option::Some(*needed)
        } else {
            Option::None
        }
    }

    /// 成功时返回自解码开始以来累计读取的字节数。
    pub const fn total_consumed(&self) -> Option<usize> {
        if let Self::Success { read: _, sum } = self {
            Option::Some(*sum)
        } else {
            Option::None
        }
    }
}
