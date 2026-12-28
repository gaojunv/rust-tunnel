//! 日志环形缓冲：供桌面托盘的日志面板展示最近日志。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rust_tunnel_common::protocol::ClientLogEntry;

/// 环形缓冲，默认容量 500 条，线程安全。
#[derive(Debug, Clone)]
pub struct LogBuffer {
    entries: Arc<Mutex<VecDeque<ClientLogEntry>>>,
    /// 写入序号：`push` / `clear` 时递增。供事件驱动的 UI 轮询判断日志是否有变化
    /// （避免固定节拍重绘拖住 GPU 显存），读一次只是一个原子读。
    revision: Arc<AtomicU64>,
    cap: usize,
}

impl LogBuffer {
    /// 创建指定容量的环形缓冲。
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::with_capacity(cap))),
            revision: Arc::new(AtomicU64::new(0)),
            cap,
        }
    }

    /// 创建默认容量（500）的缓冲。
    #[must_use]
    pub fn with_default_cap() -> Self {
        Self::new(500)
    }

    /// 推入一条日志，超出容量时丢弃最旧的。
    pub fn push(&self, entry: ClientLogEntry) {
        if let Ok(mut guard) = self.entries.lock() {
            if guard.len() >= self.cap {
                guard.pop_front();
            }
            guard.push_back(entry);
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 变更序号（`push` / `clear` 后递增）。
    ///
    /// 供事件驱动的 UI 侧低成本判断「有没有新日志」以决定是否重绘；容量满后长度不变，
    /// 不能拿 [`Self::len`] 当判据。
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    /// 返回最近 `n` 条日志（按时间正序，最旧在前）。
    #[must_use]
    pub fn recent(&self, n: usize) -> Vec<ClientLogEntry> {
        if let Ok(guard) = self.entries.lock() {
            let len = guard.len();
            let start = len.saturating_sub(n);
            guard.iter().skip(start).cloned().collect()
        } else {
            Vec::new()
        }
    }

    /// 返回最近 `n` 条日志（`recent_logs` 为规范名，`recent` 为别名）。
    #[must_use]
    pub fn recent_logs(&self, n: usize) -> Vec<ClientLogEntry> {
        self.recent(n)
    }

    /// 返回全部日志（按时间正序）。
    #[must_use]
    pub fn all(&self) -> Vec<ClientLogEntry> {
        self.recent(self.cap)
    }

    /// 当前条数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().map_or(0, |g| g.len())
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清空缓冲。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.clear();
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::with_default_cap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(msg: &str) -> ClientLogEntry {
        ClientLogEntry {
            timestamp: 1,
            level: "INFO".into(),
            target: "test".into(),
            message: msg.into(),
        }
    }

    #[test]
    fn test_push_and_recent() {
        let buf = LogBuffer::new(3);
        buf.push(entry("a"));
        buf.push(entry("b"));
        buf.push(entry("c"));
        assert_eq!(buf.len(), 3);
        let r = buf.recent(2);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].message, "b");
        assert_eq!(r[1].message, "c");
    }

    #[test]
    fn test_cap_overflow() {
        let buf = LogBuffer::new(2);
        buf.push(entry("a"));
        buf.push(entry("b"));
        buf.push(entry("c"));
        assert_eq!(buf.len(), 2);
        let r = buf.all();
        assert_eq!(r[0].message, "b");
        assert_eq!(r[1].message, "c");
    }

    #[test]
    fn test_clear() {
        let buf = LogBuffer::new(5);
        buf.push(entry("a"));
        buf.push(entry("b"));
        assert!(!buf.is_empty());
        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn test_default_cap() {
        let buf = LogBuffer::default();
        assert_eq!(buf.cap, 500);
    }

    #[test]
    fn test_revision_advances_on_push_and_clear() {
        let buf = LogBuffer::new(2);
        let r0 = buf.revision();
        buf.push(entry("a"));
        let r1 = buf.revision();
        assert!(r1 > r0);
        // 容量满后 push 会顶掉最旧的：长度不变，但版本号必须继续推进。
        buf.push(entry("b"));
        buf.push(entry("c"));
        assert_eq!(buf.len(), 2);
        let r2 = buf.revision();
        assert!(r2 > r1);
        buf.clear();
        assert!(buf.revision() > r2);
    }
}
