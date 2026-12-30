// 插件协议：控制通道是 stdio 上的逐行 JSON，数据通道是一条命名管道。
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 2;

/// 单帧数据上限：一次区间读取或一次写入最多这么多字节。
pub const MAX_FRAME: usize = 2 * 1024 * 1024;

pub const OP_READ: u32 = 1;
pub const OP_WRITE: u32 = 2;
pub const OP_FINISH: u32 = 3;
/// 整文件读取：服务器不支持区间读取时宿主用它一次取完。应答是多帧，末帧是 STATUS_EOF。
pub const OP_READ_ALL: u32 = 4;
/// 可续传提交：插件收下后立刻应答，再在独立线程里分段上传；进度与结果走控制通道的事件。
/// 旧插件不认识它（应答“未知操作”），宿主退回 OP_FINISH。
pub const OP_FINISH_RESUMABLE: u32 = 5;
/// 取消一个正在可续传提交的上传。
pub const OP_CANCEL: u32 = 6;

pub const STATUS_OK: u32 = 0;
pub const STATUS_EOF: u32 = 1;
pub const STATUS_ERROR: u32 = 2;
/// 服务器不支持区间读取：宿主退化为整文件下载。
pub const STATUS_NO_RANGE: u32 = 3;

pub const FRAME_LEN: usize = 24;

/// 插件主动发来的事件名。
pub mod event {
    /// 可续传上传的进度：`handle`、`done`、`total`。
    pub const UPLOAD_PROGRESS: &str = "upload_progress";
    /// 可续传上传成功：`handle`。
    pub const UPLOAD_DONE: &str = "upload_done";
    /// 可续传上传失败：`handle`、`error`。
    pub const UPLOAD_FAILED: &str = "upload_failed";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadProgressParams {
    pub handle: u32,
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadDoneParams {
    pub handle: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadFailedParams {
    pub handle: u32,
    pub error: String,
}

pub mod method {
    pub const HELLO: &str = "hello";
    pub const CONNECT: &str = "connect";
    pub const STAT: &str = "stat";
    pub const LIST: &str = "list";
    pub const OPEN_READ: &str = "open_read";
    pub const OPEN_WRITE: &str = "open_write";
    pub const CLOSE: &str = "close";
    pub const MKDIR: &str = "mkdir";
    pub const REMOVE: &str = "remove";
    pub const MOVE: &str = "move";
    pub const QUOTA: &str = "quota";
    /// 改写文件里的一段；插件不支持时宿主退回整文件重传。
    pub const WRITE_RANGE: &str = "write_range";
    /// 取消一个正在可续传提交的上传。走控制通道，所以数据通道忙着读时也能取消；
    /// 旧插件不认识它时宿主退回数据通道上的 `OP_CANCEL`。
    pub const UPLOAD_CANCEL: &str = "upload_cancel";
    /// 查询当前登录账号的真实用户名/显示名（用于已保存账号的默认名称）；不支持的插件返回空串。
    pub const ACCOUNT_NAME: &str = "account_name";
    /// 渠道通用认证操作（二维码/短信/密码/滑块 Cookie 导入等），具体 op 由各插件定义。
    pub const AUTH: &str = "auth";
    /// 丢弃插件内部的目录/文件列表等缓存（用户手动刷新时宿主调用）；旧插件不认识时忽略。
    pub const REFRESH: &str = "refresh";
    /// 只让某个目录的列表缓存失效（单级轻对账用）：保留直链/路径映射等其他缓存。
    pub const REFRESH_DIR: &str = "refresh_dir";
    /// 批量预热文件直链缓存（缩略图/多分片导出用）：支持批量的渠道一次请求取多个直链，不支持的渠道空实现。
    pub const PREFETCH_LINKS: &str = "prefetch_links";
}

/// 控制通道的方法名。线格式仍是字符串；未知方法保留原文，新旧插件可以互认。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Method {
    Hello,
    Connect,
    Stat,
    List,
    OpenRead,
    OpenWrite,
    Close,
    Mkdir,
    Remove,
    Move,
    Quota,
    WriteRange,
    UploadCancel,
    AccountName,
    Auth,
    Refresh,
    RefreshDir,
    PrefetchLinks,
    Unknown(String),
}

impl Method {
    pub fn as_str(&self) -> &str {
        match self {
            Method::Hello => method::HELLO,
            Method::Connect => method::CONNECT,
            Method::Stat => method::STAT,
            Method::List => method::LIST,
            Method::OpenRead => method::OPEN_READ,
            Method::OpenWrite => method::OPEN_WRITE,
            Method::Close => method::CLOSE,
            Method::Mkdir => method::MKDIR,
            Method::Remove => method::REMOVE,
            Method::Move => method::MOVE,
            Method::Quota => method::QUOTA,
            Method::WriteRange => method::WRITE_RANGE,
            Method::UploadCancel => method::UPLOAD_CANCEL,
            Method::AccountName => method::ACCOUNT_NAME,
            Method::Auth => method::AUTH,
            Method::Refresh => method::REFRESH,
            Method::RefreshDir => method::REFRESH_DIR,
            Method::PrefetchLinks => method::PREFETCH_LINKS,
            Method::Unknown(name) => name,
        }
    }
}

impl From<&str> for Method {
    fn from(s: &str) -> Self {
        match s {
            method::HELLO => Method::Hello,
            method::CONNECT => Method::Connect,
            method::STAT => Method::Stat,
            method::LIST => Method::List,
            method::OPEN_READ => Method::OpenRead,
            method::OPEN_WRITE => Method::OpenWrite,
            method::CLOSE => Method::Close,
            method::MKDIR => Method::Mkdir,
            method::REMOVE => Method::Remove,
            method::MOVE => Method::Move,
            method::QUOTA => Method::Quota,
            method::WRITE_RANGE => Method::WriteRange,
            method::UPLOAD_CANCEL => Method::UploadCancel,
            method::ACCOUNT_NAME => Method::AccountName,
            method::AUTH => Method::Auth,
            method::REFRESH => Method::Refresh,
            method::REFRESH_DIR => Method::RefreshDir,
            method::PREFETCH_LINKS => Method::PrefetchLinks,
            other => Method::Unknown(other.to_string()),
        }
    }
}

impl From<String> for Method {
    fn from(s: String) -> Self {
        Method::from(s.as_str())
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Method {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Method {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Method::from(String::deserialize(d)?))
    }
}

impl PartialEq<&str> for Method {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// 插件主动发来的事件名；未知事件保留原文。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EventName {
    UploadProgress,
    UploadDone,
    UploadFailed,
    Unknown(String),
}

impl EventName {
    pub fn as_str(&self) -> &str {
        match self {
            EventName::UploadProgress => event::UPLOAD_PROGRESS,
            EventName::UploadDone => event::UPLOAD_DONE,
            EventName::UploadFailed => event::UPLOAD_FAILED,
            EventName::Unknown(name) => name,
        }
    }
}

impl From<&str> for EventName {
    fn from(s: &str) -> Self {
        match s {
            event::UPLOAD_PROGRESS => EventName::UploadProgress,
            event::UPLOAD_DONE => EventName::UploadDone,
            event::UPLOAD_FAILED => EventName::UploadFailed,
            other => EventName::Unknown(other.to_string()),
        }
    }
}

impl From<String> for EventName {
    fn from(s: String) -> Self {
        EventName::from(s.as_str())
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for EventName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EventName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(EventName::from(String::deserialize(d)?))
    }
}

impl PartialEq<&str> for EventName {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

pub mod capability {
    pub const READ_RANGE: &str = "read_range";
    pub const WRITE: &str = "write";
    pub const MKDIR: &str = "mkdir";
    pub const REMOVE: &str = "remove";
    pub const MOVE: &str = "move";
    pub const QUOTA: &str = "quota";
    /// 支持可续传的分段上传（`OP_FINISH_RESUMABLE`）。没有这一项时宿主直接走整体提交。
    pub const UPLOAD_RESUMABLE: &str = "upload_resumable";
}

/// 读取失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// 服务器忽略 Range：只有开头的读取能成功，其余偏移要退化为整文件下载。
    NoRange,
    /// 网络层面的失败（连接断开、超时、读到一半断流）：可以重试。
    Network(String),
    Other(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::NoRange => write!(f, "网盘不支持区间读取"),
            ReadError::Network(message) | ReadError::Other(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: Method,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: impl Into<Method>, params: Value) -> Self {
        Self {
            id,
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub event: EventName,
    #[serde(default)]
    pub params: Value,
}

/// 插件发回来的两种消息：有 id 的是响应，没有 id 的是事件（进度等）。
#[derive(Debug, Clone)]
pub enum Message {
    Response(Response),
    Event(Event),
}

impl Message {
    pub fn parse(line: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        if value.get("id").is_some() {
            serde_json::from_value(value)
                .map(Message::Response)
                .map_err(|e| e.to_string())
        } else {
            serde_json::from_value(value)
                .map(Message::Event)
                .map_err(|e| e.to_string())
        }
    }
}

/// 渠道登录方式（插件在 `hello` 里声明，宿主按此渲染通用登录界面）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthMethod {
    /// 通用表单：字段值按 key 收集后交给插件 `auth("form_login", params)`。
    Form {
        #[serde(default)]
        title: Option<String>,
        fields: Vec<AuthField>,
    },
    /// 二维码登录：`auth("qr_start"/"qr_poll", {kind})`。
    Qr {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kinds: Vec<QrKind>,
    },
    /// 短信验证码登录：`auth("sms_send"/"sms_login", {phone, code})`。
    Sms {
        #[serde(default)]
        title: Option<String>,
    },
    /// 网页登录：宿主提供通用登录窗口，插件在 `auth` 的连续调用中给出 WebviewRequest。
    Webview {
        #[serde(default)]
        title: Option<String>,
    },
    /// 表单 + 二维码组合登录：进入页签直接显示 `fields` 输入表单（已保存配置由插件通过
    /// `auth("form_values", {})` 返回、宿主预填），底部按钮「取消 / 扫码授权 / 保存」；
    /// 点扫码授权（宿主先以 `form_login` 保存当前表单，再调 `qr_start`/`qr_poll`）后切到二维码视图，
    /// 底部「返回」回到表单。
    FormQr {
        #[serde(default)]
        title: Option<String>,
        fields: Vec<AuthField>,
        /// 扫码按钮文案，默认「扫码授权」。
        #[serde(default)]
        qr_action: Option<String>,
        /// 保存按钮文案，默认「保存」。
        #[serde(default)]
        save_action: Option<String>,
        /// 表单底部提示文字。
        #[serde(default)]
        hint: Option<String>,
        /// 提示文字后的可点击链接。
        #[serde(default)]
        link: Option<AuthLink>,
    },
}

/// 登录面板提示里的外部链接（宿主用系统默认浏览器打开）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthLink {
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthSpec {
    #[serde(default)]
    pub methods: Vec<AuthMethod>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthField {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QrKind {
    pub id: String,
    pub label: String,
}

/// 插件对 `auth` 操作的统一回执。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AuthReply {
    /// pending / sent / scanned / connected / expired / error / need_webview
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub account: Option<AccountSpec>,
    #[serde(default)]
    pub login_name: Option<String>,
    #[serde(default)]
    pub webview: Option<WebviewRequest>,
}

/// 连接会话所需凭据（`url` 同时是账号唯一键）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountSpec {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub extra: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieSpec {
    pub name: String,
    pub value: String,
}

/// 插件请求宿主打开的通用登录窗口（网页登录 / 滑块验证共用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewRequest {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
    #[serde(default)]
    pub init_script: Option<String>,
    #[serde(default)]
    pub cookies_in: Vec<WebviewCookie>,
    #[serde(default)]
    pub extract_cookies: Option<ExtractCookies>,
    #[serde(default)]
    pub success_url_prefix: Option<String>,
    #[serde(default)]
    pub cancel_url_prefix: Option<String>,
    /// 这些 Cookie 全部出现且非空即视为登录成功（用于没有固定成功跳转的网页登录）。
    #[serde(default)]
    pub success_cookie_names: Vec<String>,
    /// 与窗口初始 Cookie 相比出现新增或值变化的 Cookie 即视为成功（用于滑块验证小窗）。
    #[serde(default)]
    pub success_on_cookie_change: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractCookies {
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub names: Vec<String>,
}

/// 宿主通用登录窗口的执行结果，通过 `auth("webview_result", …)` 回给插件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewOutcome {
    pub cancelled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub cookies: Vec<CookieSpec>,
}

pub mod auth_op {
    pub const FORM_LOGIN: &str = "form_login";
    pub const QR_START: &str = "qr_start";
    pub const QR_POLL: &str = "qr_poll";
    pub const SMS_SEND: &str = "sms_send";
    pub const SMS_LOGIN: &str = "sms_login";
    pub const WEBVIEW_LOGIN: &str = "webview_login";
    pub const WEBVIEW_RESULT: &str = "webview_result";
    /// 取表单面板的初始值（`FormQr` 的字段预填）：回执 `status="values"`，
    /// `message` 为字段 key → 字符串值的 JSON 对象文本；不支持时宿主保持输入框为空。
    pub const FORM_VALUES: &str = "form_values";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloResult {
    pub protocol: u32,
    /// 渠道唯一标识（[a-z0-9_-]），须与文件名 `fsc-<id>.exe` 一致。
    pub id: String,
    /// 显示名（页签、账号显示名前缀）。
    pub name: String,
    pub version: String,
    pub capabilities: Vec<String>,
    pub pipe: String,
    #[serde(default)]
    pub auth: AuthSpec,
    /// 该渠道单个物理密文分片的大小上限（MiB）；None/0 表示不限制。宿主加密拆分物理分块时取
    /// `min(设置值, 该上限)`（设置值 0=不拆分时按上限拆），仅影响该插件对应的空间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_part_mb: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectParams {
    pub url: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub extra: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathsParams {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResult {
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenReadResult {
    pub handle: u32,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenWriteParams {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenWriteResult {
    pub handle: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandleParams {
    pub handle: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveParams {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteRangeParams {
    pub path: String,
    pub offset: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthParams {
    pub op: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaResult {
    pub used: Option<u64>,
    pub total: Option<u64>,
}

pub fn encode_frame(op: u32, handle: u32, offset: u64, length: u32) -> [u8; FRAME_LEN] {
    let mut out = [0u8; FRAME_LEN];
    out[..4].copy_from_slice(&op.to_le_bytes());
    out[4..8].copy_from_slice(&handle.to_le_bytes());
    out[8..16].copy_from_slice(&offset.to_le_bytes());
    out[16..20].copy_from_slice(&length.to_le_bytes());
    out
}

pub fn decode_frame(buf: &[u8; FRAME_LEN]) -> (u32, u32, u64, u32) {
    (
        u32::from_le_bytes(buf[..4].try_into().expect("4 字节")),
        u32::from_le_bytes(buf[4..8].try_into().expect("4 字节")),
        u64::from_le_bytes(buf[8..16].try_into().expect("8 字节")),
        u32::from_le_bytes(buf[16..20].try_into().expect("4 字节")),
    )
}

/// 应答：状态码 + 负载长度 + 负载。读操作的负载是数据，出错时是错误文字。
pub fn encode_reply(status: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 插件刷新方法（宿主手动刷新目录时清插件内部缓存）在协议层能正确解析与序列化。
    #[test]
    fn refresh_method_roundtrip() {
        assert_eq!(Method::from("refresh"), Method::Refresh);
        assert_eq!(Method::Refresh.as_str(), "refresh");
        let req = Request::new(7, Method::Refresh, Value::Null);
        let line = serde_json::to_string(&req).unwrap();
        assert!(line.contains("\"method\":\"refresh\""), "{line}");
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.method, Method::Refresh);
        assert_eq!(back.id, 7);
        assert_eq!(Method::from("refresh_dir"), Method::RefreshDir);
        assert_eq!(Method::RefreshDir.as_str(), "refresh_dir");
        assert_eq!(Method::from("prefetch_links"), Method::PrefetchLinks);
        assert_eq!(Method::PrefetchLinks.as_str(), "prefetch_links");
        // 未知方法仍保留原文，不破坏向前兼容
        assert_eq!(Method::from("no_such_method"), Method::Unknown("no_such_method".to_string()));
    }
}
