//! 内置参考 Web 客户端。
//!
//! 服务端在 `/` 投递单页，脚本与样式均内联。页面在同源 `/v1` 完成握手，
//! 图片单独用 Bearer 请求拉取，令牌不进入资源地址。HTTPS 页面只用 `wss://`；
//! TLS 证书信任由浏览器负责，不能代替原生客户端的配对指纹钉扎。

/// 单页应用内容。
pub const INDEX_HTML: &str = include_str!("../web/index.html");
