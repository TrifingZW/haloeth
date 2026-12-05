//! 提供商与网络工具共用的 HTTP 边界；客户端不保存任何会话的鉴权头。

use std::sync::LazyLock;
use std::time::Duration;

use reqwest::{Client, Response, redirect::Policy};

/// 只跟随同源重定向：自定义鉴权头和请求体都不能转发给另一个站点。
pub(crate) fn provider_client() -> Result<&'static Client, String> {
    static CLIENT: LazyLock<Result<Client, String>> = LazyLock::new(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(120))
            .redirect(Policy::custom(|attempt| {
                let previous = attempt.previous();
                if previous.len() < 10
                    && previous.first().is_some_and(|url| url.origin() == attempt.url().origin())
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(transport_error)
    });
    CLIENT.as_ref().map_err(Clone::clone)
}

/// URL 可能带查询令牌或下载签名，不把它写进错误观测。
pub(crate) fn transport_error(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

/// 以实际读取的字节为准；无 Content-Length 的响应也不能超过调用方的预算。
pub(crate) async fn limited_body(mut response: Response, limit: usize) -> Result<Vec<u8>, String> {
    let too_large = || format!("response exceeds the {limit} byte limit");
    if response.content_length().is_some_and(|length| length > limit as u64) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - bytes.len() {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 拒绝响应只取一个短前缀用于诊断，不为生成错误信息而下载整个正文。
pub(crate) async fn error_detail(mut response: Response) -> String {
    const LIMIT: usize = 500;
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let take = chunk.len().min(4 * LIMIT + 1 - bytes.len());
        bytes.extend_from_slice(&chunk[..take]);
        if bytes.len() == 4 * LIMIT + 1 {
            break;
        }
    }
    crate::text::truncate(String::from_utf8_lossy(&bytes).trim(), LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn body_budget_and_error_excerpt_are_bounded() {
        fn response(body: &str) -> Response {
            http::Response::new(body.to_owned()).into()
        }
        assert_eq!(limited_body(response("abcd"), 4).await.unwrap(), b"abcd");
        assert!(limited_body(response("abcde"), 4).await.is_err());
        let text = "文".repeat(2048);
        assert_eq!(error_detail(response(&text)).await, format!("{}…", "文".repeat(500)));
    }
}
