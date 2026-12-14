//! 底栏上下文状态：只接收状态与动作回调，不读取会话或外壳。
//!
//! 首帧渲染时若反向读取 `Haloeth` 会触发嵌套更新断言，因此这里保持纯展示：
//! 容量与最近实耗未知时明确显示「未知」，不把缺失值当作 0。

use std::rc::Rc;

use agent::metrics::TokenUsage;
use gpui_kit::base::h_flex;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::*;

use crate::ui::{Tone, chip, tinted};

/// 摘要动作；具体行为由外壳决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextAction {
    /// 查看现有摘要。
    View,
    /// 压缩当前上下文。
    Compact,
    /// 重新生成摘要。
    Regenerate,
    /// 停止正在进行的压缩。
    Stop,
}

impl ContextAction {
    /// 菜单文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::View => "查看摘要",
            Self::Compact => "压缩上下文",
            Self::Regenerate => "重新生成摘要",
            Self::Stop => "停止",
        }
    }
}

/// 摘要按钮状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactStatus {
    /// 当前模型是否支持压缩。
    pub available: bool,
    /// 是否正在压缩。
    pub busy: bool,
    /// 按钮文案；空字符串回退为「摘要」。
    pub label: String,
    /// 是否已有可查看的摘要。
    pub has_summary: bool,
}

impl Default for CompactStatus {
    fn default() -> Self {
        Self {
            available: false,
            busy: false,
            label: "摘要".to_owned(),
            has_summary: false,
        }
    }
}

impl CompactStatus {
    /// 当前状态下可执行的动作；顺序即菜单顺序。
    pub fn actions(&self) -> Vec<ContextAction> {
        let mut actions = Vec::new();
        if self.has_summary {
            actions.push(ContextAction::View);
        }
        if self.busy {
            actions.push(ContextAction::Stop);
        } else if self.available {
            actions.push(if self.has_summary {
                ContextAction::Regenerate
            } else {
                ContextAction::Compact
            });
        }
        actions
    }

    /// 是否应显示摘要按钮。
    pub fn is_visible(&self) -> bool {
        self.available || self.busy || self.has_summary
    }
}

/// 底栏上下文状态：全部字段由外壳构造，组件不反查会话。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextStatus {
    /// 当前请求的输入估算；`None` 表示未知。
    pub estimated_input: Option<u32>,
    /// 模型上下文窗口；`None` 表示未知。
    pub context_window: Option<u32>,
    /// 最近一次请求的实耗；`None` 表示未知。
    pub latest: Option<TokenUsage>,
    /// 摘要按钮状态。
    pub compact: CompactStatus,
}

impl ContextStatus {
    /// 胶囊文案：未知明确写「未知」，已知的 0 才显示 0。
    pub fn summary(&self) -> String {
        let context = match (self.estimated_input, self.context_window) {
            (Some(input), Some(window)) => {
                format!("上下文 ~{} / {}", token_text(input), token_text(window))
            }
            (Some(input), None) => format!("上下文 ~{} / 窗口未知", token_text(input)),
            (None, Some(window)) => format!("上下文未知 / {}", token_text(window)),
            (None, None) => "上下文未知".to_owned(),
        };
        let latest = match self.latest {
            Some(usage) => format!("最近实耗 {}", token_text(usage.total())),
            None => "最近实耗未知".to_owned(),
        };
        format!("{context} · {latest}")
    }
}

/// 摘要动作回调；组件只调用它，不解释动作。
pub type ContextActionHandler = Rc<dyn Fn(ContextAction, &mut Window, &mut App)>;

/// 渲染底栏上下文胶囊与摘要按钮。
pub fn render_context_status(
    status: &ContextStatus,
    on_action: ContextActionHandler,
    cx: &App,
) -> AnyElement {
    let text = status.summary();
    let mut row = h_flex().items_center().gap_1();
    row = row.child(chip("context-status", text, Tone::Neutral, cx));
    if status.compact.is_visible() {
        row = row.child(compact_button(&status.compact, on_action, cx));
    }
    row.into_any_element()
}

fn compact_button(
    compact: &CompactStatus,
    on_action: ContextActionHandler,
    cx: &App,
) -> AnyElement {
    let label: SharedString = if compact.label.trim().is_empty() {
        "摘要".into()
    } else {
        compact.label.clone().into()
    };
    let button = Button::new("context-compact-action")
        .outline()
        .border_2()
        .xsmall()
        .label(label.clone())
        .accessibility_label(format!("摘要：{label}"));
    let button = if compact.busy {
        tinted(button, Tone::Warning, cx)
    } else if compact.available {
        tinted(button, Tone::Accent, cx)
    } else {
        button
    };
    let actions = compact.actions();
    button
        .dropdown_menu(move |menu, _, _| {
            let mut menu = menu;
            for action in actions.iter().copied() {
                let on_action = on_action.clone();
                menu = menu.item(
                    PopupMenuItem::new(action.label())
                        .on_click(move |_, window, cx| on_action(action, window, cx)),
                );
            }
            menu
        })
        .into_any_element()
}

/// Token 数的紧凑展示；未知由调用方在文案中表达。
fn token_text(value: u32) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    if value < 1_000_000 {
        scaled_text(value, 1_000, "k")
    } else {
        scaled_text(value, 1_000_000, "M")
    }
}

fn scaled_text(value: u32, divisor: u32, suffix: &str) -> String {
    if value.is_multiple_of(divisor) {
        format!("{}{suffix}", value / divisor)
    } else {
        format!("{:.1}{suffix}", f64::from(value) / f64::from(divisor))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CompactStatus, ContextAction, ContextActionHandler, ContextStatus, render_context_status,
    };
    use agent::metrics::TokenUsage;
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Context, IntoElement, Render, TestAppContext, Window, px, size,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Host {
        status: ContextStatus,
        actions: Rc<RefCell<Vec<ContextAction>>>,
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let actions = self.actions.clone();
            let handler: ContextActionHandler =
                Rc::new(move |action, _, _| actions.borrow_mut().push(action));
            render_context_status(&self.status, handler, cx)
        }
    }

    #[test]
    fn unknown_values_are_not_rendered_as_zero() {
        let status = ContextStatus::default();
        assert_eq!(status.summary(), "上下文未知 · 最近实耗未知");
        assert!(!status.summary().contains('0'));
    }

    #[test]
    fn known_values_show_estimate_window_and_latest_usage() {
        let status = ContextStatus {
            estimated_input: Some(1_200),
            context_window: Some(128_000),
            latest: Some(TokenUsage::new(900, 300)),
            compact: CompactStatus::default(),
        };
        assert_eq!(status.summary(), "上下文 ~1.2k / 128k · 最近实耗 1.2k");
    }

    #[test]
    fn compact_actions_follow_availability_and_busy_state() {
        let mut compact = CompactStatus::default();
        assert!(!compact.is_visible());
        assert!(compact.actions().is_empty());

        compact.available = true;
        assert_eq!(compact.actions(), vec![ContextAction::Compact]);

        compact.has_summary = true;
        assert_eq!(compact.actions(), vec![ContextAction::View, ContextAction::Regenerate]);

        compact.busy = true;
        assert_eq!(compact.actions(), vec![ContextAction::View, ContextAction::Stop]);
    }

    #[gpui_kit::test]
    fn chip_renders_unknown_without_zero(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(420.), px(80.)), |window, cx| {
            let host = cx.new(|_| Host {
                status: ContextStatus::default(),
                actions: Rc::new(RefCell::new(Vec::new())),
            });
            Root::new(host, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let chip = window.find("context-status");
            assert_eq!(chip.label(), Some("上下文未知 · 最近实耗未知"));
            assert!(!chip.label().unwrap_or_default().contains('0'));
            assert!(window.try_find("context-compact-action").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn known_status_renders_chip_and_action_button(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(520.), px(80.)), |window, cx| {
            let host = cx.new(|_| Host {
                status: ContextStatus {
                    estimated_input: Some(512),
                    context_window: Some(8_192),
                    latest: Some(TokenUsage::new(10, 5)),
                    compact: CompactStatus {
                        available: true,
                        ..CompactStatus::default()
                    },
                },
                actions: Rc::new(RefCell::new(Vec::new())),
            });
            Root::new(host, window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("context-status").label(),
                Some("上下文 ~512 / 8.2k · 最近实耗 15")
            );
            assert!(window.find("context-compact-action").visible());
        })
        .unwrap();
    }
}
