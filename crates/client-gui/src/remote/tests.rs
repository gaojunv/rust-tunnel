//! 只覆盖**纯逻辑**：门控状态机与坐标/尺寸换算。真实鼠标/键盘行为（egui 的 `hovered()`、
//! `wants_keyboard_input()`、平台注入）无法在无头环境验证，只能由这些单测锁住判定规则。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_tunnel_remote::screen::{CursorShape, DecodedPatch, ScreenPatch};
use rust_tunnel_remote::{
    DecodedFrame, DecodedNv12, DisplayInfo, FrameSink, InputEvent, KeyEvent, MouseButton,
};

use super::capture::capture_timestamp;
use super::input::{insert_key, key_event, WheelAccumulator};
use super::nv12_renderer::CompositeFrame;
use super::view_ops::{cursor_icon, scale_axis, valid_frame_dims};

use super::*;
use crate::remote::nv12_renderer::UploadChunk;

/// 构造一条鼠标按键事件（测试用）。
fn mouse_btn(button: MouseButton, pressed: bool) -> InputEvent {
    InputEvent::MouseButton { button, pressed }
}

/// 构造一条键盘事件（测试用）。
fn key_ev(code: u32, pressed: bool) -> InputEvent {
    InputEvent::Key(KeyEvent {
        code,
        pressed,
        text: None,
        modifiers: 0,
    })
}

/// `prefer H.265` 的生效值：只有「偏好开 **且** 环境变量未强制关闭」才为真。
///
/// 钉住「环境变量优先于用户偏好」——`RUST_TUNNEL_DISABLE_H265=1` 是现场排障开关，
/// 必须无条件压过设置页的开关。纯函数，不读环境变量（并行测试下读环境会互相干扰）。
#[test]
fn effective_prefer_h265_requires_pref_and_no_env_kill() {
    assert!(effective_prefer_h265(true, false), "偏好开 + 未禁用 → 生效");
    assert!(
        !effective_prefer_h265(true, true),
        "环境变量强制关闭必须压过偏好"
    );
    assert!(!effective_prefer_h265(false, false), "偏好关 → 不生效");
    assert!(!effective_prefer_h265(false, true), "两者都关 → 不生效");
}

// ── InputGate：鼠标按键门控矩阵 ──────────────────────────────────

#[test]
fn mouse_press_outside_image_is_not_forwarded() {
    let mut gate = InputGate::default();
    // 指针不在画面上（点工具条 / 在输入框里点）→ 按下绝不转达。
    assert_eq!(gate.mouse_button(MouseButton::Left, true, false), None);
    // 这次按下从未转达，抬起也不能凭空发出。
    assert_eq!(gate.mouse_button(MouseButton::Left, false, false), None);
}

#[test]
fn mouse_press_inside_image_is_forwarded() {
    let mut gate = InputGate::default();
    assert_eq!(
        gate.mouse_button(MouseButton::Left, true, true),
        Some(mouse_btn(MouseButton::Left, true))
    );
}

/// 同一帧内完成的「按下 + 抬起」：两条边沿都必须转达（点击不能凭空消失）。
///
/// 回归锁：修之前这里读的是 `PointerState::button_down()` 的**电平**，而 egui 文档明说
/// 「a press can be shorter than one frame」——短按的那一帧读到的电平已经是 `false`，电平式
/// 边沿检测把整次点击吞掉；而鼠标移动是读指针位置（电平），照常工作，于是现场表现就是
/// 「画面在动、悬停正常，唯独点击没反应」。
#[test]
fn press_and_release_in_one_frame_are_both_forwarded() {
    let mut gate = InputGate::default();
    assert_eq!(
        gate.mouse_button(MouseButton::Left, true, true),
        Some(mouse_btn(MouseButton::Left, true))
    );
    assert_eq!(
        gate.mouse_button(MouseButton::Left, false, true),
        Some(mouse_btn(MouseButton::Left, false))
    );
}

/// 漏掉一次「抬起」事件之后，下一次「按下」仍必须转达。
///
/// 回归锁：修之前门控用 `mouse_seen[idx]` 电平做边沿检测，而电平跨帧保持、只由按键事件改写——
/// 一次漏掉的抬起会让它**永久**停在「按下」，此后每次按下都被当成「无状态变化」丢掉，表现为
/// 「点过一次之后鼠标键彻底失效」。改成边沿后，事件流里有什么边沿就转达什么边沿。
#[test]
fn missed_release_does_not_swallow_the_next_press() {
    let mut gate = InputGate::default();
    assert_eq!(
        gate.mouse_button(MouseButton::Left, true, true),
        Some(mouse_btn(MouseButton::Left, true))
    );
    // 抬起事件丢了（未调用 `mouse_button(.., false, ..)`）→ 直接又来一次按下边沿，仍要转达。
    assert_eq!(
        gate.mouse_button(MouseButton::Left, true, true),
        Some(mouse_btn(MouseButton::Left, true))
    );
    // 远端此刻只见过按下：会话收尾的 `release_all` 会把抬起补齐（幂等，重复调用返回空）。
    assert_eq!(
        gate.release_all(),
        vec![mouse_btn(MouseButton::Left, false)]
    );
}

#[test]
fn mouse_release_is_forwarded_even_after_pointer_left_image() {
    let mut gate = InputGate::default();
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    // 按下已转达过 → 即便指针已移出画面（甚至窗口），抬起仍必须转达。
    assert_eq!(
        gate.mouse_button(MouseButton::Left, false, false),
        Some(mouse_btn(MouseButton::Left, false))
    );
    // 再抬起（本就没按下）→ 不转达。
    assert_eq!(gate.mouse_button(MouseButton::Left, false, false), None);
}

#[test]
fn mouse_button_gating_is_per_button() {
    let mut gate = InputGate::default();
    // 右键在画面外按下不转达；左键在画面内按下转达——两者互不影响。
    assert_eq!(gate.mouse_button(MouseButton::Right, true, false), None);
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    assert_eq!(gate.mouse_button(MouseButton::Right, false, true), None);
    assert!(gate.mouse_button(MouseButton::Left, false, true).is_some());
}

/// 在画面上拖出画面：按下时在画面内、抬起时指针已在画面外 —— 抬起仍要转达。
#[test]
fn mouse_drag_starting_in_image_releases_when_outside() {
    let mut gate = InputGate::default();
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    // 拖动期间指针离开画面：`pointer_in_image` 由「指针是否落在画面矩形内」决定，这里验证
    // 「指针在画面外」时不会凭空多出一次按下、抬起照发。
    assert_eq!(gate.mouse_button(MouseButton::Left, true, false), None);
    assert_eq!(
        gate.mouse_button(MouseButton::Left, false, false),
        Some(mouse_btn(MouseButton::Left, false))
    );
}

// ── InputGate：滚轮门控 ──────────────────────────────────────────

#[test]
fn wheel_only_forwards_when_pointer_in_image() {
    assert_eq!(InputGate::wheel(false, 3, -4), None);
    assert_eq!(InputGate::wheel(true, 0, 0), None);
    assert_eq!(
        InputGate::wheel(true, 3, -4),
        Some(InputEvent::Wheel { dx: 3, dy: -4 })
    );
}

// ── 滚轮换算：egui 的点 → 注入端的行（齿）────────────────────────

#[test]
fn wheel_points_convert_to_notches() {
    let mut wheel = WheelAccumulator::default();
    // 一格鼠标滚轮 = `line_scroll_speed`(40) 点 → 恰好一行（注入端一次 WHEEL_DELTA）。
    assert_eq!(wheel.push(0.0, 40.0, 40.0), (0, 1));
    assert_eq!(wheel.push(0.0, -40.0, 40.0), (0, -1));
    // 同一帧里连滚两格 / 横向同理。
    assert_eq!(wheel.push(0.0, 80.0, 40.0), (0, 2));
    assert_eq!(wheel.push(40.0, 0.0, 40.0), (1, 0));
    assert_eq!(wheel.push(0.0, 0.0, 40.0), (0, 0));
}

#[test]
fn wheel_touchpad_deltas_accumulate_across_frames() {
    let mut wheel = WheelAccumulator::default();
    // 触控板每帧 15 点：30 点还不够一行，攒到 45 点发一行、余 5 点。
    assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 0));
    assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 0));
    assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 1));
    // 余量留到下一帧：再来 35 点正好凑满一行。
    assert_eq!(wheel.push(0.0, 35.0, 40.0), (0, 1));
}

#[test]
fn wheel_reversal_discards_partial_remainder() {
    let mut wheel = WheelAccumulator::default();
    assert_eq!(wheel.push(0.0, 30.0, 40.0), (0, 0));
    // 反向：旧的 30 点余量作废，本次 20 点不足一行 → 不发。
    assert_eq!(wheel.push(0.0, -20.0, 40.0), (0, 0));
    // 继续反向攒到 40 点 → 发一行。
    assert_eq!(wheel.push(0.0, -20.0, 40.0), (0, -1));
}

#[test]
fn wheel_falls_back_when_points_per_line_invalid() {
    let mut wheel = WheelAccumulator::default();
    // 0 / NaN / 负数都退回 40 点一行：绝不能除出 inf 或把滚动吞掉。
    assert_eq!(wheel.push(0.0, 40.0, 0.0), (0, 1));
    assert_eq!(wheel.push(0.0, 40.0, f32::NAN), (0, 1));
    assert_eq!(wheel.push(0.0, 40.0, -5.0), (0, 1));
}

// ── InputGate：键盘 / 文本 / 修饰键门控 ──────────────────────────

#[test]
fn key_press_requires_keyboard_gate() {
    let mut gate = InputGate::default();
    // 有控件在吃键盘（或窗口失焦）→ 按下不转达。
    assert!(gate.key(keycode::ENTER, true, false, 0).is_empty());
    // 未转达过按下的抬起也不转达。
    assert!(gate.key(keycode::ENTER, false, false, 0).is_empty());
}

#[test]
fn key_release_is_forwarded_after_gated_press_even_if_gate_closed() {
    let mut gate = InputGate::default();
    assert_eq!(
        gate.key(keycode::ENTER, true, true, 0),
        vec![key_ev(keycode::ENTER, true)]
    );
    // 随后门控关闭（失焦 / 输入框获得焦点）→ key() 的补偿路径把该键补发抬起，远端不会卡住 Enter。
    assert_eq!(
        gate.key(keycode::ENTER, false, false, 0),
        vec![key_ev(keycode::ENTER, false)]
    );
}

/// 门控关闭时 `key()` 走与 `modifiers()` 对称的补偿路径：回收已转达按下的键。
#[test]
fn key_recovers_forwarded_keys_when_gate_closes() {
    let mut gate = InputGate::default();
    // 门控开启时按下方向键 → 转达按下。
    assert_eq!(
        gate.key(keycode::ARROW_UP, true, true, 0),
        vec![key_ev(keycode::ARROW_UP, true)]
    );
    // 失焦（门控关闭）：不再转发任何按下，而是把该键补发抬起。
    assert_eq!(
        gate.key(keycode::ARROW_UP, true, false, 0),
        vec![key_ev(keycode::ARROW_UP, false)]
    );
    // 幂等：状态已清干净，重复调用（无论 pressed 真假）都不再重发抬起。
    assert!(gate.key(keycode::ARROW_UP, true, false, 0).is_empty());
    assert!(gate.key(keycode::ARROW_UP, false, false, 0).is_empty());
    // 退出捕获用的 `release_all` 也已是空。
    assert!(gate.release_all().is_empty());
}

/// 门控关闭后重新开启，同一个键必须能再次产生「按下」边沿（不因状态残留被吞掉）。
#[test]
fn key_can_press_again_after_gate_reopens() {
    let mut gate = InputGate::default();
    assert_eq!(
        gate.key(keycode::ENTER, true, true, 0),
        vec![key_ev(keycode::ENTER, true)]
    );
    // 门控关闭 → 补发抬起、清空 keys_forwarded。
    assert_eq!(
        gate.key(keycode::ENTER, true, false, 0),
        vec![key_ev(keycode::ENTER, false)]
    );
    // 重新放行：同一键再次按下必须能产生新的「按下」边沿。
    assert_eq!(
        gate.key(keycode::ENTER, true, true, 0),
        vec![key_ev(keycode::ENTER, true)]
    );
}

/// `release_keys` 只回收键盘（不动鼠标），且幂等。
#[test]
fn release_keys_leaves_mouse_untouched_and_is_idempotent() {
    let mut gate = InputGate::default();
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    assert_eq!(
        gate.key(keycode::ENTER, true, true, 0),
        vec![key_ev(keycode::ENTER, true)]
    );
    assert_eq!(
        gate.key(keycode::F1, true, true, 0),
        vec![key_ev(keycode::F1, true)]
    );
    let released = gate.release_keys();
    assert!(released.contains(&key_ev(keycode::ENTER, false)));
    assert!(released.contains(&key_ev(keycode::F1, false)));
    // 鼠标键未被键盘回收触碰，仍处于「已转达按下」。
    assert_eq!(
        gate.mouse_button(MouseButton::Left, false, true),
        Some(mouse_btn(MouseButton::Left, false))
    );
    // 幂等：再次回收键盘返回空。
    assert!(gate.release_keys().is_empty());
}

#[test]
fn modifiers_forward_edge_then_release_when_gate_closes() {
    let mut gate = InputGate::default();
    // Ctrl 按下边沿 → 转达按下。
    assert_eq!(
        gate.modifiers(modifier::CTRL, true),
        vec![InputEvent::Key(KeyEvent {
            code: keycode::CTRL,
            pressed: true,
            text: None,
            modifiers: modifier::CTRL
        })]
    );
    // 门控关闭 → 补发 Ctrl 抬起（否则远端残留一个按下的 Ctrl）。
    assert_eq!(
        gate.modifiers(modifier::CTRL, false),
        vec![key_ev(keycode::CTRL, false)]
    );
    // 重新放行：基线已同步为 CTRL，不应凭空再产生一次「按下」边沿。
    assert!(gate.modifiers(modifier::CTRL, true).is_empty());
    // 真正的抬起边沿照常转达。
    assert_eq!(gate.modifiers(0, true), vec![key_ev(keycode::CTRL, false)]);
}

#[test]
fn modifiers_single_disabled_frame_without_forwarded_modifier_emits_nothing() {
    let mut gate = InputGate::default();
    // 从没转达过修饰键按下时，门控关闭不应凭空发抬起。
    assert!(gate.modifiers(modifier::SHIFT, false).is_empty());
}

// ── InputGate：退出捕获时的清理 ─────────────────────────────────

#[test]
fn reset_clears_state_without_releasing() {
    let mut gate = InputGate::default();
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    assert!(!gate.key(keycode::ENTER, true, true, 0).is_empty());
    assert!(!gate.modifiers(modifier::CTRL, true).is_empty());
    // 会话结束 / 切模式：状态清干净，且不补发（会话已不可达）。
    gate.reset();
    assert!(gate.release_all().is_empty());
    // 复位后，未转达过按下的抬起不会被转发（避免凭空发松开）。
    assert_eq!(gate.mouse_button(MouseButton::Left, false, true), None);
    assert!(gate.key(keycode::ENTER, false, true, 0).is_empty());
    assert!(gate.modifiers(0, true).is_empty());
}

#[test]
fn release_all_emits_release_for_everything_forwarded_then_empties() {
    let mut gate = InputGate::default();
    assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
    assert!(gate.mouse_button(MouseButton::Middle, true, true).is_some());
    assert!(!gate.key(keycode::ENTER, true, true, 0).is_empty());
    assert!(!gate.modifiers(modifier::CTRL, true).is_empty());

    let released = gate.release_all();
    assert!(released.contains(&mouse_btn(MouseButton::Left, false)));
    assert!(released.contains(&mouse_btn(MouseButton::Middle, false)));
    assert!(released.contains(&key_ev(keycode::ENTER, false)));
    assert!(released.contains(&key_ev(keycode::CTRL, false)));
    // 第二次调用已无内容可释放。
    assert!(gate.release_all().is_empty());
}

// ── 键码 / 修饰键映射 ───────────────────────────────────────────

#[test]
fn egui_key_to_code_maps_specials() {
    assert_eq!(egui_key_to_code(egui::Key::Enter), Some(keycode::ENTER));
    assert_eq!(egui_key_to_code(egui::Key::Escape), Some(keycode::ESCAPE));
    assert_eq!(
        egui_key_to_code(egui::Key::ArrowUp),
        Some(keycode::ARROW_UP)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::ArrowLeft),
        Some(keycode::ARROW_LEFT)
    );
    assert_eq!(egui_key_to_code(egui::Key::Insert), Some(keycode::INSERT));
    assert_eq!(egui_key_to_code(egui::Key::F1), Some(keycode::F1));
    assert_eq!(egui_key_to_code(egui::Key::F12), Some(keycode::F1 + 11));
    assert_eq!(egui_key_to_code(egui::Key::F13), Some(keycode::F13));
    assert_eq!(egui_key_to_code(egui::Key::F24), Some(keycode::F24));
    // F25 以上没有跨平台键码；egui 的伪键（Copy/Cut/Paste）也不能当普通键发。
    assert_eq!(egui_key_to_code(egui::Key::F25), None);
    assert_eq!(egui_key_to_code(egui::Key::Copy), None);
    assert_eq!(egui_key_to_code(egui::Key::Cut), None);
    assert_eq!(egui_key_to_code(egui::Key::Paste), None);
}

/// 可打印键也必须映射成键码（`A`/`Num0` 不再是 `None`）——否则 Ctrl+A 之类的组合键
/// 根本发不出去。
#[test]
fn egui_key_to_code_maps_printable_keys() {
    assert_eq!(egui_key_to_code(egui::Key::A), Some(keycode::LETTER_A));
    assert_eq!(egui_key_to_code(egui::Key::Z), Some(keycode::LETTER_Z));
    assert_eq!(egui_key_to_code(egui::Key::C), Some(keycode::LETTER_A + 2));
    assert_eq!(egui_key_to_code(egui::Key::Num0), Some(keycode::DIGIT_0));
    assert_eq!(egui_key_to_code(egui::Key::Num9), Some(keycode::DIGIT_9));
    assert_eq!(egui_key_to_code(egui::Key::Minus), Some(keycode::MINUS));
    assert_eq!(egui_key_to_code(egui::Key::Equals), Some(keycode::EQUALS));
    assert_eq!(
        egui_key_to_code(egui::Key::OpenBracket),
        Some(keycode::OPEN_BRACKET)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::CloseBracket),
        Some(keycode::CLOSE_BRACKET)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::Backslash),
        Some(keycode::BACKSLASH)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::Semicolon),
        Some(keycode::SEMICOLON)
    );
    assert_eq!(egui_key_to_code(egui::Key::Quote), Some(keycode::QUOTE));
    assert_eq!(
        egui_key_to_code(egui::Key::Backtick),
        Some(keycode::BACKTICK)
    );
    assert_eq!(egui_key_to_code(egui::Key::Comma), Some(keycode::COMMA));
    assert_eq!(egui_key_to_code(egui::Key::Period), Some(keycode::PERIOD));
    assert_eq!(egui_key_to_code(egui::Key::Slash), Some(keycode::SLASH));
    assert_eq!(egui_key_to_code(egui::Key::Space), Some(keycode::SPACE));
    // 上档标点 → 同一物理键（Shift 由修饰键事件单独转发）。
    assert_eq!(egui_key_to_code(egui::Key::Colon), Some(keycode::SEMICOLON));
    assert_eq!(egui_key_to_code(egui::Key::Plus), Some(keycode::EQUALS));
    assert_eq!(
        egui_key_to_code(egui::Key::Exclamationmark),
        Some(keycode::DIGIT_0 + 1)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::OpenCurlyBracket),
        Some(keycode::OPEN_BRACKET)
    );
    assert_eq!(
        egui_key_to_code(egui::Key::CloseCurlyBracket),
        Some(keycode::CLOSE_BRACKET)
    );
    assert_eq!(egui_key_to_code(egui::Key::Pipe), Some(keycode::BACKSLASH));
    assert_eq!(
        egui_key_to_code(egui::Key::Questionmark),
        Some(keycode::SLASH)
    );
}

/// 键码区间不得撞号：若按「F1 + (n-1)」扩展，F21..=F24 会落在 40..=43，正好与
/// CTRL/SHIFT/ALT/META 撞在一起（F21 会被注入成 Ctrl）。
#[test]
fn keycode_ranges_do_not_collide() {
    assert_eq!(keycode::F13, 0x140);
    assert_eq!(keycode::F24, 0x14B);
    assert_eq!(keycode::CTRL, 40);
    assert_ne!(egui_key_to_code(egui::Key::F21), Some(keycode::CTRL));
    assert_ne!(egui_key_to_code(egui::Key::F22), Some(keycode::SHIFT));
    assert_ne!(egui_key_to_code(egui::Key::F23), Some(keycode::ALT));
    assert_ne!(egui_key_to_code(egui::Key::F24), Some(keycode::META));
    // 可打印区间与修饰键/功能键也不重叠（编译期断言）。
    const { assert!(keycode::LETTER_A > keycode::META) };
    const { assert!(keycode::F13 > keycode::SLASH) };
    // Caps Lock 位于特殊键段末尾（INSERT=15 之后、F1=20 之前），不撞修饰键/F 键。
    assert_eq!(keycode::CAPS_LOCK, 16);
    const { assert!(keycode::CAPS_LOCK > keycode::INSERT && keycode::CAPS_LOCK < keycode::F1) };
}

#[test]
fn code_to_enigo_round_trips_specials_and_f_keys() {
    assert_eq!(code_to_enigo(keycode::ENTER), Some(enigo::Key::Return));
    assert_eq!(code_to_enigo(keycode::ESCAPE), Some(enigo::Key::Escape));
    assert_eq!(code_to_enigo(keycode::CTRL), Some(enigo::Key::Control));
    assert_eq!(code_to_enigo(keycode::INSERT), Some(insert_key()));
    assert!(code_to_enigo(keycode::INSERT).is_some());
    assert_eq!(
        code_to_enigo(keycode::CAPS_LOCK),
        Some(enigo::Key::CapsLock)
    );
    assert_eq!(code_to_enigo(keycode::F1), Some(enigo::Key::F1));
    assert_eq!(code_to_enigo(keycode::F1 + 11), Some(enigo::Key::F12));
    assert_eq!(code_to_enigo(keycode::F13), Some(enigo::Key::F13));
    // F21..=F24 在 macOS 没有 enigo 变体，故只在 Windows/Linux 断言。
    #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
    {
        assert_eq!(code_to_enigo(keycode::F13 + 8), Some(enigo::Key::F21));
        assert_eq!(code_to_enigo(keycode::F24), Some(enigo::Key::F24));
    }
    // 未知码静默忽略（不 panic）。
    assert_eq!(code_to_enigo(keycode::TEXT), None);
    assert_eq!(code_to_enigo(keycode::F1 + 12), None);
    assert_eq!(code_to_enigo(u32::MAX), None);
}

/// 可打印键一律走 `Key::Other(raw)`（VK / CGKeyCode / keysym），由被控端布局解成字符。
#[test]
fn code_to_enigo_maps_printables_to_platform_raw_keys() {
    for code in [
        keycode::LETTER_A,
        keycode::LETTER_Z,
        keycode::DIGIT_0,
        keycode::DIGIT_9,
        keycode::MINUS,
        keycode::EQUALS,
        keycode::OPEN_BRACKET,
        keycode::CLOSE_BRACKET,
        keycode::BACKSLASH,
        keycode::SEMICOLON,
        keycode::QUOTE,
        keycode::BACKTICK,
        keycode::COMMA,
        keycode::PERIOD,
        keycode::SLASH,
    ] {
        assert!(
            matches!(code_to_enigo(code), Some(enigo::Key::Other(_))),
            "键码 {code:#x} 应映射成 Key::Other"
        );
    }
    #[cfg(target_os = "windows")]
    {
        assert_eq!(
            code_to_enigo(keycode::LETTER_A),
            Some(enigo::Key::Other(0x41))
        );
        assert_eq!(
            code_to_enigo(keycode::DIGIT_0),
            Some(enigo::Key::Other(0x30))
        );
        assert_eq!(
            code_to_enigo(keycode::SEMICOLON),
            Some(enigo::Key::Other(0xBA))
        );
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(code_to_enigo(keycode::LETTER_A), Some(enigo::Key::Other(0)));
        assert_eq!(code_to_enigo(keycode::DIGIT_0), Some(enigo::Key::Other(29)));
        assert_eq!(
            code_to_enigo(keycode::SEMICOLON),
            Some(enigo::Key::Other(41))
        );
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        assert_eq!(
            code_to_enigo(keycode::LETTER_A),
            Some(enigo::Key::Other(u32::from(b'a')))
        );
        assert_eq!(
            code_to_enigo(keycode::SEMICOLON),
            Some(enigo::Key::Other(u32::from(b';')))
        );
    }
}

/// 跨平台键码 → Windows 虚拟键码（实例注入路径）。锁住几个易错项：
/// 方向键的 VK 顺序、F1..=F12 / F13..=F24 两段连续区间、可打印键的 OEM VK、
/// 以及「文本键/未知码不给 VK」。
#[test]
fn code_to_vk_maps_specials_and_f_keys() {
    assert_eq!(code_to_vk(keycode::ENTER), Some(0x0D));
    assert_eq!(code_to_vk(keycode::TAB), Some(0x09));
    assert_eq!(code_to_vk(keycode::BACKSPACE), Some(0x08));
    assert_eq!(code_to_vk(keycode::ESCAPE), Some(0x1B));
    assert_eq!(code_to_vk(keycode::DELETE), Some(0x2E));
    assert_eq!(code_to_vk(keycode::INSERT), Some(0x2D));
    assert_eq!(code_to_vk(keycode::CAPS_LOCK), Some(0x14));
    // 方向键不是按上下左右的「直觉顺序」排的：LEFT/UP/RIGHT/DOWN = 25/26/27/28。
    assert_eq!(code_to_vk(keycode::ARROW_LEFT), Some(0x25));
    assert_eq!(code_to_vk(keycode::ARROW_UP), Some(0x26));
    assert_eq!(code_to_vk(keycode::ARROW_RIGHT), Some(0x27));
    assert_eq!(code_to_vk(keycode::ARROW_DOWN), Some(0x28));
    assert_eq!(code_to_vk(keycode::HOME), Some(0x24));
    assert_eq!(code_to_vk(keycode::END), Some(0x23));
    assert_eq!(code_to_vk(keycode::PAGE_UP), Some(0x21));
    assert_eq!(code_to_vk(keycode::PAGE_DOWN), Some(0x22));
    assert_eq!(code_to_vk(keycode::SPACE), Some(0x20));
    assert_eq!(code_to_vk(keycode::CTRL), Some(0x11));
    assert_eq!(code_to_vk(keycode::SHIFT), Some(0x10));
    assert_eq!(code_to_vk(keycode::ALT), Some(0x12));
    assert_eq!(code_to_vk(keycode::META), Some(0x5B));
    // F1..=F12 是 0x70..=0x7B 的连续区间（跨平台键码只给 F1，F12 = F1 + 11）。
    assert_eq!(code_to_vk(keycode::F1), Some(0x70));
    assert_eq!(code_to_vk(keycode::F1 + 11), Some(0x7B));
    for i in 0..12 {
        assert_eq!(
            code_to_vk(keycode::F1 + i),
            Some(0x70 + u16::try_from(i).unwrap())
        );
    }
    // F13..=F24 是 0x7C..=0x87 的另一段连续区间。
    assert_eq!(code_to_vk(keycode::F13), Some(0x7C));
    assert_eq!(code_to_vk(keycode::F24), Some(0x87));
    for i in 0..12 {
        assert_eq!(
            code_to_vk(keycode::F13 + i),
            Some(0x7C + u16::try_from(i).unwrap())
        );
    }
    // 文本键与未知码不给 VK（文本是旧控制器的遗留路径）。
    assert_eq!(code_to_vk(keycode::TEXT), None);
    assert_eq!(code_to_vk(keycode::F1 + 12), None);
    assert_eq!(code_to_vk(u32::MAX), None);
}

/// 可打印键 → VK。这些常量是所有平台都能编译/运行的（`code_to_vk` 不依赖目标平台）。
#[test]
fn code_to_vk_maps_printables() {
    // 字母 A..=Z → 0x41..=0x5A；数字 0..=9 → 0x30..=0x39。
    assert_eq!(code_to_vk(keycode::LETTER_A), Some(0x41));
    assert_eq!(code_to_vk(keycode::LETTER_Z), Some(0x5A));
    assert_eq!(code_to_vk(keycode::DIGIT_0), Some(0x30));
    assert_eq!(code_to_vk(keycode::DIGIT_9), Some(0x39));
    for i in 0..26 {
        assert_eq!(
            code_to_vk(keycode::LETTER_A + i),
            Some(0x41 + u16::try_from(i).unwrap())
        );
    }
    // OEM 标点键。
    assert_eq!(code_to_vk(keycode::MINUS), Some(0xBD));
    assert_eq!(code_to_vk(keycode::EQUALS), Some(0xBB));
    assert_eq!(code_to_vk(keycode::OPEN_BRACKET), Some(0xDB));
    assert_eq!(code_to_vk(keycode::CLOSE_BRACKET), Some(0xDD));
    assert_eq!(code_to_vk(keycode::BACKSLASH), Some(0xDC));
    assert_eq!(code_to_vk(keycode::SEMICOLON), Some(0xBA));
    assert_eq!(code_to_vk(keycode::QUOTE), Some(0xDE));
    assert_eq!(code_to_vk(keycode::BACKTICK), Some(0xC0));
    assert_eq!(code_to_vk(keycode::COMMA), Some(0xBC));
    assert_eq!(code_to_vk(keycode::PERIOD), Some(0xBE));
    assert_eq!(code_to_vk(keycode::SLASH), Some(0xBF));
}

#[test]
fn egui_modifiers_sets_each_bit() {
    assert_eq!(egui_modifiers(egui::Modifiers::NONE), 0);
    assert_eq!(egui_modifiers(egui::Modifiers::ALT), modifier::ALT);
    assert_eq!(egui_modifiers(egui::Modifiers::CTRL), modifier::CTRL);
    assert_eq!(egui_modifiers(egui::Modifiers::SHIFT), modifier::SHIFT);
    assert_eq!(egui_modifiers(egui::Modifiers::MAC_CMD), modifier::META);
    assert_eq!(
        egui_modifiers(egui::Modifiers::CTRL | egui::Modifiers::ALT | egui::Modifiers::SHIFT),
        modifier::CTRL | modifier::ALT | modifier::SHIFT
    );
}

/// 回归锁：META **只能**来自 `mac_cmd`。
///
/// 修之前用的是 `m.command`，而 egui 的 `command` 在 Windows/Linux 上就等于 Ctrl——
/// 于是按一次 Ctrl 会同时给远端按下 Win 键，污染所有 Ctrl 快捷键。
#[test]
fn egui_modifiers_never_derives_meta_from_command() {
    // Windows/Linux 的 Ctrl（`command = true` 但 `mac_cmd = false`）只有 CTRL 位。
    assert_eq!(egui_modifiers(egui::Modifiers::COMMAND), 0);
    let windows_ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..egui::Modifiers::NONE
    };
    assert_eq!(egui_modifiers(windows_ctrl), modifier::CTRL);
    assert_eq!(egui_modifiers(windows_ctrl) & modifier::META, 0);
    // 真正的 ⌘（macOS）才给 META。
    assert_eq!(egui_modifiers(egui::Modifiers::MAC_CMD), modifier::META);
}

// ── InputGate：剪贴板快捷键合成 ─────────────────────────────────

#[test]
fn shortcut_click_uses_already_forwarded_modifier() {
    let mut gate = InputGate::default();
    // Ctrl 已由 `modifiers()` 转达按下 → 只发 C 的按下+抬起。
    assert_eq!(gate.modifiers(modifier::CTRL, true).len(), 1);
    assert_eq!(
        gate.shortcut_click(
            keycode::LETTER_A + 2,
            modifier::CTRL,
            keycode::CTRL,
            modifier::CTRL
        ),
        vec![
            key_event(keycode::LETTER_A + 2, true, None, modifier::CTRL),
            key_event(keycode::LETTER_A + 2, false, None, modifier::CTRL),
        ]
    );
    // 合成点按不进 `keys_forwarded`：会话收尾不会补发一对多余的抬起。
    assert!(gate.release_keys().is_empty());
}

#[test]
fn shortcut_click_synthesises_modifier_when_not_forwarded() {
    let mut gate = InputGate::default();
    // 修饰键边沿没赶上：临时补一对，顺序必须是 mod down / key down / key up / mod up。
    assert_eq!(
        gate.shortcut_click(
            keycode::LETTER_A + 23,
            modifier::CTRL,
            keycode::CTRL,
            modifier::CTRL
        ),
        vec![
            key_event(keycode::CTRL, true, None, modifier::CTRL),
            key_event(keycode::LETTER_A + 23, true, None, modifier::CTRL),
            key_event(keycode::LETTER_A + 23, false, None, modifier::CTRL),
            key_event(keycode::CTRL, false, None, modifier::CTRL),
        ]
    );
    // 临时补的修饰键抬起后状态归零，不留待回收。
    assert!(gate.release_all().is_empty());
}

// ── 坐标 / 尺寸换算的边界 ───────────────────────────────────────

#[test]
fn scale_axis_is_bounded_and_never_panics() {
    // 显示区域宽度为 0（画面还没布局好）→ 0，不做除零。
    assert_eq!(scale_axis(10.0, 0.0, 1920), 0);
    assert_eq!(scale_axis(0.0, -5.0, 1920), 0);
    // 左 / 上溢出被夹到 0；右 / 下溢出被夹到 max。
    assert_eq!(scale_axis(-100.0, 100.0, 100), 0);
    assert_eq!(scale_axis(50.0, 100.0, 100), 50);
    assert_eq!(scale_axis(200.0, 100.0, 100), 100);
    // 极大 / 极小偏移不 panic、不产生负数或溢出。
    assert!(scale_axis(f32::MAX, 1.0, u32::MAX) > 0);
    assert_eq!(scale_axis(f32::MIN, 1.0, u32::MAX), 0);
}

/// 远端光标形状 → egui 图标：**每个变体**都覆盖。
///
/// 关键语义（用户明确要求）：`Hidden`（远端隐藏光标）、`Unknown`（自定义光标）、
/// `UpArrow` 与 `None`（对端平台不支持）一律显示**默认箭头**——不要改成隐藏本机光标。
#[test]
fn cursor_icon_maps_every_shape() {
    use egui::CursorIcon as Icon;
    let cases = [
        (None, Icon::Default),
        (Some(CursorShape::Arrow), Icon::Default),
        (Some(CursorShape::IBeam), Icon::Text),
        (Some(CursorShape::Hand), Icon::PointingHand),
        (Some(CursorShape::Crosshair), Icon::Crosshair),
        (Some(CursorShape::Wait), Icon::Wait),
        (Some(CursorShape::AppStarting), Icon::Progress),
        (Some(CursorShape::Help), Icon::Help),
        (Some(CursorShape::SizeNS), Icon::ResizeVertical),
        (Some(CursorShape::SizeWE), Icon::ResizeHorizontal),
        (Some(CursorShape::SizeNWSE), Icon::ResizeNwSe),
        (Some(CursorShape::SizeNESW), Icon::ResizeNeSw),
        (Some(CursorShape::SizeAll), Icon::Move),
        (Some(CursorShape::No), Icon::NotAllowed),
        (Some(CursorShape::UpArrow), Icon::Default),
        (Some(CursorShape::Unknown), Icon::Default),
        (Some(CursorShape::Hidden), Icon::Default),
    ];
    for (shape, want) in cases {
        assert_eq!(cursor_icon(shape), want, "形状 {shape:?} 应映射为 {want:?}");
    }
}

/// 关窗后（`wakeup = false`）帧通道不得再对会话 viewport 请求重绘：对已销毁的 viewport
/// 调 `request_repaint_of` 会让 egui 每帧重建僵尸 `ViewportState`、抢 Context 写锁并
/// 唤醒事件循环（见 `GuiFrameSink::wakeup`）。
#[test]
fn sink_skips_viewport_wakeup_when_window_closed() {
    use std::sync::atomic::AtomicUsize;

    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let ctx = egui::Context::default();
    ctx.set_request_repaint_callback(move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
    });
    let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
    let wakeup = Arc::new(AtomicBool::new(false));
    let sink = GuiFrameSink {
        shared: Arc::clone(&shared),
        ctx: ctx.clone(),
        viewport: egui::ViewportId::ROOT,
        wakeup: Arc::clone(&wakeup),
    };
    sink.on_cursor(CursorShape::IBeam);
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        0,
        "窗口关闭时不应唤醒会话视口重绘"
    );
    wakeup.store(true, Ordering::Relaxed);
    sink.on_cursor(CursorShape::IBeam);
    assert!(
        wakes.load(Ordering::Relaxed) > 0,
        "窗口打开后应恢复唤醒会话视口"
    );
}

/// 引擎侧收到的光标形状必须写进共享槽（UI 每帧从那里读）。
#[test]
fn sink_records_cursor_shape() {
    let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
    let sink = GuiFrameSink {
        shared: Arc::clone(&shared),
        ctx: egui::Context::default(),
        viewport: egui::ViewportId::ROOT,
        wakeup: Arc::new(AtomicBool::new(true)),
    };
    assert_eq!(shared.lock().unwrap().cursor_shape, None);
    sink.on_cursor(CursorShape::IBeam);
    assert_eq!(
        shared.lock().unwrap().cursor_shape,
        Some(CursorShape::IBeam)
    );
    // 隐藏光标也是一条有效形状（映射成默认箭头发生在 UI 侧，不在接收侧）。
    sink.on_cursor(CursorShape::Hidden);
    assert_eq!(
        shared.lock().unwrap().cursor_shape,
        Some(CursorShape::Hidden)
    );
}

#[test]
fn valid_frame_dims_checks_length_and_nonzero_size() {
    let frame = DecodedFrame {
        display: 0,
        width: 2,
        height: 2,
        seq: 0,
        rgba: vec![0; 16],
        nv12: None,
        capture_ts_us: 0,
    };
    assert_eq!(valid_frame_dims(&frame), Some((2, 2)));
    // 像素数据长度与尺寸不符 → 拒。
    let short = DecodedFrame {
        rgba: vec![0; 15],
        ..frame.clone()
    };
    assert_eq!(valid_frame_dims(&short), None);
    let long = DecodedFrame {
        rgba: vec![0; 17],
        ..frame.clone()
    };
    assert_eq!(valid_frame_dims(&long), None);
    // 任一维为 0 → 拒。
    let zero_w = DecodedFrame {
        width: 0,
        height: 2,
        rgba: Vec::new(),
        ..frame.clone()
    };
    assert_eq!(valid_frame_dims(&zero_w), None);
    let zero_h = DecodedFrame {
        width: 2,
        height: 0,
        rgba: Vec::new(),
        ..frame.clone()
    };
    assert_eq!(valid_frame_dims(&zero_h), None);
    // 尺寸乘积溢出 usize → 拒（不 panic）。用 u32::MAX×u32::MAX×4 会溢出。
    let huge = DecodedFrame {
        width: u32::MAX,
        height: u32::MAX,
        rgba: Vec::new(),
        ..frame
    };
    assert_eq!(valid_frame_dims(&huge), None);
}

/// 回归锁：补丁路径必须**复用同一块共享缓冲**，不得再「`composite` 一份 + `latest` 一份」
/// 或 clone 整帧；渲染侧拿到的应是脏矩形，而不是整帧。
#[test]
fn patch_path_reuses_the_shared_buffer_without_cloning() {
    let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
    let sink = GuiFrameSink {
        shared: Arc::clone(&shared),
        ctx: egui::Context::default(),
        viewport: egui::ViewportId::ROOT,
        wakeup: Arc::new(AtomicBool::new(true)),
    };
    sink.on_frame(DecodedFrame {
        display: 0,
        width: 8,
        height: 8,
        seq: 1,
        rgba: Vec::new(),
        nv12: Some(DecodedNv12 {
            y: vec![0x11; 64],
            uv: vec![0x22; 32],
        }),
        capture_ts_us: 0,
    });
    let first = shared
        .lock()
        .unwrap()
        .composite
        .clone()
        .expect("全帧应建立合成缓冲");
    assert!(matches!(
        first.take_upload(false),
        Some(UploadChunk::Full { .. })
    ));
    // 全帧不再留一份在 `latest` 里（RGBA 路径专用）。
    assert!(shared.lock().unwrap().latest.is_none());

    sink.on_patch(DecodedPatch {
        display: 0,
        width: 8,
        height: 8,
        rects: vec![ScreenPatch {
            x: 2,
            y: 2,
            width: 4,
            height: 2,
            nv12: vec![0x33; 12],
        }],
        capture_ts_us: 0,
    });
    let second = shared
        .lock()
        .unwrap()
        .composite
        .clone()
        .expect("补丁不应清空缓冲");
    assert!(
        Arc::ptr_eq(&first, &second),
        "补丁路径必须复用同一块缓冲（不得 clone 整帧/换实例）"
    );
    assert_eq!(shared.lock().unwrap().patch_count, 1);
    match second.take_upload(false) {
        Some(UploadChunk::Rects(rects)) => {
            assert_eq!(rects.len(), 1);
            assert_eq!(
                rects[0].rect,
                nv12_renderer::DirtyRect {
                    x: 2,
                    y: 2,
                    width: 4,
                    height: 2
                }
            );
            assert_eq!(rects[0].y, vec![0x33; 8]);
            assert_eq!(rects[0].uv, vec![0x33; 4]);
        }
        _ => panic!("补丁应只登记脏矩形，不应整帧上传"),
    }
    // 数据确实原地写进共享缓冲。
    second.with_data(|data| {
        assert_eq!(data.y[2 * 8 + 2], 0x33);
        assert_eq!(data.y[0], 0x11, "矩形外不应被写");
    });
}

/// 没有基底 / 尺寸不符 / 矩形非法：整批丢弃，缓冲与计数都不动（等引擎回关键帧）。
#[test]
fn patch_is_dropped_without_a_matching_composite() {
    let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
    let sink = GuiFrameSink {
        shared: Arc::clone(&shared),
        ctx: egui::Context::default(),
        viewport: egui::ViewportId::ROOT,
        wakeup: Arc::new(AtomicBool::new(true)),
    };
    let valid = ScreenPatch {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        nv12: vec![0x44; 6],
    };
    // 1) 还没有全帧。
    sink.on_patch(DecodedPatch {
        display: 0,
        width: 8,
        height: 8,
        rects: vec![valid.clone()],
        capture_ts_us: 0,
    });
    assert_eq!(shared.lock().unwrap().patch_count, 0);

    // 2) 有基底但尺寸不符。
    sink.on_frame(DecodedFrame {
        display: 0,
        width: 8,
        height: 8,
        seq: 1,
        rgba: Vec::new(),
        nv12: Some(DecodedNv12 {
            y: vec![0x11; 64],
            uv: vec![0x22; 32],
        }),
        capture_ts_us: 0,
    });
    let composite = shared.lock().unwrap().composite.clone().unwrap();
    assert!(composite.take_upload(false).is_some());
    sink.on_patch(DecodedPatch {
        display: 0,
        width: 4,
        height: 4,
        rects: vec![valid.clone()],
        capture_ts_us: 0,
    });
    assert_eq!(shared.lock().unwrap().patch_count, 0);

    // 3) 尺寸对上但矩形越界：整批丢弃、缓冲不变、不登记脏区。
    sink.on_patch(DecodedPatch {
        display: 0,
        width: 8,
        height: 8,
        rects: vec![
            ScreenPatch {
                x: 0,
                ..valid.clone()
            },
            ScreenPatch { x: 8, ..valid },
        ],
        capture_ts_us: 0,
    });
    assert_eq!(shared.lock().unwrap().patch_count, 0);
    assert!(
        composite.take_upload(false).is_none(),
        "非法批次不应登记脏区"
    );
    composite.with_data(|data| assert_eq!(data.y, vec![0x11; 64]));
}

/// 采集时刻的哨兵语义：`0` 是对端未填（→ `None`），非零原样保留。
#[test]
fn capture_timestamp_treats_zero_as_unknown() {
    assert_eq!(capture_timestamp(0), None);
    assert_eq!(capture_timestamp(1), Some(1));
    assert_eq!(capture_timestamp(u64::MAX), Some(u64::MAX));
}

/// 成功上屏的全帧必须把被控端采集时刻记进共享槽（角标据此算「采集 → 上屏」）。
#[test]
fn sink_records_capture_timestamp_of_applied_frames() {
    let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
    let sink = GuiFrameSink {
        shared: Arc::clone(&shared),
        ctx: egui::Context::default(),
        viewport: egui::ViewportId::ROOT,
        wakeup: Arc::new(AtomicBool::new(true)),
    };
    assert_eq!(shared.lock().unwrap().last_capture_ts_us, None);
    sink.on_frame(DecodedFrame {
        display: 0,
        width: 4,
        height: 4,
        seq: 1,
        rgba: vec![0; 64],
        nv12: None,
        capture_ts_us: 1234,
    });
    assert_eq!(shared.lock().unwrap().last_capture_ts_us, Some(1234));
    // 对端未填（旧协议/降级）→ 回到未知，不把 0 当成一个真实时刻。
    sink.on_frame(DecodedFrame {
        display: 0,
        width: 4,
        height: 4,
        seq: 2,
        rgba: vec![0; 64],
        nv12: None,
        capture_ts_us: 0,
    });
    assert_eq!(shared.lock().unwrap().last_capture_ts_us, None);
}

#[test]
fn valid_frame_dims_accepts_packed_nv12() {
    let nv12_frame = |y: Vec<u8>, uv: Vec<u8>| DecodedFrame {
        display: 0,
        width: 4,
        height: 4,
        seq: 0,
        rgba: Vec::new(),
        nv12: Some(DecodedNv12 { y, uv }),
        capture_ts_us: 0,
    };
    // 4×4 → Y 16 字节、UV 8 字节。
    assert_eq!(
        valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 8])),
        Some((4, 4))
    );
    // 任一平面长度不符 → 拒。
    assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 15], vec![0; 8])), None);
    assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 7])), None);
    assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 9])), None);
    // 0 尺寸即便长度看起来自洽也拒（0 长度会匹配 0*0）。
    let zero = DecodedFrame {
        width: 0,
        height: 0,
        ..nv12_frame(Vec::new(), Vec::new())
    };
    assert_eq!(valid_frame_dims(&zero), None);
}

// ── RemoteView：会话复位时的剪贴板读取槽清理 ─────────────────────

/// 会话复位必须清空本机剪贴板读取槽，并作废上一会话在途读取的结果（防跨会话残留）。
#[test]
fn reset_session_clears_clipboard_read_slot_and_invalidates_in_flight() {
    let mut view = RemoteView::new();
    // 上一会话遗留的读取结果：复位后应被清空。
    let stale_gen = view.clipboard_read_gen;
    if let Ok(mut guard) = view.clipboard_read.lock() {
        *guard = Some((stale_gen, Ok("上一会话".to_owned())));
    }
    // 上一会话的光标形状同样不能带进下一场（否则新会话首条 CursorShape 到达前会显示旧图标）。
    if let Ok(mut guard) = view.shared.lock() {
        guard.cursor_shape = Some(CursorShape::IBeam);
    }
    assert_eq!(view.cursor_shape(), Some(CursorShape::IBeam));
    view.reset_session();
    assert_eq!(view.take_clipboard_read(), None);
    assert_eq!(view.cursor_shape(), None);

    // 在途线程在复位之后才写回旧一代的结果：必须被丢弃，不能流入下一次取回。
    if let Ok(mut guard) = view.clipboard_read.lock() {
        *guard = Some((stale_gen, Ok("迟到的上一会话".to_owned())));
    }
    assert_eq!(view.take_clipboard_read(), None);

    // 当前一代的结果正常返回。
    let fresh_gen = view.clipboard_read_gen;
    if let Ok(mut guard) = view.clipboard_read.lock() {
        *guard = Some((fresh_gen, Ok("当前会话".to_owned())));
    }
    assert_eq!(view.take_clipboard_read(), Some(Ok("当前会话".to_owned())));
    // 取走即清，第二次取回为空。
    assert_eq!(view.take_clipboard_read(), None);
}

/// Windows：会话复位必须复位剪贴板序列号门控，保证新会话第一次轮询真正读一次本机
/// 剪贴板（即使系统剪贴板内容与上一会话结束时相同）。
#[cfg(target_os = "windows")]
#[test]
fn reset_session_resets_clipboard_sequence_gate() {
    let mut view = RemoteView::new();
    assert!(view.clipboard_seq_gate.observe(42));
    assert!(!view.clipboard_seq_gate.observe(42));
    view.reset_session();
    assert!(view.clipboard_seq_gate.observe(42));
}

/// 会话复位必须清掉共享槽里的上一场画面（RGBA `latest` 与 NV12 `composite`）：
/// 残留会让重连后的新会话首帧到达前显示上次最后一帧；若新会话视频未就绪，画面会
/// 一直冻结在旧帧而输入通道仍工作。
#[test]
fn reset_session_clears_stale_frames() {
    let mut view = RemoteView::new();
    if let Ok(mut guard) = view.shared.lock() {
        guard.latest = Some(DecodedFrame {
            display: 0,
            width: 2,
            height: 2,
            seq: 7,
            rgba: vec![9; 16],
            nv12: None,
            capture_ts_us: 123,
        });
        guard.composite = CompositeFrame::new(
            2,
            2,
            DecodedNv12 {
                y: vec![1; 4],
                uv: vec![2; 2],
            },
        )
        .map(Arc::new);
        guard.displays.push(DisplayInfo {
            id: 0,
            width: 2,
            height: 2,
            name: "old".into(),
            primary: true,
        });
        guard.closed = Some("上一场结束".into());
        guard.clipboard_in = Some("old".into());
        guard.patch_count = 3;
    }
    view.reset_session();
    let guard = view.shared.lock().expect("锁");
    assert!(guard.latest.is_none(), "旧 RGBA 帧不得残留");
    assert!(guard.composite.is_none(), "旧 NV12 合成帧不得残留");
    assert!(guard.displays.is_empty(), "旧显示器列表不得残留");
    assert!(guard.closed.is_none(), "旧关闭原因不得污染新会话");
    assert!(guard.clipboard_in.is_none());
    assert_eq!(guard.patch_count, 0);
    assert!(guard.last_capture_ts_us.is_none());
    assert!(guard.cursor_shape.is_none());
}

/// 断线自动重连的判据：开关 + 非主动结束 + **结束的是本端当控制器的那场**。
///
/// 最后一条是真实场景里最容易漏的：`reconnect.target` 是用户上次手动连接时记下的、跨会话
/// 留存，而本端也可能被别人控制。若不比对 `session_id`，被控会话断线会让本端去拨上一次的
/// 对端，对端那边弹出没人请求过的接入确认弹窗。
#[test]
fn auto_reconnect_requires_the_ended_session_to_be_our_own_controller_session() {
    let mut view = RemoteView::new();
    view.last_session_id = Some("sess-ctl".to_owned());

    assert!(
        view.should_auto_reconnect("sess-ctl", false, true),
        "本端控制器会话断线 → 重连"
    );
    assert!(
        !view.should_auto_reconnect("sess-other", false, true),
        "结束的是别的会话（本端被控）→ 不该由本端拨号"
    );
    assert!(
        !view.should_auto_reconnect("sess-ctl", true, true),
        "主动结束 → 不重连"
    );
    assert!(
        !view.should_auto_reconnect("sess-ctl", false, false),
        "开关关闭 → 不重连"
    );

    // 从未跟踪过控制器会话（本端只被控过）：任何结束事件都不触发。
    view.last_session_id = None;
    assert!(!view.should_auto_reconnect("sess-ctl", false, true));
}

/// 工具条收起/展开的一对动作必须同时改「显式选择」与「自动隐藏结果」。
///
/// 回归锁：收起态由 `toolbar_collapsed` 决定，但渲染分支读的是 `toolbar_visible`——只改前者
/// 会让下一帧照样画出整条工具条；反过来展开时不重置计时，工具条会立刻被自动隐藏吞掉。
#[test]
fn collapsing_and_expanding_toolbar_toggle_both_flags() {
    let mut view = RemoteView::new();
    view.toolbar_visible = true;
    view.collapse_toolbar();
    assert!(view.toolbar_collapsed);
    assert!(!view.toolbar_visible, "收起后不应再画展开态工具条");

    // 假装用户已经静止很久；展开必须把这个计时拉回现在。
    view.last_pointer_move = Instant::now()
        .checked_sub(Duration::from_secs(600))
        .expect("测试时钟应能回退十分钟");
    view.expand_toolbar();
    assert!(!view.toolbar_collapsed);
    assert!(view.toolbar_visible, "展开后必须立刻可见");
    assert!(
        view.last_pointer_move.elapsed() < Duration::from_secs(1),
        "展开应重置自动隐藏计时，否则开启自动隐藏时它会瞬间消失"
    );
}

/// 本机文件浏览器排序：目录在前、同类按名称不区分大小写（稳定）。
#[test]
fn local_entries_sort_dirs_first_then_case_insensitive_name() {
    let entry = |name: &str, is_dir: bool| LocalEntry {
        name: name.to_owned(),
        path: PathBuf::from(name),
        is_dir,
        size: 0,
    };
    let mut entries = vec![
        entry("zeta.txt", false),
        entry("Beta", true),
        entry("alpha.txt", false),
        entry("alpha", true),
        entry("Gamma.txt", false),
    ];
    sort_local_entries(&mut entries);
    let order: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        order,
        vec!["alpha", "Beta", "alpha.txt", "Gamma.txt", "zeta.txt"],
        "目录必须排在文件前，同类按名称不区分大小写"
    );
}

/// 传输速度估算：首次只记基线；满 0.5 秒才重算；不足间隔沿用上次；完成后可清理。
#[test]
fn transfer_rate_samples_after_interval_and_cleans_up() {
    let mut inputs = SessionInputs::default();
    let t0 = Instant::now();
    assert_eq!(
        inputs.update_transfer_rate(7, 0, t0),
        None,
        "首次只登记基线"
    );
    // 未满 0.5 秒：不更新速率（仍为 None），也不改写基线。
    assert_eq!(
        inputs.update_transfer_rate(7, 100, t0 + Duration::from_millis(200)),
        None
    );
    // 满 1 秒、已传 1000 字节：速率 = 1000 B/s。
    let rate = inputs.update_transfer_rate(7, 1000, t0 + Duration::from_secs(1));
    assert_eq!(rate, Some(1000.0));
    // 紧接着的调用（不足间隔）沿用上次速率，不因 1 帧的抖动重算。
    let held = inputs.update_transfer_rate(7, 1000, t0 + Duration::from_millis(1100));
    assert_eq!(held, Some(1000.0));
    // 清理不在途的传输采样。
    inputs.retain_transfer_samples(&[]);
    assert!(inputs.transfer_samples.is_empty());
}
