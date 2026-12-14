//! 在模型生成边界收集实耗，轮次身份和投递方式由调用方管理。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use super::TokenUsage;
use crate::error::ModelError;
use crate::message::{Message, StreamDelta};
use crate::model::budget::RequestBudget;
use crate::model::{GenerateRequest, Model, ModelLimits};

/// 一次生成或媒体调用的实报。轮次由接收方所在的运行通道标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    /// 同一轮所有计量来源共用的序号，从 1 开始。
    pub seq: u64,
    /// 实际调用的模型标识。
    pub model: String,
    /// 提供商报告的用量，不含预算估算。
    pub usage: TokenUsage,
}

/// 一轮运行的计量器。克隆共享序号和回调，下一轮须重新创建。
#[derive(Clone)]
pub struct RunMeter {
    last_seq: Arc<AtomicU64>,
    report: Arc<dyn Fn(UsageRecord) + Send + Sync>,
}

impl RunMeter {
    /// 回调可能并发、乱序执行，也可能在取消生成时执行。
    /// 宜只投递记录，接收端关闭时不要阻塞或恐慌。
    pub fn new(report: impl Fn(UsageRecord) + Send + Sync + 'static) -> Self {
        Self {
            last_seq: Arc::new(AtomicU64::new(0)),
            report: Arc::new(report),
        }
    }

    /// 包装本轮的主模型、审核模型或摘要模型。每个模型只包装一次。
    ///
    /// 一次生成至多报告一笔，以最终消息的实报为准。若生成中断或最终消息
    /// 未带用量，保留最后一个有用量的增量；全程缺报则不分配序号。
    #[must_use]
    pub fn wrap(&self, model: Box<dyn Model>) -> Box<dyn Model> {
        let reported = model.model_id().to_owned();
        self.wrap_as(model, reported)
    }

    /// 以指定的模型标识上报实耗；用于会话选择的模型名与注入实现不同名的情况。
    #[must_use]
    pub fn wrap_as(&self, model: Box<dyn Model>, reported: impl Into<String>) -> Box<dyn Model> {
        Box::new(MeteredModel {
            inner: model,
            meter: self.clone(),
            reported: reported.into(),
        })
    }

    /// 登记一次实报，供不经过 [`Model`] 的媒体工具使用。
    /// 序号耗尽后不再发新记录，避免回绕重用旧序号。
    pub fn record(&self, model: &str, usage: TokenUsage) {
        // 原子操作只负责分配唯一序号，数据由回调自行交付。
        let Ok(previous) =
            self.last_seq.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        else {
            return;
        };
        (self.report)(UsageRecord {
            seq: previous + 1,
            model: model.to_owned(),
            usage,
        });
    }
}

struct MeteredModel {
    inner: Box<dyn Model>,
    meter: RunMeter,
    /// 对外与实耗记录使用的模型标识。
    reported: String,
}

// 用量帧是累计快照而非差值。生成 future 被取消或审核超时时，返回路径不会执行，
// 因此把唯一的上报点放在本次调用的守卫中。
struct Generation<'a> {
    meter: &'a RunMeter,
    model: &'a str,
    usage: Option<TokenUsage>,
}

impl Drop for Generation<'_> {
    fn drop(&mut self) {
        if let Some(usage) = self.usage {
            self.meter.record(self.model, usage);
        }
    }
}

#[async_trait]
impl Model for MeteredModel {
    fn model_id(&self) -> &str {
        &self.reported
    }

    fn limits(&self) -> ModelLimits {
        self.inner.as_ref().limits()
    }

    fn budget(&self, request: &GenerateRequest) -> Result<RequestBudget, ModelError> {
        self.inner.as_ref().budget(request)
    }

    async fn generate(
        &self,
        request: GenerateRequest,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<Message, ModelError> {
        let mut generation = Generation {
            meter: &self.meter,
            model: self.model_id(),
            usage: None,
        };
        let mut forward = |delta: StreamDelta| {
            generation.usage = delta.usage.or(generation.usage);
            on_delta(delta);
        };
        let reply = self.inner.as_ref().generate(request, &mut forward).await;
        if let Ok(message) = &reply {
            generation.usage = message.usage.or(generation.usage);
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::sync::mpsc::{Receiver, channel};
    use std::task::{Context, Waker};

    use super::*;
    use crate::model::ToolChoice;

    fn capture() -> (RunMeter, Receiver<UsageRecord>) {
        let (sender, receiver) = channel();
        let meter = RunMeter::new(move |record| {
            let _ = sender.send(record);
        });
        (meter, receiver)
    }

    fn request() -> GenerateRequest {
        // 重放的上下文即使带有旧用量，也不属于本次生成。
        GenerateRequest::new(vec![Message::assistant("history").with_usage(TokenUsage::new(90, 9))])
            .tool_choice(ToolChoice::None)
            .stop_sequences(vec!["stop".to_owned()])
    }

    struct Script {
        id: &'static str,
        frames: Vec<StreamDelta>,
        // 不给出终态，模拟生成过程中被取消。
        reply: Option<Result<Message, ModelError>>,
    }

    #[async_trait]
    impl Model for Script {
        fn model_id(&self) -> &str {
            self.id
        }

        fn limits(&self) -> ModelLimits {
            ModelLimits {
                context_window: NonZeroU32::new(4096),
                max_output_tokens: NonZeroU32::new(128),
            }
        }

        fn budget(&self, input: &GenerateRequest) -> Result<RequestBudget, ModelError> {
            if input.messages.is_empty() {
                return Err(ModelError::Encode {
                    reason: "empty request".to_owned(),
                });
            }
            assert_eq!(input, &request());
            Ok(RequestBudget {
                input_tokens: 321,
                ..Default::default()
            })
        }

        async fn generate(
            &self,
            input: GenerateRequest,
            on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<Message, ModelError> {
            assert_eq!(input, request());
            for frame in &self.frames {
                on_delta(frame.clone());
            }
            match &self.reply {
                Some(reply) => reply.clone(),
                None => std::future::pending().await,
            }
        }
    }

    fn frames() -> Vec<StreamDelta> {
        vec![
            StreamDelta {
                usage: Some(TokenUsage::new(10, 1)),
                ..Default::default()
            },
            StreamDelta {
                content: Some("answer".to_owned()),
                usage: Some(TokenUsage::new(10, 4)),
                ..Default::default()
            },
            StreamDelta::default(),
        ]
    }

    #[tokio::test]
    async fn forwards_the_contract_and_reports_the_final_message_once() {
        let (meter, records) = capture();
        let usage = TokenUsage::new(10, 5);
        let reply = Message::assistant("answer").with_usage(usage);
        let script = Script {
            id: "main",
            frames: frames(),
            reply: Some(Ok(reply.clone())),
        };
        let limits = script.limits();
        let model = meter.wrap(Box::new(script));
        assert_eq!(model.model_id(), "main");
        assert_eq!(model.limits(), limits);
        assert_eq!(model.budget(&request()).expect("预算").input_tokens, 321);
        assert_eq!(
            model.budget(&GenerateRequest::new(vec![])),
            Err(ModelError::Encode {
                reason: "empty request".to_owned(),
            })
        );
        assert!(records.try_recv().is_err());

        let mut received = Vec::new();
        let result = model.generate(request(), &mut |delta| received.push(delta)).await;
        assert_eq!(result, Ok(reply));
        assert_eq!(received, frames());
        assert_eq!(
            records.try_recv().expect("生成结束即上报"),
            UsageRecord {
                seq: 1,
                model: "main".to_owned(),
                usage,
            }
        );
        assert!(records.try_recv().is_err());
    }

    #[tokio::test]
    async fn models_and_media_share_one_sequence_without_charging_missing_usage() {
        let (meter, records) = capture();
        let review = TokenUsage::new(7, 2);
        for (id, deltas, reply) in [
            ("main", vec![], Message::assistant("no usage")),
            ("review", vec![], Message::assistant("deny").with_usage(review)),
            ("summary", frames(), Message::assistant("summary")),
        ] {
            let model = meter.wrap(Box::new(Script {
                id,
                frames: deltas,
                reply: Some(Ok(reply)),
            }));
            model.generate(request(), &mut |_| {}).await.expect("脚本回复");
        }
        let media = TokenUsage::new(0, 8);
        meter.clone().record("image", media);
        let received: Vec<_> = records.try_iter().map(|r| (r.seq, r.model, r.usage)).collect();
        assert_eq!(
            received,
            vec![
                (1, "review".to_owned(), review),
                (2, "summary".to_owned(), TokenUsage::new(10, 4)),
                (3, "image".to_owned(), media),
            ]
        );
    }

    #[tokio::test]
    async fn error_or_cancellation_keeps_only_the_last_reported_frame() {
        let (meter, records) = capture();
        let error = ModelError::Encode {
            reason: "failed".to_owned(),
        };
        for deltas in [vec![], frames()] {
            let failed = meter.wrap(Box::new(Script {
                id: "main",
                frames: deltas.clone(),
                reply: Some(Err(error.clone())),
            }));
            assert_eq!(failed.generate(request(), &mut |_| {}).await, Err(error.clone()));

            let pending = meter.wrap(Box::new(Script {
                id: "review",
                frames: deltas,
                reply: None,
            }));
            let mut sink = |_: StreamDelta| {};
            let mut future = pending.generate(request(), &mut sink);
            assert!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            drop(future);
        }
        let received: Vec<_> = records.try_iter().map(|r| (r.model, r.usage)).collect();
        assert_eq!(
            received,
            vec![
                ("main".to_owned(), TokenUsage::new(10, 4)),
                ("review".to_owned(), TokenUsage::new(10, 4)),
            ]
        );
    }

    #[test]
    fn concurrent_reports_get_distinct_sequences_and_never_wrap() {
        let (meter, records) = capture();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let meter = meter.clone();
                scope.spawn(move || {
                    for _ in 0..16 {
                        meter.record("same", TokenUsage::new(1, 0));
                    }
                });
            }
        });
        let mut seqs: Vec<_> = records.try_iter().map(|r| r.seq).collect();
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=64).collect::<Vec<_>>());

        meter.last_seq.store(u64::MAX - 1, Ordering::Relaxed);
        meter.record("last", TokenUsage::new(1, 0));
        meter.record("exhausted", TokenUsage::new(1, 0));
        assert_eq!(records.try_recv().expect("最后一个序号").seq, u64::MAX);
        assert!(records.try_recv().is_err());
    }
}
