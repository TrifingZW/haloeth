//! 参考命令行客户端：连接远程服务并收发消息。
//!
//! 从偏好设置「远程」取得主机、端口、设备令牌和可选的证书指纹。
//! 建议通过环境变量 `HALOETH_REMOTE_TOKEN` 提供令牌，避免写入命令历史或进程参数。
//! 自签服务用 `cargo run --example remote-cli -- wss://<主机>:<端口>/v1 --fp <指纹>`；
//! 明文服务用 `ws://` 且仅限可信网络。地址本身不携带凭据。

use std::io::{BufRead, Write};

use remote::proto::dto::{
    ActivityStatusDto, AppStateDto, ApprovalDecisionDto, ChatRoleDto, CompactStateDto, ContextDto,
    RiskLevelDto, SessionStatusDto, TranscriptEntryDto,
};
use serde_json::json;

fn main() {
    let options = parse_args(std::env::args().skip(1), std::env::var("HALOETH_REMOTE_TOKEN").ok())
        .unwrap_or_else(|message| {
            eprintln!("{message}");
            eprintln!("用法：remote-cli <连接地址> [设备令牌] [--fp <证书指纹>]");
            std::process::exit(2);
        });

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("创建运行时失败：{error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = runtime.block_on(run(options)) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

struct Options {
    url: String,
    token: String,
    fingerprint: Option<String>,
}

/// 保留位置令牌以兼容原有脚本；参数错误不回显可能含有凭据的原文。
fn parse_args(
    mut args: impl Iterator<Item = String>,
    env_token: Option<String>,
) -> Result<Options, &'static str> {
    let url = args.next().ok_or("缺少连接地址")?;
    let mut token = None;
    let mut fingerprint = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fp" if fingerprint.is_none() => {
                fingerprint = Some(
                    args.next()
                        .filter(|value| !value.starts_with('-') && !value.trim().is_empty())
                        .ok_or("--fp 必须指定证书指纹")?,
                );
            }
            _ if !arg.starts_with('-') && token.is_none() && fingerprint.is_none() => {
                token = Some(arg)
            }
            _ => return Err("参数重复、顺序错误或无法识别"),
        }
    }
    let token = token
        .or(env_token)
        .filter(|value| !value.trim().is_empty())
        .ok_or("请通过 HALOETH_REMOTE_TOKEN 提供设备令牌")?;
    Ok(Options {
        url,
        token,
        fingerprint,
    })
}

/// 命令行主循环：标准输入与通知流并行处理。
async fn run(options: Options) -> Result<(), remote::client::ClientError> {
    let Options {
        url,
        token,
        fingerprint,
    } = options;
    let mut client = match fingerprint.as_deref() {
        Some(fingerprint) => {
            remote::client::Client::connect_pinned(&url, &token, fingerprint).await?
        }
        None => remote::client::Client::connect(&url, &token).await?,
    };
    drop(token);
    println!("已连接（服务端 {}）", client.welcome()["server"]["version"].as_str().unwrap_or("-"));
    println!("输入 /help 查看命令；其它输入作为消息发送。");

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let mut cursor = None;
    loop {
        let line = tokio::select! {
            notification = client.next_notification() => {
                match notification {
                    Ok(Some((seq, notification))) => {
                        if cursor.is_none_or(|seen| seq > seen) {
                            print_notification(&notification);
                            cursor = Some(seq);
                        }
                    }
                    Ok(None) => {
                        println!("连接已关闭");
                        break;
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        break;
                    }
                }
                continue;
            }
            line = receiver.recv() => line,
        };
        let Some(line) = line else {
            break;
        };
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        if let Some(id) = line.strip_prefix("/approve ") {
            resolve(&mut client, id.trim(), ApprovalDecisionDto::AllowOnce).await;
            continue;
        }
        if let Some(id) = line.strip_prefix("/deny ") {
            resolve(&mut client, id.trim(), ApprovalDecisionDto::Deny).await;
            continue;
        }
        match line.as_str() {
            "/quit" | "/exit" => break,
            "/help" => print_help(),
            "/cancel" => match client.request("run.cancel", json!({})).await {
                Ok(_) => println!("已请求取消"),
                Err(error) => println!("取消失败：{error}"),
            },
            "/state" => match client.request("state.get", json!({})).await {
                Ok(value) => match serde_json::from_value::<AppStateDto>(value["state"].clone()) {
                    Ok(state) => {
                        println!("{} · {}", state.title, status_label(state.status));
                        print_context(state.usage.context.as_ref());
                    }
                    Err(_) => println!("状态响应格式无效"),
                },
                Err(error) => println!("读取失败：{error}"),
            },
            _ => match client.request("message.send", json!({ "text": line })).await {
                Ok(_) => {}
                Err(error) if error.code == remote::ErrorCode::Busy => {
                    let text = error
                        .data
                        .as_ref()
                        .and_then(|data| data.get("text"))
                        .and_then(|text| text.as_str())
                        .unwrap_or_default();
                    println!("运行中，已拒绝：{text}");
                }
                Err(error) => println!("发送失败：{error}"),
            },
        }
    }
    Ok(())
}

/// 提交一次审批。
async fn resolve(client: &mut remote::client::Client, id: &str, decision: ApprovalDecisionDto) {
    if id.is_empty() {
        println!("用法：/approve <id> 或 /deny <id>");
        return;
    }
    match client.request("approval.resolve", json!({ "id": id, "decision": decision })).await {
        Ok(_) => println!("已提交审批：{id} → {}", decision_label(decision)),
        Err(error) => println!("审批失败：{error}"),
    }
}

/// 打印命令帮助。
fn print_help() {
    println!("命令：");
    println!("  /approve <id> /deny <id>  处理审批");
    println!("  /cancel                  停止当前运行");
    println!("  /state                   查看当前状态");
    println!("  /quit                    退出");
    println!("其它输入作为消息发送。");
}

/// 打印一条服务端通知。
fn print_notification(notification: &remote::Notification) {
    use remote::Notification;
    match notification {
        Notification::TranscriptReset(reset) => {
            println!("\n[会话] {} 条记录", reset.entries.len());
            for entry in &reset.entries {
                if let TranscriptEntryDto::Activity(card) = entry
                    && card.status == ActivityStatusDto::Pending
                {
                    println!("[审批] {}：/approve {} 或 /deny {}", card.title, card.id, card.id);
                }
            }
            print_context(reset.context.as_ref());
        }
        Notification::MessageAppended(appended) => {
            println!("\n{}：{}", role_label(appended.role), appended.text)
        }
        Notification::MessageDelta(delta) => {
            print!("{}", delta.text);
            let _ = std::io::stdout().flush();
        }
        Notification::MessageCompleted(completed) => match &completed.text {
            Some(text) => println!("\n助手：{text}"),
            None => println!(),
        },
        Notification::ReasoningDelta(delta) => {
            print!("（思考）{}", delta.text);
            let _ = std::io::stdout().flush();
        }
        Notification::ToolStarted(started) => {
            println!("\n[工具] {} 开始：{}", started.name, started.arguments)
        }
        Notification::ToolFinished(finished) => println!(
            "[工具] {} {} · {} ms · {}",
            finished.call_id,
            if finished.ok {
                "完成"
            } else {
                "失败"
            },
            finished.elapsed_ms,
            finished.preview
        ),
        Notification::ApprovalRequested(requested) => {
            let risk = match requested.risk {
                RiskLevelDto::Low => "低",
                RiskLevelDto::Medium => "中",
                RiskLevelDto::High => "高",
            };
            print!("\n[审批] {}（{}，风险{}）：", requested.summary, requested.tool, risk);
            if requested.manual {
                println!("/approve {} 或 /deny {}", requested.id, requested.id);
            } else {
                println!("审核模型判定中");
            }
        }
        Notification::ApprovalResolved(resolved) => println!(
            "[审批] {} → {}{}",
            resolved.id,
            decision_label(resolved.decision),
            if resolved.reason.is_empty() {
                String::new()
            } else {
                format!(" · {}", resolved.reason)
            }
        ),
        Notification::ImagesAppended(images) => {
            for item in &images.items {
                println!("[图片] {}", item.path);
            }
        }
        Notification::PlanAppended(plan) => println!("\n[计划]\n{}", plan.text),
        Notification::StatusChanged(changed) => println!(
            "[状态] {}{}",
            status_label(changed.status),
            changed
                .activity
                .as_deref()
                .map(|activity| format!(" · {activity}"))
                .unwrap_or_default()
        ),
        Notification::UsageChanged(usage) => {
            println!("[用量] 输入 {} / 输出 {}", usage.total.input, usage.total.output);
            print_context(usage.context.as_ref());
        }
        Notification::SessionsChanged(sessions) => {
            println!("[会话列表] {} 个", sessions.summaries.len())
        }
        Notification::StateChanged(state) => {
            println!("[状态] {} · {}", state.state.title, status_label(state.state.status));
            print_context(state.state.usage.context.as_ref());
        }
        Notification::Shutdown(shutdown) => println!("[服务] 已停止：{}", shutdown.reason),
    }
}

fn decision_label(decision: ApprovalDecisionDto) -> &'static str {
    match decision {
        ApprovalDecisionDto::AllowOnce => "允许一次",
        ApprovalDecisionDto::AllowAlways => "始终允许",
        ApprovalDecisionDto::Deny => "拒绝",
    }
}

/// 打印新增的上下文投影；旧帧没有该字段时不输出。
fn print_context(context: Option<&ContextDto>) {
    let Some(context) = context else {
        return;
    };
    let mut parts = Vec::new();
    if let Some(estimated) = context.estimated_input {
        parts.push(format!("估算 {estimated}"));
    }
    if let Some(window) = context.context_window {
        parts.push(format!("窗口 {window}"));
    }
    if let Some(compact) = context.compact {
        parts.push(format!("压缩 {}", compact_label(compact)));
    }
    if !parts.is_empty() {
        println!("[上下文] {} · {}", context.session_id, parts.join(" · "));
    }
}

fn compact_label(state: CompactStateDto) -> &'static str {
    match state {
        CompactStateDto::Pending => "等待",
        CompactStateDto::Running => "进行中",
        CompactStateDto::Done => "完成",
        CompactStateDto::Failed => "失败",
        CompactStateDto::Unknown => "未知",
    }
}

fn status_label(status: SessionStatusDto) -> &'static str {
    match status {
        SessionStatusDto::Idle => "就绪",
        SessionStatusDto::Preparing => "准备中",
        SessionStatusDto::Running => "运行中",
        SessionStatusDto::AwaitingApproval => "等待确认",
        SessionStatusDto::Cancelling => "正在取消",
        SessionStatusDto::Unconfigured => "未配置密钥",
        SessionStatusDto::Unselected => "未选择模型",
        SessionStatusDto::Failed => "运行失败",
    }
}

/// 角色标签。
fn role_label(role: ChatRoleDto) -> &'static str {
    match role {
        ChatRoleDto::User => "你",
        ChatRoleDto::Assistant => "助手",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_flag_never_becomes_an_unpinned_connection() {
        let parse = |tail: &[&str]| {
            parse_args(
                std::iter::once("wss://localhost/v1")
                    .chain(tail.iter().copied())
                    .map(str::to_owned),
                Some("from-env".to_owned()),
            )
        };
        for tail in [&["--fp"][..], &["token", "--fp"], &["--fp", ""], &["--fp", "pin", "--fp"]] {
            assert!(parse(tail).is_err());
        }
        let pinned = parse(&["--fp", "pin"]).expect("可单独提供指纹");
        assert_eq!(pinned.token, "from-env");
        assert_eq!(pinned.fingerprint.as_deref(), Some("pin"));
        assert_eq!(parse(&["positional"]).expect("位置令牌仍可用").token, "positional");
    }
}
