//! 阿里云盘官方网页登录接口（passport.alipan.com）：二维码、短信验证码、账号密码登录。
//! 全部直连官方域名，不经过任何第三方；成功登录后返回官方跳转地址（redirect URL），
//! 由宿主在内嵌 WebView 里打开该官方地址完成最终登录并读取令牌。

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use rsa::pkcs1v15::Pkcs1v15Encrypt;
use rsa::{BigUint, RsaPublicKey};
use serde_json::Value;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const BASE: &str = "https://passport.alipan.com";
const MINI_LOGIN_PATH: &str = "/mini_login.htm?lang=zh_cn&appName=aliyun_drive&appEntrance=web_default&styleType=auto&bizParams=&notLoadSsoView=false&notKeepLogin=false&isMobile=false&ad__pass__q__rememberLogin=true&ad__pass__q__rememberLoginDefaultValue=true&ad__pass__q__forgotPassword=true&ad__pass__q__licenseMargin=true&ad__pass__q__loginType=normal&hidePhoneCode=true";

fn agent() -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(40))
        .timeout_write(Duration::from_secs(40));
    #[cfg(feature = "tls-native")]
    {
        if let Ok(tls) = native_tls::TlsConnector::new() {
            b = b.tls_connector(Arc::new(tls));
        }
    }
    b.build()
}

fn form_encode(map: &[(String, String)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::new();
        for b in s.as_bytes() {
            match *b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(*b as char)
                }
                b' ' => out.push('+'),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }
    map.iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Reply {
    status: u16,
    body: Vec<u8>,
}

struct HttpClient {
    agent: ureq::Agent,
    cookies: HashMap<String, String>,
}

impl HttpClient {
    fn new() -> Self {
        Self {
            agent: agent(),
            cookies: HashMap::new(),
        }
    }

    fn absorb_cookies(&mut self, resp: &ureq::Response) {
        for raw in resp.all("set-cookie") {
            if let Some(first) = raw.split(';').next() {
                if let Some((name, value)) = first.split_once('=') {
                    let name = name.trim();
                    if !name.is_empty() {
                        self.cookies
                            .insert(name.to_string(), value.trim().to_string());
                    }
                }
            }
        }
    }

    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn request_once(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<(Reply, Option<String>), String> {
        let mut req = self.agent.request(method, url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let cookie = self.cookie_header();
        if !cookie.is_empty() {
            req = req.set("Cookie", &cookie);
        }
        let result = match body {
            Some(bytes) => req.send_bytes(bytes),
            None if method == "GET" => req.call(),
            None => req.send_bytes(&[]),
        };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(e)) => return Err(format!("网络错误：{e}")),
        };
        self.absorb_cookies(&resp);
        let status = resp.status();
        let location = resp.header("location").map(str::to_string);
        let mut buf = Vec::new();
        resp.into_reader()
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取应答失败：{e}"))?;
        Ok((Reply { status, body: buf }, location))
    }

    fn request(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        follow: bool,
    ) -> Result<Reply, String> {
        let mut current = url.to_string();
        let mut method = method.to_string();
        let mut body_vec = body.map(|b| b.to_vec());
        for _ in 0..6 {
            let (reply, location) =
                self.request_once(&method, &current, headers, body_vec.as_deref())?;
            if follow && (300..400).contains(&reply.status) {
                let Some(loc) = location else { return Ok(reply) };
                if loc.starts_with("http://") || loc.starts_with("https://") {
                    current = loc;
                } else if loc.starts_with('/') {
                    current = format!("{BASE}{loc}");
                } else {
                    return Ok(reply);
                }
                if method != "GET" {
                    method = "GET".to_string();
                    body_vec = None;
                }
                continue;
            }
            return Ok(reply);
        }
        Err("重定向次数过多".to_string())
    }
}

fn extract_json_after(text: &str, marker: &str) -> Option<Value> {
    let start = text.find(marker)? + marker.len();
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i] != b'{' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let begin = i;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_str = false;
            }
        } else {
            match c {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        return serde_json::from_str(&text[begin..i]).ok();
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn value_to_form(value: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(map) = value.as_object() {
        for (k, v) in map {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                Value::Null => continue,
                other => other.to_string(),
            };
            out.push((k.clone(), s));
        }
    }
    out
}

fn set_form(form: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(item) = form.iter_mut().find(|(k, _)| k == key) {
        item.1 = value.to_string();
    } else {
        form.push((key.to_string(), value.to_string()));
    }
}

fn extract_redirect(data: &Value) -> Option<String> {
    for key in [
        "redirectUrl",
        "iframeRedirectUrl",
        "parentRedirectUrl",
        "replaceUrl",
        "url",
    ] {
        if let Some(s) = data.get(key).and_then(Value::as_str) {
            if s.starts_with("http://") || s.starts_with("https://") {
                return Some(s.to_string());
            }
        }
    }
    // 兜底：递归找形如官方回调的 http(s) 地址
    fn walk(v: &Value) -> Option<String> {
        match v {
            Value::String(s)
                if (s.starts_with("https://www.alipan.com/")
                    || s.starts_with("https://auth.alipan.com/")
                    || s.starts_with("https://passport.alipan.com/"))
                    && (s.contains("code=") || s.contains("callback") || s.contains("oauth")) =>
            {
                Some(s.clone())
            }
            Value::Object(map) => {
                for key in [
                    "redirectUrl",
                    "iframeRedirectUrl",
                    "parentRedirectUrl",
                    "replaceUrl",
                    "url",
                ] {
                    if let Some(v) = map.get(key) {
                        if let Some(hit) = walk(v) {
                            return Some(hit);
                        }
                    }
                }
                None
            }
            Value::Array(arr) => arr.iter().find_map(walk),
            _ => None,
        }
    }
    walk(data)
}

/// 官方登录接口成功后的两种结果：
/// - `Redirect`：返回了官方跳转地址（旧版/部分流程），交给 WebView 打开完成登录；
/// - `Tokens`：响应里带 `bizExt`（base64 + GBK 的 JSON），其中 `pds_login_result`
///   直接包含 accessToken / refreshToken 等令牌，可直接落盘连接，无需再开 WebView。
#[derive(Debug, Clone)]
pub enum LoginOutcome {
    Redirect(String),
    Tokens(LoginTokens),
}

#[derive(Debug, Clone)]
pub struct LoginTokens {
    pub user_id: String,
    pub refresh_token: String,
    pub access_token: String,
    pub expires_in: i64,
    pub expire_time: String,
    pub nick_name: String,
    pub user_name: String,
    pub default_drive_id: String,
}

/// 在 JSON 里递归查找指定键的字符串值（只看对象字段，深度有限）。
fn find_string_field(v: &Value, key: &str, depth: u32) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match v {
        Value::Object(map) => {
            if let Some(s) = map.get(key).and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    return Some(s.trim().to_string());
                }
            }
            for child in map.values() {
                if let Some(hit) = find_string_field(child, key, depth + 1) {
                    return Some(hit);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(|c| find_string_field(c, key, depth + 1)),
        _ => None,
    }
}

/// 解码 `bizExt`：官方前端用 atob 后再按 GBK 读成文本（JSON）。
fn decode_biz_ext(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.starts_with('{') && raw.ends_with('}') {
        return serde_json::from_str(raw).ok();
    }
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let mut padded = cleaned.replace('-', "+").replace('_', "/");
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()?;
    let (text, _, _) = encoding_rs::GBK.decode(&bytes);
    let text = text.into_owned();
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Some(v);
    }
    // 极少数情况下 JSON 外层有脏字符：截取第一个 { 到最后一个 }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start {
        serde_json::from_str::<Value>(&text[start..=end]).ok()
    } else {
        None
    }
}

fn login_error_text(code: &str) -> String {
    match code {
        "IncorrectUserStatus" => "该账号已被限制登录".to_string(),
        "UserIsNotInvited" => "该手机号暂未注册阿里云盘（暂无资格）".to_string(),
        "UserIsNotReady" => "账号暂未就绪，请稍后再试或改用网页登录".to_string(),
        "" => "登录失败".to_string(),
        other => format!("登录失败（{other}）"),
    }
}

/// 从 `bizExt` 的 `pds_login_result` 构造令牌；若带 `pds_login_error` 则返回错误文本。
fn tokens_from_biz_ext(v: &Value) -> Result<LoginTokens, String> {
    if let Some(err) = v.get("pds_login_error") {
        let code = err
            .get("code")
            .or_else(|| err.get("errorCode"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !code.is_empty() {
            return Err(login_error_text(code));
        }
        return Err("登录失败，请改用网页登录".to_string());
    }
    let Some(res) = v.get("pds_login_result") else {
        return Err("官方登录结果缺少 pds_login_result，请改用网页登录".to_string());
    };
    if let Some(status) = res.get("status").and_then(Value::as_str) {
        if status == "not_ready" {
            return Err(login_error_text("UserIsNotReady"));
        }
    }
    let s = |k: &str| {
        res.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let user_id = s("userId");
    let refresh_token = s("refreshToken");
    let access_token = s("accessToken");
    if user_id.is_empty() || refresh_token.is_empty() {
        return Err("官方登录结果缺少用户令牌，请改用网页登录".to_string());
    }
    let expires_in = res
        .get("expiresIn")
        .and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    Ok(LoginTokens {
        user_id,
        refresh_token,
        access_token,
        expires_in,
        expire_time: s("expireTime"),
        nick_name: s("nickName"),
        user_name: s("userName"),
        default_drive_id: s("defaultDriveId"),
    })
}

/// 解析登录成功响应：优先取跳转地址；否则解析 bizExt 里的登录令牌。
fn extract_login_outcome(data: &Value) -> Result<LoginOutcome, String> {
    if let Some(url) = extract_redirect(data) {
        return Ok(LoginOutcome::Redirect(url));
    }
    if let Some(raw) = find_string_field(data, "bizExt", 0) {
        if let Some(v) = decode_biz_ext(&raw) {
            if v.get("pds_login_result").is_some() || v.get("pds_login_error").is_some() {
                return tokens_from_biz_ext(&v).map(LoginOutcome::Tokens);
            }
        }
    }
    Err(api_message(data))
}

fn api_message(data: &Value) -> String {
    for key in ["titleMsg", "message", "errorMsg", "msg"] {
        if let Some(s) = data.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    let code = data
        .get("resultCode")
        .map(|v| v.to_string())
        .unwrap_or_default();
    format!("登录失败（{code}）")
}

fn api_data(reply: &Reply) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(&reply.body)
        .map_err(|_| format!("官方登录接口返回异常（HTTP {}）", reply.status))?;
    if v.get("hasError").and_then(Value::as_bool) == Some(true) {
        let msg = v
            .get("content")
            .and_then(|c| c.get("data"))
            .map(api_message)
            .unwrap_or_else(|| "登录失败".to_string());
        return Err(msg);
    }
    if let Some(data) = v.get("content").and_then(|c| c.get("data")) {
        return Ok(data.clone());
    }
    if let Some(ret) = v.get("ret").and_then(Value::as_array) {
        let first = ret.get(0).and_then(Value::as_str).unwrap_or("");
        if first.starts_with("SUCCESS") {
            return Ok(v.get("data").cloned().unwrap_or(Value::Null));
        }
        let msg = ret.get(1).and_then(Value::as_str).unwrap_or(first);
        let has_punish = v
            .get("data")
            .and_then(|d| d.get("url"))
            .and_then(Value::as_str)
            .map(|u| u.contains("captcha") || u.contains("punish") || u.contains("x5secdata"))
            .unwrap_or(false);
        if first.contains("USER_VALIDATE")
            || msg.contains("USER_VALIDATE")
            || first.contains("FAIL_SYS")
            || has_punish
        {
            return Err("触发阿里云盘官方安全验证（滑块/风控），请改用「网页登录」完成验证".to_string());
        }
        return Err(if msg.trim().is_empty() {
            "登录失败".to_string()
        } else {
            msg.trim().to_string()
        });
    }
    if let Some(data) = v.get("data") {
        return Ok(data.clone());
    }
    Ok(Value::Null)
}

fn rsa_encrypt(modulus_hex: &str, exponent_hex: &str, plain: &str) -> Result<String, String> {
    let n = BigUint::parse_bytes(modulus_hex.as_bytes(), 16)
        .ok_or_else(|| "RSA 公钥模数无效".to_string())?;
    let e = BigUint::parse_bytes(exponent_hex.as_bytes(), 16)
        .ok_or_else(|| "RSA 公钥指数无效".to_string())?;
    let key = RsaPublicKey::new(n, e).map_err(|err| format!("RSA 公钥无效：{err}"))?;
    let mut rng = rand::thread_rng();
    let encrypted = key
        .encrypt(&mut rng, Pkcs1v15Encrypt, plain.as_bytes())
        .map_err(|err| format!("密码加密失败：{err}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

/// 官方登录会话：跨多次命令保持 cookie、csrf、umid 与已发送验证码的 smsToken。
pub struct LoginSession {
    http: HttpClient,
    login_data: Value,
    view_config: Value,
    sms_token: String,
    qr: Option<(String, String)>,
    captcha: Option<String>,
    created_at: Instant,
}

#[derive(Debug, Clone)]
pub enum QrState {
    Waiting,
    Scanned,
    Confirmed(String),
    Expired,
}

impl LoginSession {
    pub fn start() -> Result<Self, String> {
        let mut http = HttpClient::new();
        let url = format!("{BASE}{MINI_LOGIN_PATH}");
        let headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            (
                "Accept".to_string(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
            ),
            ("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string()),
        ];
        let reply = http.request("GET", &url, &headers, None, true)?;
        if reply.status != 200 {
            return Err(format!("获取官方登录页失败：HTTP {}", reply.status));
        }
        let text = String::from_utf8_lossy(&reply.body).into_owned();
        let view_config = extract_json_after(&text, "window.viewConfig")
            .ok_or_else(|| "解析官方登录配置失败（viewConfig）".to_string())?;
        let view_data = extract_json_after(&text, "window.viewData")
            .ok_or_else(|| "解析官方登录配置失败（viewData）".to_string())?;
        let login_data = view_data
            .get("loginFormData")
            .cloned()
            .ok_or_else(|| "官方登录页缺少 loginFormData".to_string())?;
        Ok(Self {
            http,
            login_data,
            view_config,
            sms_token: String::new(),
            qr: None,
            captcha: None,
            created_at: Instant::now(),
        })
    }

    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// 本次登录触发的官方安全验证（滑块）地址；没有则为 None。
    pub fn take_captcha(&mut self) -> Option<String> {
        self.captcha.take()
    }

    /// 当前会话的官方 Cookie（用于把安全验证窗口接到同一会话上）。
    pub fn cookies(&self) -> Vec<(String, String)> {
        self.http
            .cookies
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// 把安全验证窗口里得到的新 Cookie 合并回会话。
    pub fn import_cookies(&mut self, pairs: &[(String, String)]) {
        for (k, v) in pairs {
            if !k.is_empty() && !v.is_empty() {
                self.http.cookies.insert(k.clone(), v.clone());
            }
        }
    }

    fn api_path(&self, key: &str) -> Result<String, String> {
        self.view_config
            .get("api")
            .and_then(|a| a.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("官方登录配置缺少接口：{key}"))
    }

    fn common_form(&self) -> Vec<(String, String)> {
        let mut form = value_to_form(&self.login_data);
        set_form(&mut form, "defaultView", "default");
        set_form(&mut form, "isIframe", "false");
        set_form(&mut form, "banThirdPartyCookie", "false");
        set_form(&mut form, "documentReferer", "");
        set_form(&mut form, "ua", UA);
        set_form(&mut form, "umidTag", "0");
        set_form(&mut form, "weiBoMpBridge", "");
        set_form(&mut form, "jsVersion", "2.0.0");
        form
    }

    fn post_json(
        &mut self,
        path: &str,
        form: &[(String, String)],
        referer: &str,
    ) -> Result<Value, String> {
        let url = format!("{BASE}{path}");
        let body = form_encode(form);
        let headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            (
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
            ),
            ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
            ("Origin".to_string(), BASE.to_string()),
            ("Referer".to_string(), referer.to_string()),
        ];
        let reply = self
            .http
            .request("POST", &url, &headers, Some(body.as_bytes()), true)?;
        if reply.status >= 400 {
            return Err(format!("官方登录接口返回 HTTP {}", reply.status));
        }
        if let Ok(v) = serde_json::from_slice::<Value>(&reply.body) {
            let punish = v
                .get("data")
                .and_then(|d| d.get("url"))
                .and_then(Value::as_str)
                .filter(|u| {
                    u.contains("punish") || u.contains("captcha") || u.contains("x5secdata")
                })
                .map(str::to_string);
            if let Some(url) = punish {
                self.captcha = Some(url);
                return Err("需要安全验证".to_string());
            }
        }
        api_data(&reply)
    }

    fn referer(&self) -> String {
        format!("{BASE}{MINI_LOGIN_PATH}")
    }

    // ───────── 二维码 ─────────

    /// 申请登录二维码，返回需要编码成二维码的官方 codeContent 文本。
    pub fn qr_start(&mut self) -> Result<String, String> {
        let path = self.api_path("getQRCodeApi")?;
        let url = format!("{BASE}{path}");
        let headers = vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Accept".to_string(), "application/json, text/plain, */*".to_string()),
            ("Referer".to_string(), self.referer()),
        ];
        let reply = self.http.request("GET", &url, &headers, None, true)?;
        if reply.status >= 400 {
            return Err(format!("获取登录二维码失败：HTTP {}", reply.status));
        }
        let data = api_data(&reply)?;
        let t = data.get("t").map(|v| v.to_string()).unwrap_or_default();
        let ck = data
            .get("ck")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = data
            .get("codeContent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if t.is_empty() || ck.is_empty() || content.is_empty() {
            return Err("官方未返回有效登录二维码".to_string());
        }
        self.qr = Some((t, ck));
        Ok(content)
    }

    /// 轮询扫码状态；确认登录后返回官方跳转地址。
    pub fn qr_poll(&mut self) -> Result<QrState, String> {
        let (t, ck) = self
            .qr
            .clone()
            .ok_or_else(|| "尚未生成登录二维码".to_string())?;
        let path = self.api_path("checkQRCodeApi")?;
        let mut form = self.common_form();
        set_form(&mut form, "t", &t);
        set_form(&mut form, "ck", &ck);
        set_form(&mut form, "navlanguage", "zh-CN");
        set_form(&mut form, "navUserAgent", UA);
        set_form(&mut form, "navPlatform", "Win32");
        let data = self.post_json(&path, &form, &self.referer())?;
        let status = data
            .get("qrCodeStatus")
            .and_then(Value::as_str)
            .unwrap_or("");
        match status {
            "SCANED" => Ok(QrState::Scanned),
            "CONFIRMED" => {
                let redirect = extract_redirect(&data)
                    .ok_or_else(|| "扫码已确认，但官方未返回跳转地址，请改用网页登录".to_string())?;
                Ok(QrState::Confirmed(redirect))
            }
            "EXPIRED" | "CANCELED" => Ok(QrState::Expired),
            "ERROR" => Err(api_message(&data)),
            _ => Ok(QrState::Waiting),
        }
    }

    // ───────── 短信验证码 ─────────

    pub fn send_sms(&mut self, phone: &str) -> Result<(), String> {
        let phone = phone.trim();
        if phone.is_empty() {
            return Err("请先输入手机号".to_string());
        }
        let path = self.api_path("sendSmsApi")?;
        let mut form = self.common_form();
        set_form(&mut form, "phoneCode", "86");
        set_form(&mut form, "loginId", phone);
        set_form(&mut form, "countryCode", "CN");
        set_form(&mut form, "codeLength", "6");
        let data = self.post_json(&path, &form, &self.referer())?;
        if data.get("isCheckCodeShowed").and_then(Value::as_bool) == Some(true) {
            return Err("需要滑块验证，请改用网页登录".to_string());
        }
        let token = data
            .get("smsToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            let msg = api_message(&data);
            return Err(if msg.contains("登录失败") {
                "发送验证码失败，请稍后再试".to_string()
            } else {
                msg
            });
        }
        self.sms_token = token;
        Ok(())
    }

    pub fn login_sms(&mut self, phone: &str, code: &str) -> Result<LoginOutcome, String> {
        let phone = phone.trim();
        let code = code.trim();
        if phone.is_empty() {
            return Err("请先输入手机号".to_string());
        }
        if code.is_empty() {
            return Err("请输入验证码".to_string());
        }
        if self.sms_token.is_empty() {
            return Err("请先点击「获取验证码」".to_string());
        }
        let path = self.api_path("smsLoginApi")?;
        let mut form = self.common_form();
        set_form(&mut form, "loginId", phone);
        set_form(&mut form, "phoneCode", "86");
        set_form(&mut form, "countryCode", "CN");
        set_form(&mut form, "smsCode", code);
        set_form(&mut form, "smsToken", &self.sms_token.clone());
        set_form(&mut form, "keepLogin", "true");
        set_form(&mut form, "contextToken", "");
        let data = self.post_json(&path, &form, &self.referer())?;
        if data.get("isCheckCodeShowed").and_then(Value::as_bool) == Some(true) {
            return Err("需要滑块验证，请改用网页登录".to_string());
        }
        extract_login_outcome(&data)
    }

    // ───────── 账号密码 ─────────

    pub fn login_password(&mut self, account: &str, password: &str) -> Result<LoginOutcome, String> {
        let account = account.trim();
        if account.is_empty() {
            return Err("请输入阿里云盘账号（手机号/用户名）".to_string());
        }
        if password.is_empty() {
            return Err("请输入密码".to_string());
        }
        let modulus = self
            .view_config
            .get("rsaModulus")
            .and_then(Value::as_str)
            .unwrap_or("");
        let exponent = self
            .view_config
            .get("rsaExponent")
            .and_then(Value::as_str)
            .unwrap_or("10001");
        if modulus.is_empty() {
            return Err("官方登录页未提供密码加密公钥".to_string());
        }
        let password2 = rsa_encrypt(modulus, exponent, password)?;
        let path = self.api_path("loginApi")?;
        let mut form = self.common_form();
        set_form(&mut form, "loginId", account);
        set_form(&mut form, "password2", &password2);
        set_form(&mut form, "keepLogin", "true");
        let data = self.post_json(&path, &form, &self.referer())?;
        if data.get("isCheckCodeShowed").and_then(Value::as_bool) == Some(true) {
            return Err("需要滑块验证，请改用网页登录".to_string());
        }
        extract_login_outcome(&data)
    }
}

/// 把官方二维码文本渲染成本地生成的 SVG（data URL），不依赖任何在线二维码服务。
pub fn qr_svg_data_url(content: &str) -> Result<String, String> {
    use qrcode::render::svg;
    use qrcode::{EcLevel, QrCode};
    let code = QrCode::with_error_correction_level(content.as_bytes(), EcLevel::M)
        .map_err(|e| format!("生成二维码失败：{e}"))?;
    let svg = code
        .render()
        .min_dimensions(220, 220)
        .quiet_zone(true)
        .dark_color(svg::Color("#0b0c16"))
        .light_color(svg::Color("#ffffff"))
        .build();
    let b64 = base64::engine::general_purpose::STANDARD.encode(svg.as_bytes());
    Ok(format!("data:image/svg+xml;base64,{b64}"))
}
