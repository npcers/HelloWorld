//! 夸克网盘原生登录：短信验证码、夸克 App 扫码、微信扫码。
//! 全部直连官方接口（uop.quark.cn / open.weixin.qq.com / pan.quark.cn），不经过任何第三方：
//! - 短信：GET 官方 uop 登录页取隐藏字段 → POST `sendSmsCode`（风控要求滑块时返回 `captcha`，
//!   由宿主弹出程序内验证窗拿到阿里云验证码 2.0 的 `captchaVerifyParam` 后 `sms_send_captcha` 重试）
//!   → POST `commit` 拿 `service_ticket`；
//! - 扫码：`getTokenForQrcodeLogin` 取 token（本地生成 SVG 二维码）→ `getServiceTicketByQrcodeToken` 轮询；
//! - 微信：微信开放平台 `qrconnect` 页面二维码（uuid）→ 长轮询 `l/qrconnect` → 确认后带 `code`
//!   走 uop `thirdparty/getAuthCode` → `pan.quark.cn/account/third_party_info` 拿 `service_ticket`；
//! 三种方式最后都用 `service_ticket` 换取网页版 Cookie（含 `__pus` / `__puus` / `__uid`）。

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const CAS: &str = "https://uop.quark.cn/cas/";
const LOGIN_PAGE: &str = "https://uop.quark.cn/cas/custom/login?custom_login_type=mobile&client_id=532&display=pc&spm_b=weblogin&stats_extra=";
const PAN_HOME: &str = "https://pan.quark.cn/";
const WX_REDIRECT: &str = "https://pan.quark.cn/wechat_qrcode?need_bind_mobile=1";
const WX_APPID: &str = "wxcde89ee65c11b66a";
const CLIENT_ID: &str = "532";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn make_agent(redirects: u32) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .redirects(redirects)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .timeout_write(Duration::from_secs(30));
    #[cfg(feature = "tls-native")]
    {
        if let Ok(tls) = native_tls::TlsConnector::new() {
            b = b.tls_connector(Arc::new(tls));
        }
    }
    b.build()
}

/// URL 百分号编码（空格用 %20）。
fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn form_encode(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn ua_header() -> (String, String) {
    ("User-Agent".to_string(), UA.to_string())
}

struct Resp {
    status: u16,
    body: Vec<u8>,
    final_url: String,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct Http {
    agent: ureq::Agent,
    cookies: BTreeMap<String, String>,
}

impl Http {
    fn new() -> Self {
        Self {
            agent: make_agent(0),
            cookies: BTreeMap::new(),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.cookies
            .get(name)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.cookies.get(name).cloned()
    }

    fn header(&self) -> String {
        self.cookies
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn absorb(&mut self, resp: &ureq::Response) {
        for raw in resp.all("set-cookie") {
            let first = raw.split(';').next().unwrap_or("");
            if let Some((name, value)) = first.split_once('=') {
                let name = name.trim();
                if !name.is_empty() {
                    // 空的 Set-Cookie 视为删除
                    if value.trim().is_empty() {
                        self.cookies.remove(name);
                    } else {
                        self.cookies
                            .insert(name.to_string(), value.trim().to_string());
                    }
                }
            }
        }
    }

    fn once(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>, Option<String>), String> {
        let mut req = self.agent.request(method, url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let cookie = self.header();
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
        self.absorb(&resp);
        let status = resp.status();
        let location = resp.header("location").map(str::to_string);
        let mut buf = Vec::new();
        resp.into_reader()
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取应答失败：{e}"))?;
        Ok((status, buf, location))
    }

    /// 发请求并按需跟随重定向（最多 `follow` 次）。
    fn req(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        follow: usize,
    ) -> Result<Resp, String> {
        let mut current = url.to_string();
        let mut method = method.to_string();
        let mut body_vec = body.map(|b| b.to_vec());
        for _ in 0..=follow {
            let (status, bytes, location) =
                self.once(&method, &current, headers, body_vec.as_deref())?;
            if (300..400).contains(&status) {
                let Some(loc) = location else {
                    return Ok(Resp {
                        status,
                        body: bytes,
                        final_url: current,
                    });
                };
                let next = if loc.starts_with("http://") || loc.starts_with("https://") {
                    loc
                } else if loc.starts_with('/') {
                    match current.find("://").and_then(|i| current[i + 3..].find('/').map(|j| i + 3 + j)) {
                        Some(origin_end) => format!("{}{}", &current[..origin_end], loc),
                        None => format!("{current}{loc}"),
                    }
                } else {
                    return Ok(Resp {
                        status,
                        body: bytes,
                        final_url: current,
                    });
                };
                current = next;
                if method != "GET" {
                    method = "GET".to_string();
                    body_vec = None;
                }
                continue;
            }
            return Ok(Resp {
                status,
                body: bytes,
                final_url: current,
            });
        }
        Err("重定向次数过多".to_string())
    }

    fn get(&mut self, url: &str, headers: &[(String, String)]) -> Result<Resp, String> {
        self.req("GET", url, headers, None, 0)
    }

    fn get_follow(
        &mut self,
        url: &str,
        headers: &[(String, String)],
        follow: usize,
    ) -> Result<Resp, String> {
        self.req("GET", url, headers, None, follow)
    }

    fn post_form(
        &mut self,
        url: &str,
        form: &[(String, String)],
        headers: &[(String, String)],
    ) -> Result<Resp, String> {
        let body = form_encode(form);
        let mut h = headers.to_vec();
        h.push((
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
        ));
        self.req("POST", url, &h, Some(body.as_bytes()), 0)
    }

    fn post_json(
        &mut self,
        url: &str,
        body: &Value,
        headers: &[(String, String)],
    ) -> Result<Resp, String> {
        let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let mut h = headers.to_vec();
        h.push(("Content-Type".to_string(), "application/json".to_string()));
        self.req("POST", url, &h, Some(&bytes), 0)
    }
}

fn parse_json(resp: &Resp) -> Result<Value, String> {
    serde_json::from_slice::<Value>(&resp.body)
        .map_err(|_| format!("官方登录接口返回异常（HTTP {}）", resp.status))
}

fn status_str(v: &Value) -> String {
    match v.get("status") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn message_of(v: &Value) -> String {
    for key in ["message", "msg", "error"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    let st = status_str(v);
    if st.is_empty() {
        "登录失败".to_string()
    } else {
        format!("登录失败（{st}）")
    }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

// ───────── HTML 隐藏字段解析 ─────────

fn tag_attr(tag: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=\"");
    let bytes = tag.as_bytes();
    let mut idx = 0;
    while let Some(pos) = tag[idx..].find(&pat) {
        let p = idx + pos;
        if p == 0 || bytes[p - 1].is_ascii_whitespace() {
            let start = p + pat.len();
            let end = tag[start..].find('"')? + start;
            return Some(tag[start..end].to_string());
        }
        idx = p + pat.len();
    }
    None
}

fn parse_hidden_fields(html: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("<input") {
        rest = &rest[i + 6..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        rest = &rest[end..];
        if tag_attr(tag, "type").as_deref() != Some("hidden") {
            continue;
        }
        let Some(name) = tag_attr(tag, "name") else {
            continue;
        };
        let value = tag_attr(tag, "value").unwrap_or_default();
        if let Some(item) = out.iter_mut().find(|(k, _)| *k == name) {
            item.1 = value;
        } else {
            out.push((name, value));
        }
    }
    out
}

fn field_value(fields: &[(String, String)], key: &str) -> String {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

// ───────── service_ticket → Cookie ─────────

fn exchange_cookie(ticket: &str) -> Result<(String, String), String> {
    let ticket = ticket.trim();
    if ticket.is_empty() {
        return Err("官方登录未返回 service_ticket，请改用网页登录".to_string());
    }
    let mut h = Http::new();
    let api_headers = |referer: &str| {
        vec![
            ua_header(),
            ("Referer".to_string(), referer.to_string()),
            (
                "Accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
        ]
    };
    let _ = h.req("GET", "https://uop.quark.cn/", &[ua_header()], None, 3);
    let _ = h.req("GET", PAN_HOME, &api_headers(PAN_HOME), None, 3);
    let mut info_text = String::new();
    if let Ok(r) = h.req(
        "GET",
        &format!(
            "https://pan.quark.cn/account/info?st={}&lw=scan",
            pct(ticket)
        ),
        &api_headers(PAN_HOME),
        None,
        3,
    ) {
        info_text = r.text();
    }
    let _ = h.req(
        "GET",
        "https://pan.quark.cn/account/user_login_method_info?fr=pc&platform=pc",
        &api_headers(PAN_HOME),
        None,
        3,
    );
    let flush = "https://drive-pc.quark.cn/1/clouddrive/auth/pc/flush?pr=ucpro&fr=pc&uc_param_str=";
    let _ = h.req("GET", flush, &api_headers(PAN_HOME), None, 3);
    if !h.has("__puus") || !h.has("__pus") {
        let _ = h.req(
            "GET",
            &format!(
                "https://pan.quark.cn/desktop/account/login?st={}",
                pct(ticket)
            ),
            &[ua_header()],
            None,
            3,
        );
        let _ = h.req("GET", flush, &api_headers(PAN_HOME), None, 3);
    }
    if !h.has("__puus") || !h.has("__pus") {
        return Err("夸克登录换取 Cookie 失败（未拿到 __pus / __puus），请改用网页登录".to_string());
    }
    let mut uid = h.cookie("__uid").unwrap_or_default();
    if uid.is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(&info_text) {
            if let Some(data) = v.get("data") {
                for key in ["uid", "user_id", "userId", "id"] {
                    let s = data.get(key).map(value_text).unwrap_or_default();
                    if !s.is_empty() {
                        uid = s;
                        break;
                    }
                }
            }
        }
    }
    if uid.is_empty() {
        // 再查一次登录后的账号信息（带 Cookie）
        if let Ok(r) = h.req(
            "GET",
            "https://pan.quark.cn/account/info?fr=pc&platform=pc",
            &api_headers(PAN_HOME),
            None,
            3,
        ) {
            if let Ok(v) = serde_json::from_str::<Value>(&r.text()) {
                if let Some(data) = v.get("data") {
                    for key in ["uid", "user_id", "userId", "id"] {
                        let s = data.get(key).map(value_text).unwrap_or_default();
                        if !s.is_empty() {
                            uid = s;
                            break;
                        }
                    }
                }
            }
        }
    }
    if uid.is_empty() {
        uid = h.cookie("__uid").unwrap_or_default();
    }
    if uid.is_empty() {
        return Err("夸克登录缺少用户标识（__uid），请改用网页登录".to_string());
    }
    Ok((uid, h.header()))
}

// ───────── 登录会话 ─────────

struct WxState {
    uuid: String,
    /// uop `thirdparty/getAuthCode` 回调地址（已带 client_id / redirect_uri 等参数）。
    redirect: String,
}

pub struct LoginSession {
    http: Http,
    fields: Vec<(String, String)>,
    phone: String,
    token: String,
    key: String,
    captcha_data: String,
    /// 夸克 App 扫码：(request_id, token)
    qr_app: Option<(String, String)>,
    wx: Option<WxState>,
    created_at: Instant,
}

impl LoginSession {
    /// 拉取官方 uop 短信登录页，解析隐藏表单字段并保留会话 Cookie。
    pub fn start() -> Result<Self, String> {
        let mut http = Http::new();
        let headers = vec![
            ua_header(),
            (
                "Accept".to_string(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
            ),
            ("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string()),
        ];
        let resp = http.get_follow(LOGIN_PAGE, &headers, 4)?;
        if resp.status != 200 {
            return Err(format!("获取夸克登录页失败：HTTP {}", resp.status));
        }
        let html = resp.text();
        let fields = parse_hidden_fields(&html);
        if fields.is_empty() || !html.contains("login_name") {
            return Err("解析夸克登录页字段失败，请改用网页登录".to_string());
        }
        Ok(Self {
            http,
            fields,
            phone: String::new(),
            token: String::new(),
            key: String::new(),
            captcha_data: String::new(),
            qr_app: None,
            wx: None,
            created_at: Instant::now(),
        })
    }

    /// 不依赖短信登录页的轻量会话（扫码 / 微信扫码用）。
    pub fn bare() -> Self {
        Self {
            http: Http::new(),
            fields: Vec::new(),
            phone: String::new(),
            token: String::new(),
            key: String::new(),
            captcha_data: String::new(),
            qr_app: None,
            wx: None,
            created_at: Instant::now(),
        }
    }

    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// 短信接口表单：官方登录页隐藏字段 + 账号/验证码 + 验证码 2.0 结果。
    fn sms_form(&self, phone: &str, sms_code: Option<&str>) -> Vec<(String, String)> {
        let mut form = self.fields.clone();
        let mut set = |k: &str, v: &str| {
            if let Some(item) = form.iter_mut().find(|(name, _)| name == k) {
                item.1 = v.to_string();
            } else {
                form.push((k.to_string(), v.to_string()));
            }
        };
        set("login_name", phone);
        if let Some(code) = sms_code {
            set("sms_code", code);
        }
        set("token", &self.token);
        set("key", &self.key);
        set("captcha_data", &self.captcha_data);
        set("nvc_data", &self.captcha_data);
        if field_value(&self.fields, "display").is_empty() {
            set("display", "pc");
        }
        if field_value(&self.fields, "client_id").is_empty() {
            set("client_id", CLIENT_ID);
        }
        form
    }

    fn sms_headers(&self, referer: &str) -> Vec<(String, String)> {
        vec![
            ua_header(),
            (
                "Accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
            ("Origin".to_string(), "https://uop.quark.cn".to_string()),
            ("Referer".to_string(), referer.to_string()),
            (
                "X-Requested-With".to_string(),
                "XMLHttpRequest".to_string(),
            ),
        ]
    }

    /// 解析发送验证码结果；风控要求滑块时把 token/key 存进会话并返回 captcha 状态。
    fn sms_send_result(&mut self, resp: &Resp) -> Result<Value, String> {
        let v = parse_json(resp)?;
        let st = status_str(&v);
        let msg = message_of(&v);
        if st == "2000000" {
            return Ok(json!({
                "status": "ok",
                "message": "验证码已发送，请查收短信"
            }));
        }
        if st == "3000000" {
            return Ok(json!({
                "status": "redirect",
                "message": msg
            }));
        }
        // 风控：阿里云验证码 2.0（滑块）——官方返回 data.token / data.key
        let data = v.get("data").cloned().unwrap_or(Value::Null);
        if data.get("token").and_then(Value::as_str).is_some()
            || data.get("key").and_then(Value::as_str).is_some()
            || st == "20180001"
        {
            let token = value_text(data.get("token").unwrap_or(&Value::Null));
            let key = value_text(data.get("key").unwrap_or(&Value::Null));
            if !token.is_empty() {
                self.token = token;
            }
            if !key.is_empty() {
                self.key = key;
            }
            return Ok(json!({
                "status": "captcha",
                "message": if msg.is_empty() || msg.starts_with("登录失败") { "请完成滑块安全验证".to_string() } else { msg },
            }));
        }
        // 图形验证码
        let image = data
            .get("captchaImage")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !image.is_empty() {
            return Ok(json!({
                "status": "image_captcha",
                "message": msg,
                "captcha_id": value_text(data.get("captchaId").unwrap_or(&Value::Null)),
                "image": format!("data:image/png;base64,{image}"),
            }));
        }
        Err(if msg == "登录失败" {
            "发送验证码失败，请稍后再试".to_string()
        } else {
            msg
        })
    }

    /// 发送短信验证码（首次）。`phone` 不合规直接报错。
    pub fn sms_send(&mut self, phone: &str) -> Result<Value, String> {
        let phone = phone.trim();
        if phone.is_empty() {
            return Err("请先输入手机号".to_string());
        }
        let digits_ok = phone.len() == 11
            && phone.starts_with('1')
            && phone.chars().all(|c| c.is_ascii_digit());
        if !digits_ok {
            return Err("请输入正确的 11 位手机号".to_string());
        }
        self.phone = phone.to_string();
        self.token.clear();
        self.key.clear();
        self.captcha_data.clear();
        let form = self.sms_form(phone, None);
        let url = format!("{CAS}custom/login/sendSmsCode?custom_login_type=mobile");
        let resp = self
            .http
            .post_form(&url, &form, &self.sms_headers(LOGIN_PAGE))?;
        self.sms_send_result(&resp)
    }

    /// 滑块验证通过后重发短信验证码：带上 `captchaVerifyParam` 与风控下发的 token/key。
    pub fn sms_send_with_captcha(&mut self, captcha: &str) -> Result<Value, String> {
        let captcha = captcha.trim();
        if self.phone.is_empty() {
            return Err("请先填写手机号并点击「获取验证码」".to_string());
        }
        if captcha.is_empty() {
            return Err("安全验证结果为空，请重试".to_string());
        }
        self.captcha_data = captcha.to_string();
        let form = self.sms_form(&self.phone.clone(), None);
        let url = format!("{CAS}custom/login/sendSmsCode?custom_login_type=mobile");
        let resp = self
            .http
            .post_form(&url, &form, &self.sms_headers(LOGIN_PAGE))?;
        self.sms_send_result(&resp)
    }

    /// 提交短信验证码登录；成功后换取 Cookie。
    pub fn sms_login(&mut self, phone: &str, code: &str) -> Result<Value, String> {
        let phone = phone.trim();
        let code = code.trim();
        if phone.is_empty() {
            return Err("请先输入手机号".to_string());
        }
        if code.is_empty() {
            return Err("请输入短信验证码".to_string());
        }
        if self.phone.is_empty() {
            return Err("请先点击「获取验证码」".to_string());
        }
        let form = self.sms_form(phone, Some(code));
        let url = format!("{CAS}custom/login/commit?custom_login_type=mobile");
        let resp = self
            .http
            .post_form(&url, &form, &self.sms_headers(LOGIN_PAGE))?;
        let v = parse_json(&resp)?;
        let st = status_str(&v);
        if st == "20000" || st == "2e4" {
            let ticket = match v.get("data") {
                Some(Value::String(s)) => s.clone(),
                Some(obj) => value_text(
                    obj.get("service_ticket")
                        .or_else(|| obj.get("st"))
                        .unwrap_or(&Value::Null),
                ),
                None => String::new(),
            };
            let (uid, cookie) = exchange_cookie(&ticket)?;
            return Ok(json!({
                "status": "cookies",
                "uid": uid,
                "cookie": cookie
            }));
        }
        let msg = message_of(&v);
        Err(if msg.starts_with("登录失败") {
            "验证码错误或已过期，请重新获取".to_string()
        } else {
            msg
        })
    }

    // ───────── 夸克 App 扫码 ─────────

    fn uuid_like() -> String {
        use rand::RngCore;
        let mut b = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut b);
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }

    /// 申请夸克 App 登录二维码（本地生成 SVG data URL）。
    pub fn qr_start(&mut self) -> Result<String, String> {
        let rid = Self::uuid_like();
        let url = format!(
            "https://uop.quark.cn/cas/ajax/getTokenForQrcodeLogin?client_id={CLIENT_ID}&v=1.2&request_id={rid}"
        );
        let headers = vec![
            ua_header(),
            ("Referer".to_string(), PAN_HOME.to_string()),
            (
                "Accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
        ];
        let resp = self.http.get(&url, &headers)?;
        let v = parse_json(&resp)?;
        if status_str(&v) != "2000000" {
            return Err(message_of(&v));
        }
        let token = v
            .get("data")
            .and_then(|d| d.get("members"))
            .and_then(|m| m.get("token"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err("官方未返回有效扫码令牌，请重试".to_string());
        }
        self.qr_app = Some((rid, token.clone()));
        let content = format!(
            "https://su.quark.cn/4_eMHBJ?token={token}&client_id={CLIENT_ID}&ssb=weblogin&uc_param_str=&uc_biz_str=S:custom|OPT:SAREA@0|OPT:IMMERSIVE@1|OPT:BACK_BTN_STYLE@0"
        );
        qr_svg_data_url(&content)
    }

    /// 轮询夸克 App 扫码状态；确认后换 Cookie。
    pub fn qr_poll(&mut self) -> Result<Value, String> {
        let Some((rid, token)) = self.qr_app.clone() else {
            return Ok(json!({ "status": "expired", "message": "二维码会话已失效，请重新获取" }));
        };
        let url = format!(
            "https://uop.quark.cn/cas/ajax/getServiceTicketByQrcodeToken?client_id={CLIENT_ID}&v=1.2&request_id={rid}&token={token}"
        );
        let headers = vec![
            ua_header(),
            ("Referer".to_string(), PAN_HOME.to_string()),
            (
                "Accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
        ];
        let resp = self.http.get(&url, &headers)?;
        let v = parse_json(&resp)?;
        let st = status_str(&v);
        let msg = message_of(&v);
        if st == "2000000" {
            let ticket = v
                .get("data")
                .and_then(|d| d.get("members"))
                .and_then(|m| m.get("service_ticket"))
                .map(value_text)
                .unwrap_or_default();
            self.qr_app = None;
            let (uid, cookie) = exchange_cookie(&ticket)?;
            return Ok(json!({
                "status": "confirmed",
                "uid": uid,
                "cookie": cookie
            }));
        }
        if msg.contains("过期") || msg.contains("失效") || msg.to_lowercase().contains("expire") {
            self.qr_app = None;
            return Ok(json!({ "status": "expired", "message": "二维码已过期，请重新获取" }));
        }
        if msg.contains("扫描") || msg.contains("扫码") || msg.contains("已扫") {
            return Ok(json!({
                "status": "scanned",
                "message": "已扫码，请在夸克 App 中确认登录"
            }));
        }
        // 50004001 "Query result is empty" 等均视为尚未扫码
        Ok(json!({ "status": "waiting", "message": "请用夸克 App 扫码" }))
    }

    // ───────── 微信扫码 ─────────

    /// 申请微信扫码登录二维码：返回官方微信二维码图片（data:image/jpeg;base64,...）。
    pub fn wechat_start(&mut self) -> Result<String, String> {
        // 先访问 pan 的微信登录页拿 ctoken 等 Cookie（后面 third_party_info 需要 X-Csrf-Token）
        let _ = self.http.req(
            "GET",
            WX_REDIRECT,
            &[ua_header(), ("Referer".to_string(), PAN_HOME.to_string())],
            None,
            3,
        );
        let t = now_ms();
        let redirect = format!(
            "https://uop.quark.cn/cas/thirdparty/getAuthCode?client_id={CLIENT_ID}&display=pc&change_uid=0&t={t}&third_party_name=wechat&la=zh&redirect_uri={}",
            pct(WX_REDIRECT)
        );
        let qr_url = format!(
            "https://open.weixin.qq.com/connect/qrconnect?login_type=jssdk&self_redirect=true&appid={WX_APPID}&scope=snsapi_login&fast_login=0&redirect_uri={}",
            pct(&redirect)
        );
        let headers = vec![
            ua_header(),
            ("Referer".to_string(), PAN_HOME.to_string()),
        ];
        let resp = self.http.get(&qr_url, &headers)?;
        if resp.status != 200 {
            return Err(format!("获取微信登录二维码失败：HTTP {}", resp.status));
        }
        let html = resp.text();
        let uuid = extract_wx_uuid(&html).ok_or("未能从微信登录页解析二维码标识")?;
        let img = self.http.get(
            &format!("https://open.weixin.qq.com/connect/qrcode/{uuid}"),
            &[
                ua_header(),
                (
                    "Referer".to_string(),
                    "https://open.weixin.qq.com/".to_string(),
                ),
            ],
        )?;
        if img.status != 200 || img.body.is_empty() {
            return Err(format!("获取微信二维码图片失败：HTTP {}", img.status));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&img.body);
        self.wx = Some(WxState { uuid, redirect });
        Ok(format!("data:image/jpeg;base64,{b64}"))
    }

    /// 轮询微信扫码状态（微信长轮询约 15 秒返回一次）；确认后换 Cookie。
    pub fn wechat_poll(&mut self) -> Result<Value, String> {
        let Some(wx) = self.wx.take() else {
            return Ok(json!({ "status": "expired", "message": "微信登录会话已失效，请重新获取二维码" }));
        };
        let url = format!(
            "https://lp.open.weixin.qq.com/connect/l/qrconnect?uuid={}&_={}",
            wx.uuid,
            now_ms()
        );
        let headers = vec![
            ua_header(),
            (
                "Referer".to_string(),
                "https://open.weixin.qq.com/".to_string(),
            ),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        let resp = match self.http.get(&url, &headers) {
            Ok(r) => r,
            Err(e) => {
                // 网络抖动：保留会话，下轮继续轮询
                self.wx = Some(wx);
                return Ok(json!({ "status": "waiting", "message": format!("等待微信扫码（{e}）") }));
            }
        };
        let text = resp.text();
        let errcode = extract_wx_errcode(&text);
        match errcode {
            405 => {
                let wx_code = extract_wx_code(&text);
                if wx_code.is_empty() {
                    return Ok(json!({ "status": "expired", "message": "微信登录未返回授权码，请重新获取二维码" }));
                }
                let (uid, cookie) = self.wechat_complete(&wx.redirect, &wx_code)?;
                Ok(json!({
                    "status": "confirmed",
                    "uid": uid,
                    "cookie": cookie
                }))
            }
            404 => {
                self.wx = Some(wx);
                Ok(json!({
                    "status": "scanned",
                    "message": "已扫码，请在微信中确认登录"
                }))
            }
            403 => Ok(json!({
                "status": "expired",
                "message": "已取消微信登录，请重新获取二维码"
            })),
            402 => Ok(json!({
                "status": "expired",
                "message": "微信二维码已过期，请重新获取"
            })),
            _ => {
                self.wx = Some(wx);
                Ok(json!({
                    "status": "waiting",
                    "message": "请使用微信扫码并在手机上确认"
                }))
            }
        }
    }

    fn wechat_complete(&mut self, redirect: &str, wx_code: &str) -> Result<(String, String), String> {
        // 模拟微信回调：uop getAuthCode 验证 code 后 302 回 pan.quark.cn/wechat_qrcode?code=<uop_code>
        let url = format!("{redirect}&code={}&state=", pct(wx_code));
        let resp = self.http.req(
            "GET",
            &url,
            &[
                ua_header(),
                (
                    "Referer".to_string(),
                    "https://open.weixin.qq.com/".to_string(),
                ),
            ],
            None,
            6,
        )?;
        let uop_code = query_param(&resp.final_url, "code").unwrap_or_default();
        if uop_code.is_empty() || uop_code == "null" {
            return Err("微信登录回调失败（未拿到授权码），请改用网页登录".to_string());
        }
        let csrf = self.http.cookie("ctoken").unwrap_or_default();
        let body = json!({
            "third_party_token": uop_code,
            "third_party_name": "wechat",
            "need_bind_mobile": true,
            "token_type": 2,
            "client_id": CLIENT_ID,
        });
        let headers = vec![
            ua_header(),
            ("Referer".to_string(), WX_REDIRECT.to_string()),
            ("Origin".to_string(), "https://pan.quark.cn".to_string()),
            ("X-Csrf-Token".to_string(), csrf),
            (
                "Accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
        ];
        let resp = self.http.post_json(
            "https://pan.quark.cn/account/third_party_info?pr=ucpro",
            &body,
            &headers,
        )?;
        let v = parse_json(&resp)?;
        if v.get("success").and_then(Value::as_bool) == Some(true) {
            let ticket = v
                .get("data")
                .and_then(|d| d.get("service_ticket"))
                .map(value_text)
                .unwrap_or_default();
            if ticket.is_empty() {
                return Err("微信登录未返回 service_ticket，请改用网页登录".to_string());
            }
            return exchange_cookie(&ticket);
        }
        let code = v.get("code").map(value_text).unwrap_or_default();
        let msg = v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if code == "50022" {
            return Err("该微信账号尚未绑定夸克手机号，请改用网页登录完成绑定".to_string());
        }
        Err(if msg.is_empty() {
            format!("微信登录失败（{code}）")
        } else {
            format!("微信登录失败：{msg}")
        })
    }
}

fn extract_wx_uuid(html: &str) -> Option<String> {
    // 二维码图片地址：/connect/qrcode/<uuid>
    if let Some(i) = html.find("/connect/qrcode/") {
        let rest = &html[i + "/connect/qrcode/".len()..];
        let uuid: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !uuid.is_empty() {
            return Some(uuid);
        }
    }
    // 兜底：脚本里的 uuid 变量
    let key = "uuid=";
    if let Some(i) = html.find(key) {
        let rest = &html[i + key.len()..];
        let uuid: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !uuid.is_empty() {
            return Some(uuid);
        }
    }
    None
}

fn extract_wx_errcode(text: &str) -> i32 {
    let key = "wx_errcode=";
    let Some(i) = text.find(key) else {
        return -1;
    };
    let rest = &text[i + key.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().unwrap_or(-1)
}

fn extract_wx_code(text: &str) -> String {
    let key = "wx_code='";
    let Some(i) = text.find(key) else {
        return String::new();
    };
    let rest = &text[i + key.len()..];
    match rest.find('\'') {
        Some(end) => rest[..end].to_string(),
        None => String::new(),
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(urldecode(v));
            }
        }
    }
    None
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 把二维码文本渲染成本地生成的 SVG（data URL），不依赖任何在线二维码服务。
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
