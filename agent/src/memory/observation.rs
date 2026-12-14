//! 请求专用的工具观测投影：限制文本长度与媒体数量，不改写原始结果。
//!
//! 完整观测仍由 [`super::Memory::history`] 与审核上下文使用；这里只处理本次请求的
//! 发送稿，保证分组选择之后的预算估算与真正发送的内容一致。
//!
//! 投影约定：
//! - 纯函数且确定性：同一输入反复投影得到相同内容，输入不被修改。
//! - 文本按字符边界截断，保留首尾并标明省略量；结构化结果超限时换成合法 `JSON`。
//! - 媒体整块保留或整块替换，绝不切割 `Base64` 或 URL。
//! - 空结果给出一行占位说明，避免提供方收到空内容。
//! - 拒绝与取消沿用 `render_failure` 的终态语义，不附重试提示。

use serde_json::Value;

use crate::error::ToolError;
use crate::message::ContentBlock;
use crate::tool::ToolOutput;

use super::{ToolOutcome, render_failure};

/// 单个文本块保留的最大字符数。
const MAX_TEXT_CHARS: usize = 12_000;
/// 单条结果保留的文本字符总数（多个文本块共享）。
const MAX_TOTAL_TEXT_CHARS: usize = 24_000;
/// 单条结果保留的媒体块上限。
const MAX_MEDIA_BLOCKS: usize = 4;
/// 单条结果保留的媒体数据总字节上限。
const MAX_MEDIA_BYTES: usize = 8 * 1024 * 1024;
/// 空结果的占位文本。
const EMPTY_RESULT: &str = "[empty result]";
/// 文本总量耗尽时的占位文本。
const TEXT_EXHAUSTED: &str =
    "[additional text omitted from this request: the per-result text budget is exhausted]";

/// 投影一条工具观测；短结果原样返回，超限结果保留首尾并标明省略量。
pub(super) fn project(outcome: &ToolOutcome) -> Vec<ContentBlock> {
    match &outcome.result {
        Ok(output) => project_output(output),
        Err(error) => vec![ContentBlock::text(project_failure(error))],
    }
}

fn project_output(output: &ToolOutput) -> Vec<ContentBlock> {
    match output {
        ToolOutput::Json(value) => vec![ContentBlock::text(non_empty(project_value(value)))],
        ToolOutput::Blocks(blocks) => {
            let projected = project_blocks(blocks);
            if projected.is_empty() {
                vec![ContentBlock::text(EMPTY_RESULT)]
            } else {
                projected
            }
        }
    }
}

/// 投影内容块：文本按字符与总量限量，媒体按数量与体积整块保留或汇总替换。
///
/// 媒体预算单调耗尽，因此第一块被省略之后不会再接受后续媒体；被省略的块汇总成
/// 一个占位文本块，插在第一处省略的位置，保留其余文本与媒体的相对顺序。
fn project_blocks(blocks: &[ContentBlock]) -> Vec<ContentBlock> {
    let mut projected = Vec::with_capacity(blocks.len());
    let mut text_budget = MAX_TOTAL_TEXT_CHARS;
    let mut text_exhausted = false;
    let mut media = MediaBudget::default();
    let mut media_slot: Option<usize> = None;
    let mut media_omitted = 0_usize;

    for block in blocks {
        match block {
            ContentBlock::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                if text_budget == 0 {
                    if !text_exhausted {
                        text_exhausted = true;
                        projected.push(ContentBlock::text(TEXT_EXHAUSTED));
                    }
                    continue;
                }
                let limit = MAX_TEXT_CHARS.min(text_budget);
                let bounded = bound_text(text, limit);
                text_budget = text_budget.saturating_sub(bounded.chars().count());
                projected.push(ContentBlock::text(bounded));
            }
            ContentBlock::Image(source) => match media.accept(media_len(source)) {
                MediaDecision::Accept => projected.push(block.clone()),
                MediaDecision::Empty => projected.push(ContentBlock::text(empty_media("image"))),
                MediaDecision::Omit => {
                    media_omitted += 1;
                    if media_slot.is_none() {
                        media_slot = Some(projected.len());
                        projected.push(ContentBlock::text(String::new()));
                    }
                }
            },
            ContentBlock::Audio(source) => match media.accept(source.data.len()) {
                MediaDecision::Accept => projected.push(block.clone()),
                MediaDecision::Empty => projected.push(ContentBlock::text(empty_media("audio"))),
                MediaDecision::Omit => {
                    media_omitted += 1;
                    if media_slot.is_none() {
                        media_slot = Some(projected.len());
                        projected.push(ContentBlock::text(String::new()));
                    }
                }
            },
        }
    }

    if let Some(index) = media_slot {
        projected[index] = ContentBlock::text(media_omitted_message(media_omitted));
    }
    projected
}

/// 媒体预算：数量与字节双重上限。
#[derive(Default)]
struct MediaBudget {
    blocks: usize,
    bytes: usize,
}

/// 单块媒体的处理结论。
enum MediaDecision {
    /// 整块保留。
    Accept,
    /// 空载荷，替换为说明。
    Empty,
    /// 超出预算，汇总省略。
    Omit,
}

impl MediaBudget {
    fn accept(&mut self, bytes: usize) -> MediaDecision {
        if bytes == 0 {
            return MediaDecision::Empty;
        }
        let within_count = self.blocks < MAX_MEDIA_BLOCKS;
        let within_bytes = self.bytes.saturating_add(bytes) <= MAX_MEDIA_BYTES;
        if within_count && within_bytes {
            self.blocks += 1;
            self.bytes = self.bytes.saturating_add(bytes);
            MediaDecision::Accept
        } else {
            MediaDecision::Omit
        }
    }
}

/// 图像载荷长度：内联数据按编码后字节数，地址按 URL 字节数（地址同样进入请求体）。
fn media_len(source: &crate::message::ImageSource) -> usize {
    match source {
        crate::message::ImageSource::Base64 {
            data,
            ..
        } => data.len(),
        crate::message::ImageSource::Url(url) => url.len(),
    }
}

fn empty_media(kind: &str) -> String {
    format!("[{kind} omitted from this request: the tool returned no data]")
}

fn media_omitted_message(count: usize) -> String {
    format!(
        "[{count} media block(s) omitted from this request: the per-result budget allows at most \
         {MAX_MEDIA_BLOCKS} blocks and {MAX_MEDIA_BYTES} bytes]"
    )
}

fn non_empty(text: String) -> String {
    if text.is_empty() {
        EMPTY_RESULT.to_owned()
    } else {
        text
    }
}

/// 结构化结果转成文本；超限时换成一个仍然合法的 `JSON` 对象。
///
/// 字符串值本身就是观测文本，直接按字符限量；其余值使用序列化后的 **JSON** 文本，
/// 超限时携带可解析的省略说明与预览。
fn project_value(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text;
    }

    match value {
        Value::String(_) => bound_text(&text, MAX_TEXT_CHARS),
        _ => {
            let preview = bound_text(&text, MAX_TEXT_CHARS);
            let omitted = text.chars().count().saturating_sub(preview.chars().count());
            serde_json::json!({
                "truncated": true,
                "omitted_chars": omitted,
                "preview": preview,
            })
            .to_string()
        }
    }
}

fn project_failure(error: &ToolError) -> String {
    bound_text(&render_failure(error), MAX_TEXT_CHARS)
}

/// 保留首尾并在中间标明省略字符数；仅按字符边界截断，结果不超过 `max_chars`。
fn bound_text(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    head_tail(text, total, max_chars)
}

/// 首尾截断的定点计算：省略标记的位数会随保留长度变化，迭代到长度稳定为止。
fn head_tail(text: &str, total: usize, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut marker = omission_marker(total - max_chars);
    for _ in 0..4 {
        let available = max_chars.saturating_sub(marker.chars().count());
        if available == 0 {
            return text.chars().take(max_chars).collect();
        }
        let next = omission_marker(total - available);
        if next.chars().count() == marker.chars().count() {
            return splice(text, total, available, &next);
        }
        marker = next;
    }

    let available = max_chars.saturating_sub(marker.chars().count());
    if available == 0 {
        return text.chars().take(max_chars).collect();
    }
    splice(text, total, available, &marker)
}

fn splice(text: &str, total: usize, available: usize, marker: &str) -> String {
    let head_chars = available / 2;
    let tail_chars = available - head_chars;
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text.chars().skip(total - tail_chars).collect();
    format!("{head}{marker}{tail}")
}

fn omission_marker(omitted: usize) -> String {
    format!("\n… [{omitted} characters omitted] …\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::message::ToolCall;

    fn outcome(result: Result<ToolOutput, ToolError>) -> ToolOutcome {
        ToolOutcome {
            call: ToolCall {
                id: "call_1".into(),
                name: "tool".into(),
                arguments: json!({}),
            },
            result,
        }
    }

    fn project_blocks_of(blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
        project(&outcome(Ok(ToolOutput::Blocks(blocks))))
    }

    fn text_of(block: &ContentBlock) -> &str {
        let ContentBlock::Text(text) = block else {
            panic!("expected text block");
        };
        text
    }

    #[test]
    fn short_results_pass_through_unchanged() {
        let blocks = project_blocks_of(vec![
            ContentBlock::text("hello"),
            ContentBlock::image_url("https://example.com/a.png"),
        ]);
        assert_eq!(
            blocks,
            vec![ContentBlock::text("hello"), ContentBlock::image_url("https://example.com/a.png"),]
        );
    }

    #[test]
    fn projection_is_deterministic_and_pure() {
        let original = outcome(Ok(ToolOutput::Blocks(vec![
            ContentBlock::text("x".repeat(MAX_TEXT_CHARS + 50)),
            ContentBlock::image_url("https://example.com/a.png"),
        ])));
        let snapshot = original.clone();

        let first = project(&original);
        let second = project(&original);

        assert_eq!(first, second);
        assert_eq!(original, snapshot);
    }

    #[test]
    fn projected_blocks_are_stable_under_a_second_pass() {
        let once = project_blocks_of(vec![
            ContentBlock::text("x".repeat(MAX_TEXT_CHARS + 50)),
            ContentBlock::image_url("https://example.com/a.png"),
            ContentBlock::text("tail"),
        ]);
        assert_eq!(project_blocks_of(once.clone()), once);
    }

    #[test]
    fn long_text_keeps_head_and_tail_within_the_character_budget() {
        let text = format!("{}{}", "a".repeat(MAX_TEXT_CHARS), "z".repeat(100));
        let blocks = project(&outcome(Ok(ToolOutput::Json(json!(text)))));
        let projected = text_of(&blocks[0]);
        assert!(projected.starts_with("aaaa"));
        assert!(projected.ends_with(&"z".repeat(100)));
        assert!(projected.contains("characters omitted"));
        assert_eq!(projected.chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn truncation_never_splits_multibyte_characters() {
        for unit in ["中", "😀"] {
            let text = unit.repeat(MAX_TEXT_CHARS * 2);
            let first = project(&outcome(Ok(ToolOutput::Json(json!(text.clone())))));
            let second = project(&outcome(Ok(ToolOutput::Json(json!(text)))));
            assert_eq!(first, second);
            let projected = text_of(&first[0]);
            assert!(projected.starts_with(unit));
            assert!(projected.ends_with(unit));
            assert!(projected.contains("characters omitted"));
            assert_eq!(projected.chars().count(), MAX_TEXT_CHARS);
        }
    }

    #[test]
    fn oversized_structured_json_stays_valid_and_reports_the_omission() {
        let value = json!({ "body": "x".repeat(MAX_TEXT_CHARS + 5) });
        let serialized = value.to_string();
        let blocks = project(&outcome(Ok(ToolOutput::Json(value))));
        let projected = text_of(&blocks[0]);
        let value: serde_json::Value = serde_json::from_str(projected).expect("valid json");
        assert_eq!(value["truncated"], json!(true));
        assert!(value["omitted_chars"].as_u64().is_some_and(|count| count > 0));
        let preview = value["preview"].as_str().expect("preview");
        assert!(preview.contains("characters omitted"));
        assert_eq!(
            value["omitted_chars"].as_u64().unwrap() as usize,
            serialized.chars().count() - preview.chars().count()
        );
    }

    #[test]
    fn oversized_string_values_are_bounded_as_text() {
        let text = "x".repeat(MAX_TEXT_CHARS + 5);
        let blocks = project(&outcome(Ok(ToolOutput::Json(json!(text)))));
        let projected = text_of(&blocks[0]);
        assert_eq!(projected.chars().count(), MAX_TEXT_CHARS);
        assert!(projected.contains("characters omitted"));
        assert!(serde_json::from_str::<serde_json::Value>(projected).is_err());
    }

    #[test]
    fn accepted_media_blocks_are_never_rewritten() {
        let media = ContentBlock::image_base64("image/png", "QUJDRA==");
        let audio = ContentBlock::audio_base64("audio/wav", "AAAA");
        let blocks = project_blocks_of(vec![media.clone(), audio.clone()]);
        assert_eq!(blocks, vec![media, audio]);
    }

    #[test]
    fn oversized_base64_is_replaced_whole_instead_of_truncated() {
        let media = ContentBlock::image_base64("image/png", "A".repeat(MAX_MEDIA_BYTES + 1));
        let blocks = project_blocks_of(vec![media]);
        assert_eq!(blocks.len(), 1);
        let placeholder = text_of(&blocks[0]);
        assert!(placeholder.contains("omitted"));
        assert!(placeholder.contains(&MAX_MEDIA_BYTES.to_string()));
    }

    #[test]
    fn media_block_count_is_bounded() {
        let media = ContentBlock::image_url("https://example.com/a.png");
        let mut blocks = vec![media.clone(); MAX_MEDIA_BLOCKS + 1];
        blocks.push(ContentBlock::text("tail"));

        let projected = project_blocks_of(blocks);

        assert_eq!(projected.len(), MAX_MEDIA_BLOCKS + 2);
        assert!(projected[..MAX_MEDIA_BLOCKS].iter().all(|block| block == &media));
        let summary = text_of(&projected[MAX_MEDIA_BLOCKS]);
        assert!(summary.contains("1 media block(s) omitted"));
        assert_eq!(projected[MAX_MEDIA_BLOCKS + 1], ContentBlock::text("tail"));
    }

    #[test]
    fn media_bytes_are_bounded_across_blocks() {
        let half = MAX_MEDIA_BYTES / 2 + 1;
        let media = ContentBlock::image_base64("image/png", "A".repeat(half));
        let projected = project_blocks_of(vec![media.clone(), media.clone(), media.clone()]);

        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0], media);
        assert!(text_of(&projected[1]).contains("2 media block(s) omitted"));
    }

    #[test]
    fn urls_count_toward_both_media_limits() {
        let url = ContentBlock::image_url("https://example.com/a.png");
        let projected = project_blocks_of(vec![url.clone(); MAX_MEDIA_BLOCKS + 1]);
        assert!(projected[..MAX_MEDIA_BLOCKS].iter().all(|block| block == &url));
        assert!(text_of(&projected[MAX_MEDIA_BLOCKS]).contains("omitted"));

        let huge =
            ContentBlock::image_url(format!("https://example.com/{}", "a".repeat(MAX_MEDIA_BYTES)));
        let projected = project_blocks_of(vec![huge]);
        assert!(text_of(&projected[0]).contains("omitted"));
    }

    #[test]
    fn empty_blocks_get_a_clear_placeholder() {
        assert_eq!(project_blocks_of(Vec::new()), vec![ContentBlock::text(EMPTY_RESULT)]);
        assert_eq!(
            project_blocks_of(vec![ContentBlock::text("")]),
            vec![ContentBlock::text(EMPTY_RESULT)]
        );
        assert_eq!(
            project(&outcome(Ok(ToolOutput::Json(json!(""))))),
            vec![ContentBlock::text(EMPTY_RESULT)]
        );

        let empty_image = project_blocks_of(vec![ContentBlock::image_base64("image/png", "")]);
        assert!(text_of(&empty_image[0]).contains("image omitted"));
        let empty_url = project_blocks_of(vec![ContentBlock::image_url("")]);
        assert!(text_of(&empty_url[0]).contains("image omitted"));
    }

    #[test]
    fn duplicate_items_are_preserved_and_counted_separately() {
        let text = ContentBlock::text("same");
        let media = ContentBlock::image_url("https://example.com/a.png");
        let projected =
            project_blocks_of(vec![text.clone(), text.clone(), media.clone(), media.clone()]);

        assert_eq!(projected.len(), 4);
        assert_eq!(projected[0], text);
        assert_eq!(projected[1], text);
        assert_eq!(projected[2], media);
        assert_eq!(projected[3], media);
    }

    #[test]
    fn mixed_text_and_media_keep_their_order() {
        let blocks = vec![
            ContentBlock::text("a"),
            ContentBlock::image_url("https://example.com/a.png"),
            ContentBlock::text("b"),
            ContentBlock::audio_base64("audio/wav", "AAAA"),
            ContentBlock::text("c"),
        ];
        assert_eq!(project_blocks_of(blocks.clone()), blocks);
    }

    #[test]
    fn total_text_budget_is_shared_across_blocks() {
        let full = ContentBlock::text("x".repeat(MAX_TEXT_CHARS));
        let projected =
            project_blocks_of(vec![full.clone(), full.clone(), ContentBlock::text("late")]);

        assert_eq!(projected.len(), 3);
        assert_eq!(projected[0], full);
        assert_eq!(projected[1], full);
        assert!(text_of(&projected[2]).contains("text budget is exhausted"));
    }

    #[test]
    fn long_error_reasons_stay_bounded_and_keep_the_retry_hint() {
        let projected = project(&outcome(Err(ToolError::ExecutionFailed {
            name: "shell".into(),
            reason: "e".repeat(MAX_TEXT_CHARS * 2),
        })));
        let text = text_of(&projected[0]);
        assert_eq!(text.chars().count(), MAX_TEXT_CHARS);
        assert!(text.contains("characters omitted"));
        assert!(text.ends_with("try a completely different approach."));
    }

    #[test]
    fn denied_and_cancelled_errors_are_not_retried() {
        let denied = project(&outcome(Err(ToolError::Denied {
            name: "write_file".into(),
            reason: "r".repeat(MAX_TEXT_CHARS * 2),
        })));
        let denied = text_of(&denied[0]);
        assert_eq!(denied.chars().count(), MAX_TEXT_CHARS);
        assert!(!denied.contains("Now let's retry"));

        let cancelled = project(&outcome(Err(ToolError::Cancelled {
            name: "search".into(),
        })));
        let cancelled = text_of(&cancelled[0]);
        assert!(!cancelled.contains("Now let's retry"));

        let failed = project(&outcome(Err(ToolError::ExecutionFailed {
            name: "shell".into(),
            reason: "disk".into(),
        })));
        assert!(text_of(&failed[0]).contains("Now let's retry"));
    }
}
