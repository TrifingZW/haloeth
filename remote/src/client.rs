//! 参考客户端：回环测试与命令行示例复用。

use std::collections::VecDeque;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Message, http::Uri};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::proto::{Notification, NotificationFrame, PROTOCOL_VERSION, RemoteError, ResponseFrame};

/// 客户端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// 连接或握手失败。
    Connect(String),
    /// 服务端关闭了连接。
    Closed,
    /// 收到无法解析的帧。
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(message) => write!(formatter, "连接失败：{message}"),
            Self::Closed => write!(formatter, "连接已关闭"),
            Self::Protocol(message) => write!(formatter, "协议错误：{message}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// 读到的一帧。
enum Incoming {
    Response(ResponseFrame),
    Notification(u64, Notification),
    Closed,
}

/// 已确认握手的客户端。
pub struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    pending: VecDeque<(u64, Notification)>,
    welcome: Value,
}

impl Client {
    /// 完成 `hello` 并取得 welcome；首条快照由 [`Self::next_notification`] 读取。
    ///
    /// `ws://` 为明文；`wss://` 默认校验证书链。自签服务请使用 [`Self::connect_pinned`]。
    /// 令牌只放在 `hello` 中，不要放入地址。
    pub async fn connect(url: &str, token: &str) -> Result<Self, ClientError> {
        Self::connect_with(url, token, None).await
    }

    /// 建立 `wss://` 连接，并只接受指纹匹配的服务器证书。
    pub async fn connect_pinned(
        url: &str,
        token: &str,
        fingerprint: &str,
    ) -> Result<Self, ClientError> {
        Self::connect_with(url, token, Some(fingerprint)).await
    }

    /// 先核对地址和钉扎要求，再建立传输；握手失败不尝试其他传输。
    async fn connect_with(
        url: &str,
        token: &str,
        fingerprint: Option<&str>,
    ) -> Result<Self, ClientError> {
        let uri = endpoint(url, fingerprint.is_some())?;
        let connector = fingerprint
            .map(crate::tls::pinned_client_config)
            .transpose()
            .map_err(ClientError::Connect)?
            .map(|config| tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config)));
        let (socket, _response) =
            tokio_tungstenite::connect_async_tls_with_config(uri, None, false, connector)
                .await
                .map_err(|error| ClientError::Connect(error.to_string()))?;
        let mut client = Self {
            socket,
            next_id: 0,
            pending: VecDeque::new(),
            welcome: Value::Null,
        };
        client.welcome = client
            .request(
                "hello",
                json!({
                    "token": token,
                    "client": {
                        "name": "haloeth-remote-client",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
            .await
            .map_err(|_| ClientError::Connect("鉴权未完成，请核对配对令牌与服务状态".to_owned()))?;
        Ok(client)
    }

    /// 握手结果。
    pub fn welcome(&self) -> &Value {
        &self.welcome
    }

    /// 发送一条请求并等待配对响应；期间到达的通知进入缓冲。
    pub async fn request(&mut self, op: &str, params: Value) -> Result<Value, RemoteError> {
        self.next_id += 1;
        let id = self.next_id;
        let frame = json!({ "v": PROTOCOL_VERSION, "id": id, "op": op, "params": params });
        if let Err(error) = self.socket.send(Message::Text(frame.to_string().into())).await {
            return Err(RemoteError::internal(format!("发送失败：{error}")));
        }
        loop {
            match self.read_frame().await? {
                Incoming::Response(response) if response.id == id => {
                    return if response.ok {
                        Ok(response.result.unwrap_or(Value::Null))
                    } else {
                        Err(response.error.unwrap_or_else(|| RemoteError::internal("缺少错误详情")))
                    };
                }
                Incoming::Response(_) => {}
                Incoming::Notification(seq, notification) => {
                    self.pending.push_back((seq, notification));
                }
                Incoming::Closed => return Err(RemoteError::internal("连接已关闭")),
            }
        }
    }

    /// 读取下一条通知；连接关闭时返回 `None`。序号为服务端原值，由消费方按游标去重。
    pub async fn next_notification(&mut self) -> Result<Option<(u64, Notification)>, RemoteError> {
        if let Some(item) = self.pending.pop_front() {
            return Ok(Some(item));
        }
        loop {
            match self.read_frame().await? {
                Incoming::Notification(seq, notification) => return Ok(Some((seq, notification))),
                Incoming::Response(_) => {}
                Incoming::Closed => return Ok(None),
            }
        }
    }

    /// 主动关闭连接。
    pub async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }

    /// 读一帧并分类。
    async fn read_frame(&mut self) -> Result<Incoming, RemoteError> {
        loop {
            let Some(message) = self.socket.next().await else {
                return Ok(Incoming::Closed);
            };
            match message {
                Ok(Message::Text(text)) => {
                    let value: Value = serde_json::from_str(text.as_str())
                        .map_err(|error| RemoteError::internal(error.to_string()))?;
                    if value.get("id").is_some() {
                        let response: ResponseFrame = serde_json::from_value(value)
                            .map_err(|error| RemoteError::internal(error.to_string()))?;
                        return Ok(Incoming::Response(response));
                    }
                    let frame: NotificationFrame = serde_json::from_value(value)
                        .map_err(|error| RemoteError::internal(error.to_string()))?;
                    let Some((seq, notification)) = frame.parse() else {
                        return Err(RemoteError::internal("无法识别的通知"));
                    };
                    return Ok(Incoming::Notification(seq, notification));
                }
                Ok(Message::Close(_)) => return Ok(Incoming::Closed),
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(_) => {}
                Err(error) => return Err(RemoteError::internal(error.to_string())),
            }
        }
    }
}

/// 校验实际用于连接的 URI。钉扎只在 TLS 中生效，不能仅依靠传入 TLS 连接器。
fn endpoint(url: &str, pinned: bool) -> Result<Uri, ClientError> {
    let uri = url.parse::<Uri>().map_err(|_| ClientError::Connect("地址格式无效".to_owned()))?;
    if pinned && uri.scheme_str() != Some("wss") {
        return Err(ClientError::Connect("指定证书指纹时必须使用 wss:// 地址".to_owned()));
    }
    if !matches!(uri.scheme_str(), Some("ws" | "wss")) || uri.host().is_none_or(str::is_empty) {
        return Err(ClientError::Connect("需要带主机名的 ws:// 或 wss:// 地址".to_owned()));
    }
    if uri.authority().is_some_and(|authority| authority.as_str().contains('@'))
        || uri.query().is_some()
        || url.contains('#')
    {
        return Err(ClientError::Connect(
            "地址不应含用户信息、查询串或片段；请单独提供令牌".to_owned(),
        ));
    }
    Ok(uri)
}

/// 构造明文 `ws://` 地址；`address` 为主机及可选端口，不含协议前缀。
pub fn url(address: &str, path: &str) -> String {
    format!("ws://{address}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_requires_tls_before_connecting() {
        let plain = "ws://localhost/v1";
        assert!(endpoint(plain, false).is_ok());
        assert!(endpoint(plain, true).is_err());
        assert!(endpoint("wss://localhost/v1", true).is_ok());
    }

    #[test]
    fn credentials_are_separate_from_the_endpoint_and_diagnostics() {
        for url in [
            "wss://localhost/v1?token=private-value",
            "wss://private-value@localhost/v1",
            "wss://localhost/v1#private-value",
        ] {
            let error = endpoint(url, true).expect_err("令牌不能放进连接地址");
            assert!(!error.to_string().contains("private-value"));
        }
    }
}
