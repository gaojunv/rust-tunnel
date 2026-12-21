//! 表格驱动地锁住「哪些事件可丢、哪些绝不丢」以及 drain 的顺序。

use super::*;
use crate::screen::{KeyEvent, MouseButton};

fn mv(x: i32) -> InputEvent {
    InputEvent::MouseMove {
        x,
        y: 0,
        display: 0,
    }
}

fn key(code: u32, pressed: bool) -> InputEvent {
    InputEvent::Key(KeyEvent {
        code,
        pressed,
        text: None,
        modifiers: 0,
    })
}

fn button(pressed: bool) -> InputEvent {
    InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed,
    }
}

fn is_move(event: &InputEvent) -> bool {
    matches!(event, InputEvent::MouseMove { .. })
}

/// 连续两条移动只保留最后一条（last-wins）。
#[test]
fn consecutive_moves_merge_to_the_last_one() {
    let buffer = InputBuffer::new();
    buffer.push(mv(1));
    buffer.push(mv(2));
    buffer.push(mv(3));
    assert_eq!(buffer.drain(), vec![mv(3)]);
}

/// 按下/抬起与滚轮**既不被合并，也不会被丢弃**。
#[test]
fn durable_events_are_never_merged() {
    let buffer = InputBuffer::with_capacity(2);
    buffer.push(key(65, true));
    // 队列已满（全是不可丢事件）：第二条仍是不可丢事件 → 允许超界一条。
    buffer.push(key(65, true));
    buffer.push(button(false));
    let drained = buffer.drain();
    assert_eq!(drained.len(), 3, "不可丢事件不得被容量挤掉：{drained:?}");
    assert!(drained.iter().all(|e| !is_move(e)));
}

/// 满队列时挤掉**最旧**的一条移动，其他事件原样保留。
#[test]
fn a_full_queue_evicts_the_oldest_move() {
    let buffer = InputBuffer::with_capacity(4);
    buffer.push(key(17, true)); // Ctrl 按下
    buffer.push(mv(10));
    buffer.push(mv(11)); // 与上一条合并 → 队列变成 [Ctrl, move(11)]
    buffer.push(key(65, true));
    buffer.push(button(true));
    // 此刻 len = 4（已满），队列中唯一的移动是 move(11)。
    buffer.push(key(17, false)); // 抬起 Ctrl：必须进队列
    let drained = buffer.drain();
    assert_eq!(drained.len(), 4, "挤掉一条移动后仍应恰好满：{drained:?}");
    assert!(
        drained.contains(&key(17, false)),
        "抬起必须送达：{drained:?}"
    );
    assert!(
        !drained.iter().any(is_move),
        "被挤掉的应是那条移动，其余事件原样保留：{drained:?}"
    );
    assert_eq!(
        drained,
        vec![key(17, true), key(65, true), button(true), key(17, false)],
        "除被挤掉的移动外，其余事件的相对顺序必须不变"
    );
}

/// 满队列、没有移动可挤时，不可丢事件破例超界一条；可丢的移动则被丢弃。
#[test]
fn without_an_evictable_move_only_durable_events_overflow() {
    let buffer = InputBuffer::with_capacity(2);
    buffer.push(key(17, true));
    buffer.push(button(true));
    // 满且全是不可丢事件：移动被丢弃，队列保持一致。
    buffer.push(mv(1));
    assert_eq!(buffer.drain(), vec![key(17, true), button(true)]);

    let buffer = InputBuffer::with_capacity(2);
    buffer.push(key(17, true));
    buffer.push(button(true));
    // 不可丢事件：超界一条，绝不丢抬起。
    buffer.push(key(17, false));
    let drained = buffer.drain();
    assert_eq!(drained.len(), 3, "不可丢事件应超界一条：{drained:?}");
    assert!(drained.contains(&key(17, false)));
}

/// `drain` 保持「先移动、后按下/抬起」的先后关系。
#[test]
fn drain_preserves_move_then_press_order() {
    let buffer = InputBuffer::new();
    buffer.push(mv(5));
    buffer.push(button(true));
    buffer.push(button(false));
    assert_eq!(
        buffer.drain(),
        vec![mv(5), button(true), button(false)],
        "「移到某点 → 按下」的先后关系必须保住"
    );
    assert!(!buffer.has_pending(), "drain 之后队列应为空");
}

/// `push` 必须唤醒等待中的消费者，且 `has_pending` 随之变真。
#[tokio::test]
async fn push_wakes_the_consumer() {
    let buffer = std::sync::Arc::new(InputBuffer::new());
    let producer = std::sync::Arc::clone(&buffer);
    tokio::spawn(async move {
        producer.push(mv(7));
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), buffer.notified())
        .await
        .expect("push 应唤醒 notified");
    assert!(buffer.has_pending());
    assert_eq!(buffer.drain(), vec![mv(7)]);
}

/// `clear` 丢弃全部残留（会话收尾用）。
#[test]
fn clear_drops_pending_events() {
    let buffer = InputBuffer::new();
    buffer.push(mv(1));
    buffer.push(key(17, false));
    buffer.clear();
    assert!(!buffer.has_pending());
    assert_eq!(buffer.drain().len(), 0);
}
