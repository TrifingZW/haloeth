//! 会话侧的实耗账本。运行通道提供轮次，计量器提供轮内序号。

use std::collections::BTreeMap;

use super::{TokenUsage, UsageRecord};

/// 单个会话的累计实耗，由事件接收端串行更新。
///
/// 新会话使用 [`Default`]，重载只恢复两个累计值。运行身份、去重状态和
/// 最近一次实报均为内存状态，不需要保存步骤或逐笔记录。
#[derive(Debug, Default)]
pub struct UsageLedger {
    total: TokenUsage,
    by_model: BTreeMap<String, TokenUsage>,
    latest: Option<(u64, UsageRecord)>,
    run_id: Option<u64>,
    // 本轮尚未消费的闭区间：起点 → 终点。顺序到达时只有一个区间，
    // 乱序时只需为缺口保留区间，不按序号跨度或历史笔数分配空间。
    unseen: BTreeMap<u64, u64>,
}

impl UsageLedger {
    /// 原样恢复存储值。旧会话可能缺少部分模型明细，不据此修正总量。
    pub fn restore(total: TokenUsage, by_model: BTreeMap<String, TokenUsage>) -> Self {
        Self {
            total,
            by_model,
            ..Self::default()
        }
    }

    /// 开始新一轮，轮次号须严格递增。重复或过期的开始通知不会重开已消费的序号。
    /// 新一轮尚无实报时，最近一次实报仍属于原轮次。
    pub fn begin_run(&mut self, run_id: u64) {
        if self.run_id.is_some_and(|id| id >= run_id) {
            return;
        }
        self.run_id = Some(run_id);
        self.unseen.clear();
        self.unseen.insert(1, u64::MAX);
    }

    /// 消费本轮的一笔实报。仅首次接纳该轮次和序号时返回 `true`。
    /// 迟到的较小序号仍参与累计，但不会覆盖较新的实报。
    pub fn apply(&mut self, run_id: u64, record: &UsageRecord) -> bool {
        if self.run_id != Some(run_id) || !self.take_sequence(record.seq) {
            return false;
        }
        self.total = self.total + record.usage;
        let entry = self.by_model.entry(record.model.clone()).or_default();
        *entry = *entry + record.usage;
        if self.latest().is_none_or(|(id, last)| id != run_id || last.seq < record.seq) {
            self.latest = Some((run_id, record.clone()));
        }
        true
    }

    /// 从包含该序号的区间扣除一个点，只保留非空的左右两段。
    fn take_sequence(&mut self, seq: u64) -> bool {
        let Some((&start, &end)) = self.unseen.range(..=seq).next_back() else {
            return false;
        };
        if seq > end {
            return false;
        }
        self.unseen.remove(&start);
        if start < seq {
            self.unseen.insert(start, seq - 1);
        }
        if seq < end {
            self.unseen.insert(seq + 1, end);
        }
        true
    }

    /// 排空运行通道后关闭该轮，拒收后续记录。请求取消时不要提前关闭，
    /// 此时生成任务还可能送出中断前已收到的实报。
    pub fn finish_run(&mut self, run_id: u64) {
        if self.run_id == Some(run_id) {
            self.unseen.clear();
        }
    }

    /// 会话累计用量，含恢复的历史总量。
    pub fn total(&self) -> TokenUsage {
        self.total
    }

    /// 按实际模型标识累计的用量。
    pub fn by_model(&self) -> &BTreeMap<String, TokenUsage> {
        &self.by_model
    }

    /// 最近一次实报的轮次和记录，按轮次、序号排序，不按回调抵达顺序排序。
    /// 仅恢复累计值时返回 [`None`]。
    pub fn latest(&self) -> Option<(u64, &UsageRecord)> {
        self.latest.as_ref().map(|(id, record)| (*id, record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(seq: u64, model: &str, input: u32, output: u32) -> UsageRecord {
        UsageRecord {
            seq,
            model: model.to_owned(),
            usage: TokenUsage::new(input, output),
        }
    }

    #[test]
    fn restore_keeps_independent_totals_without_replaying_history() {
        let total = TokenUsage::new(100, 20);
        let by_model = BTreeMap::from([("main".to_owned(), TokenUsage::new(8, 2))]);
        let mut ledger = UsageLedger::restore(total, by_model.clone());
        let main = record(1, "main", 3, 4);
        assert!(!ledger.apply(1, &main));
        assert_eq!(ledger.total(), total);
        assert_eq!(ledger.by_model(), &by_model);
        assert_eq!(ledger.latest(), None);

        ledger.begin_run(1);
        assert!(ledger.apply(1, &main));
        ledger.finish_run(1);
        let restored = UsageLedger::restore(ledger.total(), ledger.by_model().clone());
        assert_eq!(restored.total(), TokenUsage::new(103, 24));
        assert_eq!(restored.by_model()["main"], TokenUsage::new(11, 6));
        assert_eq!(restored.latest(), None);
    }

    #[test]
    fn gaps_accept_late_records_once_without_moving_latest_backwards() {
        let mut ledger = UsageLedger::default();
        ledger.begin_run(7);
        let newest = record(4, "summary", 10, 2);
        assert!(ledger.apply(7, &newest));
        assert!(ledger.apply(7, &record(2, "review", 5, 1)));
        ledger.begin_run(7);
        assert!(!ledger.apply(7, &record(2, "other", 99, 99)));
        assert!(ledger.apply(7, &record(3, "image", 0, 8)));
        assert!(ledger.apply(7, &record(1, "main", 4, 2)));
        assert!(!ledger.apply(7, &newest));
        assert_eq!(ledger.latest(), Some((7, &newest)));
        assert_eq!(ledger.total(), TokenUsage::new(19, 13));
        assert_eq!(ledger.by_model().len(), 4);
        assert_eq!(ledger.by_model()["review"], TokenUsage::new(5, 1));
        assert_eq!(ledger.unseen, BTreeMap::from([(5, u64::MAX)]));
    }

    #[test]
    fn cancellation_drains_before_close_and_the_next_run_reuses_sequences() {
        let mut ledger = UsageLedger::default();
        ledger.begin_run(8);
        let first = record(1, "main", 6, 1);
        let queued = record(2, "review", 2, 1);
        assert!(!ledger.apply(9, &first));
        assert!(ledger.apply(8, &first));
        assert!(ledger.apply(8, &queued));
        ledger.finish_run(8);
        ledger.begin_run(8);
        assert!(!ledger.apply(8, &record(3, "late", 10, 0)));

        ledger.begin_run(9);
        ledger.finish_run(8);
        ledger.begin_run(7);
        assert!(!ledger.apply(8, &first));
        assert_eq!(ledger.latest(), Some((8, &queued)));
        assert!(ledger.apply(9, &first));
        assert_eq!(ledger.latest(), Some((9, &first)));
        assert_eq!(ledger.total(), TokenUsage::new(14, 3));
        assert_eq!(ledger.by_model()["main"], TokenUsage::new(12, 2));
    }

    #[test]
    fn extreme_sequences_and_token_counts_do_not_wrap() {
        let mut ledger = UsageLedger::default();
        ledger.begin_run(u64::MAX);
        let last = record(u64::MAX, "main", u32::MAX, 1);
        assert!(!ledger.apply(u64::MAX, &record(0, "main", 1, 1)));
        assert!(ledger.apply(u64::MAX, &last));
        assert!(!ledger.apply(u64::MAX, &last));
        assert_eq!(ledger.total().total(), u32::MAX);
        assert!(ledger.apply(u64::MAX, &record(1, "main", 8, 2)));
        assert_eq!(ledger.total(), TokenUsage::new(u32::MAX, 3));
        assert!(ledger.apply(u64::MAX, &record(u64::MAX - 1, "main", 0, u32::MAX)));
        let saturated = TokenUsage::new(u32::MAX, u32::MAX);
        assert_eq!(ledger.total(), saturated);
        assert_eq!(ledger.by_model()["main"], saturated);
        assert_eq!(ledger.latest(), Some((u64::MAX, &last)));
        assert_eq!(ledger.unseen, BTreeMap::from([(2, u64::MAX - 2)]));
    }
}
