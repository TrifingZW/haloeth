//! 宿主契约与广播信箱。
//!
//! 服务端只认识协议类型；一切真实状态与动作经 [`RemoteHost`] 注入。

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::broadcast;

use crate::proto::{Command, ErrorCode, Notification, RemoteError};

/// 设备标识。
pub type DeviceId = String;

/// 一次鉴权绑定的凭据与设备；不因同一令牌被重新分配给其它设备而转移。
#[derive(Clone)]
pub struct DeviceAuthorization {
    token: Arc<str>,
    device_id: DeviceId,
}

impl DeviceAuthorization {
    pub(crate) fn authenticate(host: &dyn RemoteHost, token: String) -> Option<Self> {
        let device_id = host.authorize(&token)?;
        Some(Self {
            token: token.into(),
            device_id,
        })
    }

    /// 用宿主当前设备表复核。异步排队的宿主应在真正执行命令的串行边界再次调用。
    pub fn check(&self, host: &(impl RemoteHost + ?Sized)) -> Result<(), RemoteError> {
        if host.authorize(&self.token).as_ref() == Some(&self.device_id) {
            Ok(())
        } else {
            Err(RemoteError::new(ErrorCode::Unauthorized, "设备授权已失效"))
        }
    }
}

impl std::fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceAuthorization(<redacted>)")
    }
}

/// 一条已分配序号的通知。
#[derive(Debug, Clone)]
pub struct Published {
    /// 通知序号；宿主发布时分配，进程生命周期内严格递增。
    pub seq: u64,
    /// 通知本体。
    pub notification: Notification,
}

/// 宿主能力的最小面，由前端实现。
///
/// 读操作与写命令共用同一条分发通道。远程入口始终携带设备授权。
#[async_trait::async_trait]
pub trait RemoteHost: Send + Sync + 'static {
    /// 用当前设备表校验令牌；握手、命令、推送与保活期间均会调用，不得缓存成功结果。
    fn authorize(&self, token: &str) -> Option<DeviceId>;

    /// 订阅通知流；连接期间的推送都来自它。
    fn subscribe(&self) -> broadcast::Receiver<Published>;

    /// 分发一条已解析的强类型命令，返回结果或结构化错误。
    async fn dispatch(&self, command: Command) -> Result<Value, RemoteError>;

    /// 已鉴权的远程分发。默认在交给宿主前复核；若命令还会排队，宿主可覆盖此方法，
    /// 将 `authorization.clone()` 与命令一起入队，在执行端与设备撤销串行复核。
    async fn dispatch_authorized(
        &self,
        authorization: &DeviceAuthorization,
        command: Command,
    ) -> Result<Value, RemoteError> {
        authorization.check(self)?;
        self.dispatch(command).await
    }
}
