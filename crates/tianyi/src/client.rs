// 天翼云盘个人云（网页/PC 接口）客户端，参考 AList 189pc 驱动实现。
// 非官方接口：可能随天翼云盘更新而失效。
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aes::Aes128;
use base64::Engine;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use serde_json::Value;
use sha1::Sha1;
use url::Url;

use fsc_plugin::{capability, Backend, Entry, EntryKind, QuotaResult, ReadError, Upload, UploadControl};

const APP_ID: &str = "9317140619";
const CLIENT_TYPE: &str = "10020";
const VERSION: &str = "7.2.4.0";
const ACCOUNT_TYPE: &str = "02";
const WEB_URL: &str = "https://cloud.189.cn";
const AUTH_URL: &str = "https://open.e.189.cn";
const API_URL: &str = "https://api.cloud.189.cn";
const UPLOAD_URL: &str = "https://upload.cloud.189.cn";
const RETURN_URL: &str = "https://m.cloud.189.cn/zhuanti/2020/loginErrorPc/index.html";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const ROOT_ID: &str = "-11";

type HmacSha1 = Hmac<Sha1>;

#[derive(Clone, Default)]
struct Session {
    session_key: String,
    session_secret: String,
    access_token: String,
    refresh_token: String,
}

#[derive(Clone)]
struct PendingLogin {
    base: BaseLogin,
    rsa_user: String,
    rsa_pass: String,
}

/// 已点击“获取验证码”后的短信登录上下文：复用同一登录页会话/公钥，等用户填验证码提交。
#[derive(Clone)]
struct SmsPending {
    base: BaseLogin,
    pub_key: String,
    pre: String,
    rsa_phone: String,
}

#[derive(Clone)]
struct QrPending {
    base: BaseLogin,
    uuid: String,
    encry_uuid: String,
}

#[derive(Clone)]
struct BaseLogin {
    referer: String,
    lt: String,
    req_id: String,
    param_id: String,
    captcha_token: String,
    user_finger: String,
}

struct HttpResponse {
    status: u16,
    #[allow(dead_code)]
    location: Option<String>,
    final_url: String,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Item {
    id: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: i64,
}

/// 一条 Cookie：按域名和路径匹配后发送，避免把别的域的同名 Cookie 顶掉。
#[derive(Clone)]
struct Cookie {
    name: String,
    value: String,
    /// 小写、不带前导点。host_only 为真时只发给完全相同的域名。
    domain: String,
    host_only: bool,
    path: String,
}

/// 目录列表缓存有效期：对账刚列过目录后，随后的 stat/open_read/read_range 解析直接复用同一份列表。
const LIST_TTL: Duration = Duration::from_secs(10);

pub struct Client {
    agent: ureq::Agent,
    cookies: Mutex<Vec<Cookie>>,
    session: Mutex<Option<Session>>,
    username: String,
    password: String,
    user_finger: String,
    folders: Mutex<HashMap<String, String>>,
    links: Mutex<HashMap<String, (String, Instant)>>,
    ids: Mutex<HashMap<String, (String, u64)>>,
    /// folderId → (抓取时间, 子项列表)：短 TTL 缓存，写操作/按目录失效会清掉
    list_cache: Mutex<HashMap<String, (Instant, Vec<Item>)>>,
    pending: Mutex<Option<PendingLogin>>,
    sms: Mutex<Option<SmsPending>>,
    qr: Mutex<Option<QrPending>>,
    tokens: Mutex<(String, String)>,
}

impl Client {
    pub fn new(username: &str, password: &str) -> Self {
        let tokens = load_tokens(username.trim());
        let mut builder = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(60));
        #[cfg(feature = "tls-native")]
        {
            let tls = native_tls::TlsConnector::new().expect("TLS init");
            builder = builder.tls_connector(Arc::new(tls));
        }
        let agent = builder.build();
        Self {
            agent,
            cookies: Mutex::new(Vec::new()),
            session: Mutex::new(None),
            username: username.to_string(),
            password: password.to_string(),
            user_finger: format!("{}", rand::random::<u64>() % 9_000_000_000 + 1_000_000_000),
            folders: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
            ids: Mutex::new(HashMap::new()),
            list_cache: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            sms: Mutex::new(None),
            qr: Mutex::new(None),
            tokens: Mutex::new(tokens),
        }
    }

    // ---------- HTTP 基础 ----------

    fn cookie_header(&self, url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let request_path = parsed.path().to_string();
        let jar = self.cookies.lock().unwrap();
        let parts: Vec<String> = jar
            .iter()
            .filter(|cookie| {
                let domain_ok = host == cookie.domain
                    || (!cookie.host_only
                        && host.len() > cookie.domain.len()
                        && host.ends_with(&cookie.domain)
                        && host.as_bytes()[host.len() - cookie.domain.len() - 1] == b'.');
                let path_ok = cookie.path == "/"
                    || request_path == cookie.path
                    || (request_path.starts_with(&cookie.path)
                        && (cookie.path.ends_with('/')
                            || request_path.as_bytes().get(cookie.path.len()) == Some(&b'/')));
                domain_ok && path_ok
            })
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    /// 按请求地址解析 Set-Cookie 的 Domain/Path；不写 Domain 的只发给当前主机。
    fn store_cookies(&self, request_url: &str, resp: &ureq::Response) {
        let Some(req_url) = Url::parse(request_url).ok() else {
            return;
        };
        let Some(req_host) = req_url.host_str().map(|h| h.to_ascii_lowercase()) else {
            return;
        };
        let req_path = req_url.path().to_string();
        let default_path = match req_path.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(index) => req_path[..index].to_string(),
        };
        let mut jar = self.cookies.lock().unwrap();
        for raw in resp.all("set-cookie") {
            let mut pieces = raw.split(';');
            let Some(pair) = pieces.next() else { continue };
            let Some((k, v)) = pair.split_once('=') else { continue };
            let name = k.trim().to_string();
            let value = v.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let mut domain = req_host.clone();
            let mut host_only = true;
            let mut path = default_path.clone();
            for attr in pieces {
                let attr = attr.trim();
                let Some((attr_key, attr_value)) = attr.split_once('=') else {
                    continue;
                };
                match attr_key.trim().to_ascii_lowercase().as_str() {
                    "domain" => {
                        let d = attr_value.trim().trim_start_matches('.').to_ascii_lowercase();
                        if !d.is_empty() {
                            domain = d;
                            host_only = false;
                        }
                    }
                    "path" => {
                        let p = attr_value.trim();
                        if p.starts_with('/') {
                            path = p.to_string();
                        }
                    }
                    _ => {}
                }
            }
            jar.retain(|c| {
                !(c.name == name && c.domain == domain && c.path == path)
            });
            jar.push(Cookie {
                name,
                value,
                domain,
                host_only,
                path,
            });
        }
    }

    fn send_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        follow: bool,
    ) -> Result<HttpResponse, String> {
        let mut current = url.to_string();
        let mut current_method = method.to_string();
        let mut current_body = body.map(|b| b.to_vec());
        let has_user_agent = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
        for _ in 0..8 {
            let mut req = self.agent.request(&current_method, &current);
            // 所有请求都带浏览器 UA：登录链路（needcaptcha / picCaptcha / loginSubmit）缺 UA
            // 会被风控当成脚本客户端，返回空图或空页。
            if !has_user_agent {
                req = req.set("User-Agent", UA);
            }
            if let Some(cookie) = self.cookie_header(&current) {
                req = req.set("Cookie", &cookie);
            }
            for (k, v) in headers {
                req = req.set(k, v);
            }
            let result = match &current_body {
                Some(bytes) => req.send_bytes(bytes),
                None if current_method == "GET" || current_method == "HEAD" => req.call(),
                None => req.send_bytes(&[]),
            };
            let resp = match result {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(ureq::Error::Transport(e)) => {
                    return Err(format!("网络错误：{e}"));
                }
            };
            self.store_cookies(&current, &resp);
            let status = resp.status();
            let location = resp.header("location").map(|s| s.to_string());
            let final_url = resp.get_url().to_string();
            let body = if current_method == "HEAD" {
                Vec::new()
            } else {
                let mut buf = Vec::new();
                resp.into_reader()
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("读取应答失败：{e}"))?;
                buf
            };
            if follow && matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = location {
                    let next = Url::parse(&final_url)
                        .and_then(|base| base.join(&loc))
                        .map(|u| u.to_string())
                        .unwrap_or(loc);
                    current = next;
                    if status == 303 {
                        current_method = "GET".to_string();
                        current_body = None;
                    }
                    continue;
                }
            }
            return Ok(HttpResponse {
                status,
                location,
                final_url,
                body,
            });
        }
        Err("重定向次数过多".to_string())
    }

    fn post_form(&self, url: &str, headers: &[(String, String)], form: &[(&str, String)]) -> Result<HttpResponse, String> {
        let body = encode_pairs(form);
        let mut h = headers.to_vec();
        h.push(("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string()));
        self.send_raw("POST", url, &h, Some(body.as_bytes()), false)
    }

    fn get_plain(&self, url: &str, headers: &[(String, String)]) -> Result<HttpResponse, String> {
        self.send_raw("GET", url, headers, None, false)
    }

    // ---------- 登录与会话 ----------

    fn login_headers(&self, base: &BaseLogin) -> Vec<(String, String)> {
        vec![
            ("REQID".to_string(), base.req_id.clone()),
            ("lt".to_string(), base.lt.clone()),
            ("Referer".to_string(), base.referer.clone()),
            ("user-finger".to_string(), base.user_finger.clone()),
        ]
    }

    fn init_base_params(&self) -> Result<BaseLogin, String> {
        // 每次登录流程都从干净的 Cookie 开始，和浏览器打开新登录页一致，避免旧会话
        // 的 JSESSIONID 之类的 Cookie 干扰 open.e.189.cn 的验证码会话。
        self.cookies.lock().unwrap().clear();
        let url = add_query(
            &format!("{WEB_URL}/api/portal/unifyLoginForPC.action"),
            &[
                ("appId", APP_ID.to_string()),
                ("clientType", CLIENT_TYPE.to_string()),
                ("returnURL", RETURN_URL.to_string()),
                ("timeStamp", now_millis().to_string()),
            ],
        );
        let headers = vec![("User-Agent".to_string(), UA.to_string())];
        let resp = self.send_raw("GET", &url, &headers, None, true)?;
        if resp.status >= 400 {
            return Err(format!("打开登录页失败：HTTP {}", resp.status));
        }
        let final_url = resp.final_url.clone();
        let body = String::from_utf8_lossy(&resp.body);
        let mut base = BaseLogin {
            referer: final_url.clone(),
            lt: String::new(),
            req_id: String::new(),
            param_id: String::new(),
            captcha_token: String::new(),
            user_finger: self.user_finger.clone(),
        };
        // 最终 URL 可能带 lt / reqId。
        if let Ok(u) = Url::parse(&final_url) {
            for (k, v) in u.query_pairs() {
                match k.as_ref() {
                    "lt" => base.lt = v.to_string(),
                    "reqId" => base.req_id = v.to_string(),
                    _ => {}
                }
            }
        }
        if base.lt.is_empty() || base.req_id.is_empty() {
            base.lt = extract_attr(&body, "lt").unwrap_or_default();
            base.req_id = extract_attr(&body, "reqId").unwrap_or_default();
            base.param_id = extract_attr(&body, "paramId").unwrap_or_default();
            base.captcha_token = extract_quoted_value(&body, "captchaToken").unwrap_or_default();
            if base.lt.is_empty() || base.req_id.is_empty() || base.param_id.is_empty() {
                return Err("登录页缺少 lt / reqId / paramId，接口可能已变化".to_string());
            }
            return Ok(base);
        }
        let conf = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/appConf.do"),
            &self.login_headers(&base),
            &[
                ("version", "2.0".to_string()),
                ("appKey", APP_ID.to_string()),
            ],
        )?;
        let v: Value = serde_json::from_slice(&conf.body).map_err(|e| format!("登录配置解析失败：{e}"))?;
        let result = value_str(v.get("result"));
        let param_id = v
            .pointer("/data/paramId")
            .map(val_str)
            .unwrap_or_default();
        if (!result.is_empty() && result != "0") || param_id.is_empty() {
            return Err("获取登录 paramId 失败".to_string());
        }
        base.param_id = param_id;
        if base.captcha_token.is_empty() {
            base.captcha_token = extract_quoted_value(&body, "captchaToken").unwrap_or_default();
        }
        Ok(base)
    }

    fn rsa_encrypt(pub_key: &str, data: &str) -> Result<String, String> {
        let wrapped: String = pub_key
            .as_bytes()
            .chunks(64)
            .map(|c| String::from_utf8_lossy(c).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let pem = format!("-----BEGIN PUBLIC KEY-----\n{wrapped}\n-----END PUBLIC KEY-----");
        let key = RsaPublicKey::from_public_key_pem(&pem)
            .map_err(|e| format!("解析登录公钥失败：{e}"))?;
        let enc = key
            .encrypt(&mut rand::thread_rng(), Pkcs1v15Encrypt, data.as_bytes())
            .map_err(|e| format!("加密登录信息失败：{e}"))?;
        // 官方登录页的 JSEncrypt 输出小写十六进制，前缀取自 encryptConf 的 pre（如 {NRP}）。
        // 注意必须是**小写**：大写十六进制会被服务端当成无效手机号/密码。
        Ok(hex::encode(enc))
    }

    fn start_login_challenge(&self) -> Result<PendingLogin, String> {
        if self.username.is_empty() || self.password.is_empty() {
            return Err("请填写天翼云盘账号和密码".to_string());
        }
        let base = self.init_base_params()?;
        let conf = self.post_form(
            &format!("{AUTH_URL}/api/logbox/config/encryptConf.do"),
            &[],
            &[("appId", APP_ID.to_string())],
        )?;
        let cv: Value = serde_json::from_slice(&conf.body).map_err(|e| format!("加密配置解析失败：{e}"))?;
        let pub_key = cv.pointer("/data/pubKey").map(val_str).unwrap_or_default();
        let pre = cv.pointer("/data/pre").map(val_str).unwrap_or_default();
        if pub_key.is_empty() {
            return Err("登录接口未返回公钥".to_string());
        }
        let rsa_user = format!("{pre}{}", Self::rsa_encrypt(&pub_key, &self.username)?);
        let rsa_pass = format!("{pre}{}", Self::rsa_encrypt(&pub_key, &self.password)?);

        let cap = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/needcaptcha.do"),
            &self.login_headers(&base),
            &[
                ("appKey", APP_ID.to_string()),
                ("accountType", ACCOUNT_TYPE.to_string()),
                ("userName", rsa_user.clone()),
            ],
        )?;
        if String::from_utf8_lossy(&cap.body).trim() == "0" {
            return Ok(PendingLogin {
                base,
                rsa_user,
                rsa_pass,
            });
        }
        let pending = PendingLogin {
            base: base.clone(),
            rsa_user,
            rsa_pass,
        };
        *self.pending.lock().unwrap() = Some(pending);
        // 拉取图形验证码：浏览器同款图片请求头，空响应重试一次（有时是风控瞬时返回空）。
        let fetch_captcha = || -> Result<HttpResponse, String> {
            let img_url = add_query(
                &format!("{AUTH_URL}/api/logbox/oauth2/picCaptcha.do"),
                &[
                    ("token", base.captcha_token.clone()),
                    ("REQID", base.req_id.clone()),
                    ("rnd", now_millis().to_string()),
                ],
            );
            let mut headers = self.login_headers(&base);
            headers.push((
                "Accept".to_string(),
                "image/avif,image/webp,image/apng,image/*,*/*;q=0.8".to_string(),
            ));
            headers.push(("Sec-Fetch-Dest".to_string(), "image".to_string()));
            headers.push(("Sec-Fetch-Mode".to_string(), "no-cors".to_string()));
            headers.push(("Sec-Fetch-Site".to_string(), "same-origin".to_string()));
            self.get_plain(&img_url, &headers)
        };
        let mut img = fetch_captcha()?;
        if img.body.len() < 20 {
            std::thread::sleep(Duration::from_millis(350));
            img = fetch_captcha()?;
        }
        if img.body.len() < 20 {
            return Err(format!(
                "验证码图片获取失败：HTTP {} len={}（天翼网页登录可能已改为滑块/短信验证，可改用“扫码登录”）",
                img.status,
                img.body.len()
            ));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&img.body);
        Err(format!("CAPTCHA:{b64}"))
    }

    fn submit_login(&self, pending: &PendingLogin, captcha: &str) -> Result<String, String> {
        let login = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/loginSubmit.do"),
            &self.login_headers(&pending.base),
            &[
                ("version", "v2.0".to_string()),
                ("apToken", String::new()),
                ("pageKey", "normal".to_string()),
                ("epd", pending.rsa_pass.clone()),
                ("appKey", APP_ID.to_string()),
                ("accountType", ACCOUNT_TYPE.to_string()),
                ("userName", pending.rsa_user.clone()),
                ("password", pending.rsa_pass.clone()),
                ("validateCode", captcha.to_string()),
                ("captchaToken", pending.base.captcha_token.clone()),
                ("returnUrl", RETURN_URL.to_string()),
                ("dynamicCheck", "FALSE".to_string()),
                ("clientType", CLIENT_TYPE.to_string()),
                ("cb_SaveName", "1".to_string()),
                ("isOauth2", "false".to_string()),
                ("state", String::new()),
                ("paramId", pending.base.param_id.clone()),
            ],
        )?;
        let lv: Value = serde_json::from_slice(&login.body).map_err(|e| format!("登录应答解析失败：{e}"))?;
        let to_url = lv.get("toUrl").map(val_str).unwrap_or_default();
        if to_url.is_empty() {
            let msg = lv.get("msg").map(val_str).unwrap_or_default();
            return Err(format!("登录失败：{msg}"));
        }
        Ok(to_url)
    }

    fn login_password(&self, captcha: &str) -> Result<Session, String> {
        let taken = self.pending.lock().unwrap().take();
        let pending = match (taken, captcha.is_empty()) {
            (Some(p), false) => p,
            _ => self.start_login_challenge()?,
        };
        let to_url = match self.submit_login(&pending, captcha) {
            Ok(url) => url,
            Err(e) => {
                // 失败后重新拿一张验证码，直接返回给界面显示。
                return match self.start_login_challenge() {
                    Err(next) => Err(next),
                    Ok(_) => Err(e),
                };
            }
        };
        self.exchange_session(&to_url)
    }
    fn exchange_session(&self, redirect: &str) -> Result<Session, String> {
        let mut url = add_query(
            &format!("{API_URL}/getSessionForPC.action"),
            &client_suffix(),
        );
        url = add_query(
            &url,
            &[
                ("returnType", "JSON".to_string()),
                ("redirectURL", redirect.to_string()),
            ],
        );
        let headers = vec![("X-Request-ID".to_string(), uuid_v4())];
        let resp = self.send_raw("POST", &url, &headers, Some(&[]), false)?;
        self.parse_session(&resp.body)
    }

    fn parse_session(&self, body: &[u8]) -> Result<Session, String> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("会话应答解析失败：{e}"))?;
        let res_code = value_str(v.get("res_code"));
        if !res_code.is_empty() && res_code != "0" {
            let msg = v.get("res_message").map(val_str).unwrap_or_default();
            return Err(format!("获取会话失败：{res_code} {msg}"));
        }
        let session = Session {
            session_key: v.get("sessionKey").map(val_str).unwrap_or_default(),
            session_secret: v.get("sessionSecret").map(val_str).unwrap_or_default(),
            access_token: v.get("accessToken").map(val_str).unwrap_or_default(),
            refresh_token: v.get("refreshToken").map(val_str).unwrap_or_default(),
        };
        if session.session_key.is_empty() || session.session_secret.len() < 16 {
            return Err("会话缺少 sessionKey / sessionSecret".to_string());
        }
        save_tokens(&self.username, &session);
        Ok(session)
    }

    fn restore_session(&self) -> Result<Session, String> {
        let old = match self.session.lock().unwrap().clone() {
            Some(s) => s,
            None => {
                let (a, r) = self.tokens.lock().unwrap().clone();
                Session { access_token: a, refresh_token: r, ..Session::default() }
            }
        };
        if old.access_token.is_empty() && old.refresh_token.is_empty() {
            return Err("没有可恢复的会话".to_string());
        }
        if !old.access_token.is_empty() {
            let url = add_query(
                &add_query(&format!("{API_URL}/getSessionForPC.action"), &client_suffix()),
                &[
                    ("returnType", "JSON".to_string()),
                    ("accessToken", old.access_token.clone()),
                    ("appId", APP_ID.to_string()),
                ],
            );
            let headers = vec![("X-Request-ID".to_string(), uuid_v4())];
            if let Ok(resp) = self.get_plain(&url, &headers) {
                if let Ok(mut s) = self.parse_session(&resp.body) {
                    if s.access_token.is_empty() {
                        s.access_token = old.access_token.clone();
                    }
                    if s.refresh_token.is_empty() {
                        s.refresh_token = old.refresh_token.clone();
                    }
                    return Ok(s);
                }
            }
        }
        if !old.refresh_token.is_empty() {
            let resp = self.post_form(
                &format!("{AUTH_URL}/api/oauth2/refreshToken.do"),
                &[],
                &[
                    ("clientId", APP_ID.to_string()),
                    ("refreshToken", old.refresh_token.clone()),
                    ("grantType", "refresh_token".to_string()),
                    ("format", "json".to_string()),
                ],
            )?;
            let v: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let result = value_str(v.get("result"));
            let access = v.get("accessToken").map(val_str).unwrap_or_default();
            if (result.is_empty() || result == "0") && !access.is_empty() {
                let refresh = {
                    let r = v.get("refreshToken").map(val_str).unwrap_or_default();
                    if r.is_empty() { old.refresh_token.clone() } else { r }
                };
                let url = add_query(
                    &add_query(&format!("{API_URL}/getSessionForPC.action"), &client_suffix()),
                    &[
                        ("returnType", "JSON".to_string()),
                        ("accessToken", access.clone()),
                        ("appId", APP_ID.to_string()),
                    ],
                );
                let headers = vec![("X-Request-ID".to_string(), uuid_v4())];
                let resp = self.get_plain(&url, &headers)?;
                let mut s = self.parse_session(&resp.body)?;
                s.access_token = access;
                s.refresh_token = refresh;
                // 刷新令牌可能已轮换：拿到新的 access/refresh 后立刻落盘，否则重启后拿旧值恢复会失败。
                save_tokens(&self.username, &s);
                return Ok(s);
            }
        }
        Err("会话已失效".to_string())
    }

    fn refresh_session(&self) -> Result<(), String> {
        let next = self.restore_session().or_else(|_| {
            *self.session.lock().unwrap() = None;
            self.login_password("")
        })?;
        *self.session.lock().unwrap() = Some(next);
        Ok(())
    }

    fn session(&self) -> Result<Session, String> {
        if let Some(s) = self.session.lock().unwrap().clone() {
            return Ok(s);
        }
        let (a, r) = self.tokens.lock().unwrap().clone();
        if !a.is_empty() || !r.is_empty() {
            if let Ok(s) = self.restore_session() {
                *self.session.lock().unwrap() = Some(s.clone());
                return Ok(s);
            }
        }
        let s = self.login_password("")?;
        *self.session.lock().unwrap() = Some(s.clone());
        Ok(s)
    }

    fn signature_headers(&self, session: &Session, method: &str, url: &str, params: &str) -> Vec<(String, String)> {
        let date = httpdate::fmt_http_date(SystemTime::now());
        let path = Url::parse(url)
            .map(|u| u.path().to_string())
            .unwrap_or_else(|_| url.to_string());
        let mut data = format!(
            "SessionKey={}&Operate={}&RequestURI={}&Date={}",
            session.session_key, method, path, date
        );
        if !params.is_empty() {
            data.push_str(&format!("&params={params}"));
        }
        let mut mac = <HmacSha1 as Mac>::new_from_slice(session.session_secret.as_bytes())
            .expect("HMAC key");
        mac.update(data.as_bytes());
        let sig = hex::encode_upper(mac.finalize().into_bytes());
        vec![
            ("Date".to_string(), date),
            ("SessionKey".to_string(), session.session_key.clone()),
            ("X-Request-ID".to_string(), uuid_v4()),
            ("Signature".to_string(), sig),
        ]
    }

    fn api_request(
        &self,
        method: &str,
        url: &str,
        query: &[(&str, String)],
        encrypted: Option<BTreeMap<String, String>>,
        form: Option<Vec<(&str, String)>>,
    ) -> Result<Vec<u8>, String> {
        for attempt in 0..2 {
            let session = self.session()?;
            let mut full = add_query(url, &client_suffix());
            if !query.is_empty() {
                full = add_query(&full, query);
            }
            let mut params_data = String::new();
            if let Some(map) = &encrypted {
                let joined = map
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&");
                params_data = aes_ecb_encrypt(&joined, &session.session_secret.as_bytes()[..16])?;
                full = add_query(&full, &[("params", params_data.clone())]);
            }
            let mut headers = vec![
                ("Accept".to_string(), "application/json;charset=UTF-8".to_string()),
                ("Referer".to_string(), WEB_URL.to_string()),
            ];
            headers.extend(self.signature_headers(&session, method, url, &params_data));
            let body = form.as_ref().map(|f| encode_pairs(f));
            if body.is_some() {
                headers.push((
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                ));
            }
            let resp = self.send_raw(method, &full, &headers, body.as_deref().map(str::as_bytes), false)?;
            if session_expired(&resp.body) && attempt == 0 {
                self.refresh_session()?;
                continue;
            }
            check_api_error(&resp.body)?;
            if resp.status >= 400 {
                let text = String::from_utf8_lossy(&resp.body);
                return Err(format!("HTTP {}：{}", resp.status, text.chars().take(200).collect::<String>()));
            }
            return Ok(resp.body);
        }
        Err("会话刷新后仍然失效".to_string())
    }

    fn start_qr(&self) -> Result<String, String> {
        let base = self.init_base_params()?;
        let resp = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/getUUID.do"),
            &self.login_headers(&base),
            &[("appId", APP_ID.to_string())],
        )?;
        let v: Value = serde_json::from_slice(&resp.body).map_err(|e| format!("二维码应答解析失败：{e}"))?;
        let uuid = v.get("uuid").map(val_str).unwrap_or_default();
        let encry_uuid = v.get("encryuuid").map(val_str).unwrap_or_default();
        if uuid.is_empty() || encry_uuid.is_empty() {
            let msg = v.get("msg").map(val_str).unwrap_or_default();
            return Err(format!("获取登录二维码失败：{msg}"));
        }
        let code = qrcode::QrCode::new(uuid.as_bytes()).map_err(|e| format!("生成二维码失败：{e}"))?;
        let img = code
            .render::<image::Luma<u8>>()
            .min_dimensions(240, 240)
            .quiet_zone(true)
            .build();
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageLuma8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| format!("编码二维码失败：{e}"))?;
        *self.qr.lock().unwrap() = Some(QrPending {
            base,
            uuid,
            encry_uuid,
        });
        Ok(base64::engine::general_purpose::STANDARD.encode(cursor.into_inner()))
    }

    fn poll_qr(&self, timeout_secs: u64) -> Result<Session, String> {
        let pending = self
            .qr
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "QR_EXPIRED".to_string())?;
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            if Instant::now() >= deadline {
                *self.qr.lock().unwrap() = None;
                return Err("QR_EXPIRED".to_string());
            }
            let now = SystemTime::now();
            let resp = self.post_form(
                &format!("{AUTH_URL}/api/logbox/oauth2/qrcodeLoginState.do"),
                &self.login_headers(&pending.base),
                &[
                    ("appId", APP_ID.to_string()),
                    ("clientType", "1".to_string()),
                    ("returnUrl", RETURN_URL.to_string()),
                    ("paramId", pending.base.param_id.clone()),
                    ("uuid", pending.uuid.clone()),
                    ("encryuuid", pending.encry_uuid.clone()),
                    ("cb_SaveName", "3".to_string()),
                    ("isOauth2", "false".to_string()),
                    ("state", String::new()),
                    ("date", format_local_date(now)),
                    ("timeStamp", now_millis().to_string()),
                ],
            )?;
            let v: Value = serde_json::from_slice(&resp.body).map_err(|e| format!("扫码状态解析失败：{e}"))?;
            let status = v
                .get("status")
                .and_then(|x| x.as_i64().or_else(|| val_str(x).parse().ok()));
            let redirect = v
                .get("redirectURL")
                .or_else(|| v.get("redirectUrl"))
                .map(val_str)
                .unwrap_or_default();
            match status {
                Some(0) => {
                    *self.qr.lock().unwrap() = None;
                    if redirect.is_empty() {
                        return Err("扫码成功但未返回跳转地址".to_string());
                    }
                    return self.exchange_session(&redirect);
                }
                Some(-106) | Some(-11002) => {
                    std::thread::sleep(Duration::from_secs(2));
                }
                Some(-11001) => {
                    *self.qr.lock().unwrap() = None;
                    return Err("QR_EXPIRED".to_string());
                }
                Some(code) => {
                    *self.qr.lock().unwrap() = None;
                    let msg = v.get("msg").map(val_str).unwrap_or_default();
                    return Err(format!("扫码登录失败（{code}）：{msg}"));
                }
                None => {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
    pub fn ensure_session(&self) -> Result<(), String> {
        self.session().map(|_| ())
    }

    /// 查询当前登录账号的登录名（如手机号 / 189 邮箱），用于已保存账号的默认显示名。
    pub fn fetch_login_name(&self) -> Result<String, String> {
        let url = format!("{API_URL}/getUserInfo.action");
        let body = self.api_request("GET", &url, &[], None, None)?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("用户信息解析失败：{e}"))?;
        for pointer in ["/user/loginName", "/loginName", "/user/userName", "/userName"] {
            if let Some(name) = v.pointer(pointer) {
                let name = val_str(name).trim().to_string();
                if !name.is_empty() {
                    return Ok(name);
                }
            }
        }
        let preview: String = String::from_utf8_lossy(&body).chars().take(160).collect();
        Err(format!("用户信息里没有登录名：{preview}"))
    }
    pub fn login_with_captcha(&self, captcha: &str) -> Result<(), String> {
        let s = self.login_password(captcha)?;
        *self.session.lock().unwrap() = Some(s);
        Ok(())
    }

    /// 短信验证码登录第一步：向 `self.username`（手机号）发送登录验证码。
    /// 官方网页登录页的短信登录在 `smsNeedcaptcha.do` 返回 0 时会弹易盾滑块，这里直接提示走网页登录/扫码。
    pub fn send_sms_code(&self) -> Result<(), String> {
        let phone = self.username.trim();
        if phone.is_empty() {
            return Err("请先填写天翼账号手机号".to_string());
        }
        let base = self.init_base_params()?;
        let conf = self.post_form(
            &format!("{AUTH_URL}/api/logbox/config/encryptConf.do"),
            &[],
            &[("appId", APP_ID.to_string())],
        )?;
        let cv: Value = serde_json::from_slice(&conf.body).map_err(|e| format!("加密配置解析失败：{e}"))?;
        let pub_key = cv.pointer("/data/pubKey").map(val_str).unwrap_or_default();
        let pre = cv.pointer("/data/pre").map(val_str).unwrap_or_default();
        if pub_key.is_empty() {
            return Err("登录接口未返回公钥".to_string());
        }
        let rsa_phone = format!("{pre}{}", Self::rsa_encrypt(&pub_key, phone)?);
        let need = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/smsNeedcaptcha.do"),
            &self.login_headers(&base),
            &[
                ("mobile", rsa_phone.clone()),
                ("appKey", APP_ID.to_string()),
            ],
        )?;
        let need_text = String::from_utf8_lossy(&need.body).trim().trim_matches('"').to_string();
        if need_text == "0" {
            return Err("天翼要求先完成滑块验证，暂时无法直接发送短信验证码，请改用网页登录或扫码登录".to_string());
        }
        let resp = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/web/sendSmsCode.do"),
            &self.login_headers(&base),
            &[
                ("version", "v2.0".to_string()),
                ("mobile", rsa_phone.clone()),
                ("appKey", APP_ID.to_string()),
                ("captchaType", String::new()),
                ("captchaToken", String::new()),
                ("validateCode", String::new()),
            ],
        )?;
        let v: Value = serde_json::from_slice(&resp.body).map_err(|e| format!("验证码发送应答解析失败：{e}"))?;
        let result = value_str(v.get("result"));
        if result.is_empty() || result == "0" {
            *self.sms.lock().unwrap() = Some(SmsPending {
                base,
                pub_key,
                pre,
                rsa_phone,
            });
            return Ok(());
        }
        let msg = v.get("msg").map(val_str).unwrap_or_default();
        let friendly = match result.as_str() {
            "20104" | "51129" => "验证码发送次数过多，请稍后再试",
            "20107" => "手机号码无效，请检查后重试",
            "-10320" => "该号码暂不支持短信验证，请改用网页登录或扫码登录",
            _ => "",
        };
        if !friendly.is_empty() {
            return Err(friendly.to_string());
        }
        Err(format!("获取验证码失败：{}（{}）", if msg.is_empty() { "未知错误" } else { &msg }, result))
    }

    /// 短信验证码登录第二步：用上一步的登录会话提交手机号 + 验证码换取会话并落盘令牌。
    pub fn login_with_sms(&self, code: &str) -> Result<(), String> {
        let code = code.trim();
        if code.is_empty() {
            return Err("请填写短信验证码".to_string());
        }
        let pending = self
            .sms
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "请先点击“获取验证码”".to_string())?;
        let rsa_code = format!("{}{}", pending.pre, Self::rsa_encrypt(&pending.pub_key, code)?);
        // 与官方登录页一致：returnUrl 先 encodeURIComponent，表单序列化时再编码一次。
        let return_url: String = url::form_urlencoded::byte_serialize(RETURN_URL.as_bytes()).collect();
        let resp = self.post_form(
            &format!("{AUTH_URL}/api/logbox/oauth2/loginSubmit.do"),
            &self.login_headers(&pending.base),
            &[
                ("version", "v2.0".to_string()),
                ("apToken", String::new()),
                ("appKey", APP_ID.to_string()),
                ("pageKey", "normal".to_string()),
                ("accountType", ACCOUNT_TYPE.to_string()),
                ("userName", pending.rsa_phone.clone()),
                ("epd", rsa_code.clone()),
                ("captchaType", String::new()),
                ("validateCode", String::new()),
                ("smsValidateCode", String::new()),
                ("captchaToken", String::new()),
                ("returnUrl", return_url),
                ("mailSuffix", String::new()),
                ("dynamic c heck", "TRUE".to_string()),
                ("clientType", CLIENT_TYPE.to_string()),
                ("cb_SaveName", "0".to_string()),
                ("isOauth2", "false".to_string()),
                ("state", String::new()),
                ("paramId", pending.base.param_id.clone()),
            ],
        )?;
        let lv: Value = serde_json::from_slice(&resp.body).map_err(|e| format!("登录应答解析失败：{e}"))?;
        let result = value_str(lv.get("result"));
        let to_url = lv.get("toUrl").map(val_str).unwrap_or_default();
        if result == "0" && !to_url.is_empty() {
            let s = self.exchange_session(&to_url)?;
            *self.session.lock().unwrap() = Some(s);
            *self.sms.lock().unwrap() = None;
            return Ok(());
        }
        let msg = lv.get("msg").map(val_str).unwrap_or_default();
        let text = match result.as_str() {
            "51175" | "51176" => "验证码已失效，请重新获取".to_string(),
            "51177" => "验证码错误，请重新输入".to_string(),
            "-20099" => "页面已过期，请重新获取验证码".to_string(),
            "68" | "-3" => "当前网络已被限制，请稍后再试".to_string(),
            _ => format!(
                "登录失败：{}（{}）",
                if msg.is_empty() { "未知错误" } else { &msg },
                result
            ),
        };
        Err(text)
    }

    /// 网页登录（内嵌 WebView 完成滑块/短信/扫码）成功后：用官方跳转地址换取会话并落盘令牌。
    pub fn login_with_redirect(&self, redirect: &str) -> Result<(), String> {
        let redirect = redirect.trim();
        if redirect.is_empty() {
            return Err("网页登录没有返回跳转地址".to_string());
        }
        let s = self.exchange_session(redirect)?;
        *self.session.lock().unwrap() = Some(s);
        Ok(())
    }

    pub fn verify_root(&self) -> Result<(), String> {
        self.list_items(ROOT_ID).map(|_| ())
    }
    // ---------- 目录与文件 ----------

    fn list_page(&self, folder_id: &str, page: u32, size: u32) -> Result<(Vec<Item>, Vec<Item>, u32), String> {
        let url = format!("{API_URL}/listFiles.action");
        let query = [
            ("folderId", folder_id.to_string()),
            ("fileType", "0".to_string()),
            ("mediaAttr", "0".to_string()),
            ("iconOption", "5".to_string()),
            ("pageNum", page.to_string()),
            ("pageSize", size.to_string()),
            ("recursive", "0".to_string()),
            ("orderBy", "filename".to_string()),
            ("descending", "false".to_string()),
        ];
        let body = self.api_request("GET", &url, &query, None, None)?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("目录应答解析失败：{e}"))?;
        let ao = v.get("fileListAO").cloned().unwrap_or(Value::Null);
        let count = ao.get("count").and_then(Value::as_u64).unwrap_or(0) as u32;
        let mut folders = Vec::new();
        if let Some(arr) = ao.get("folderList").and_then(Value::as_array) {
            for item in arr {
                folders.push(parse_item(item, true));
            }
        }
        let mut files = Vec::new();
        if let Some(arr) = ao.get("fileList").and_then(Value::as_array) {
            for item in arr {
                files.push(parse_item(item, false));
            }
        }
        Ok((folders, files, count))
    }

    fn list_items(&self, folder_id: &str) -> Result<Vec<Item>, String> {
        if let Some((at, items)) = self.list_cache.lock().unwrap().get(folder_id) {
            if at.elapsed() < LIST_TTL {
                return Ok(items.clone());
            }
        }
        let mut out = Vec::new();
        for page in 1..=1000u32 {
            let (folders, files, count) = self.list_page(folder_id, page, 1000)?;
            let got = folders.len() + files.len();
            out.extend(folders);
            out.extend(files);
            if got == 0 || count == 0 {
                break;
            }
        }
        self.list_cache
            .lock()
            .unwrap()
            .insert(folder_id.to_string(), (Instant::now(), out.clone()));
        Ok(out)
    }

    fn find_in(&self, folder_id: &str, name: &str) -> Result<Item, String> {
        let items = self.list_items(folder_id)?;
        items
            .into_iter()
            .find(|i| i.name == name)
            .ok_or_else(|| format!("找不到：{name}"))
    }

    fn folder_id(&self, path: &str) -> Result<String, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok(ROOT_ID.to_string());
        }
        if let Some(id) = self.folders.lock().unwrap().get(&norm).cloned() {
            return Ok(id);
        }
        let mut parent = ROOT_ID.to_string();
        let mut acc = String::new();
        for part in norm.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(part);
            if let Some(id) = self.folders.lock().unwrap().get(&acc).cloned() {
                parent = id;
                continue;
            }
            let item = self.find_in(&parent, part)?;
            if !item.is_dir {
                return Err(format!("不是目录：{acc}"));
            }
            self.folders.lock().unwrap().insert(acc.clone(), item.id.clone());
            parent = item.id;
        }
        Ok(parent)
    }

    /// 清空目录/文件 id/下载链接缓存（用户手动刷新时调用，丢弃外部改动前的旧映射）。
    pub fn clear_caches(&self) {
        self.folders.lock().unwrap().clear();
        self.links.lock().unwrap().clear();
        self.ids.lock().unwrap().clear();
        self.list_cache.lock().unwrap().clear();
    }

    /// 只让某个目录的实际列表缓存与该目录直属文件 id 解析缓存失效，保留直链/目录映射缓存。
    pub fn invalidate_dir(&self, path: &str) {
        let norm = normalize(path);
        let prefix = if norm == "/" { "/".to_string() } else { format!("{norm}/") };
        self.ids
            .lock()
            .unwrap()
            .retain(|k, _| !(k.starts_with(&prefix) && !k[prefix.len()..].contains('/')));
        // 清该目录的列表缓存（路径→folderId 映射是稳定的，不清）
        let fid = if norm == "/" {
            Some(ROOT_ID.to_string())
        } else {
            self.folders.lock().unwrap().get(&norm).cloned()
        };
        if let Some(fid) = fid {
            self.list_cache.lock().unwrap().remove(&fid);
        }
    }

    /// 清掉某个路径及其子路径的 folderId / 文件 id / 目录列表缓存：改名、删除、覆盖后旧路径不能命中。
    fn forget_path(&self, path: &str) {
        let norm = normalize(path);
        let prefix = format!("{norm}/");
        let hit = |key: &String| key == &norm || key.starts_with(&prefix);
        // 父目录与该路径自身（若是目录）的列表缓存作废
        let parent = {
            let idx = norm.rfind('/').unwrap_or(0);
            if idx == 0 { "/".to_string() } else { norm[..idx].to_string() }
        };
        let parent_fid = if parent == "/" {
            Some(ROOT_ID.to_string())
        } else {
            self.folders.lock().unwrap().get(&parent).cloned()
        };
        let own_fid = self.folders.lock().unwrap().get(&norm).cloned();
        {
            let mut lists = self.list_cache.lock().unwrap();
            if let Some(fid) = parent_fid {
                lists.remove(&fid);
            }
            if let Some(fid) = own_fid {
                lists.remove(&fid);
            }
            // 子树里各子目录的列表缓存也清掉（删除/改名整棵子树后不再使用旧 id）
            // folders 清完后就查不到子目录 id 了，这里先用 retain 前的 folders 收集。
        }
        {
            let folders = self.folders.lock().unwrap();
            let ids: Vec<String> = folders
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(_, v)| v.clone())
                .collect();
            drop(folders);
            if !ids.is_empty() {
                let mut lists = self.list_cache.lock().unwrap();
                for id in ids {
                    lists.remove(&id);
                }
            }
        }
        self.folders.lock().unwrap().retain(|key, _| !hit(key));
        self.ids.lock().unwrap().retain(|key, _| !hit(key));
    }

    fn resolve_parent(&self, path: &str) -> Result<(String, String, String), String> {
        let norm = normalize(path);
        if norm == "/" {
            return Err("不能对根目录执行此操作".to_string());
        }
        let idx = norm.rfind('/').unwrap_or(0);
        let parent = if idx == 0 { "/".to_string() } else { norm[..idx].to_string() };
        let name = norm[idx + 1..].to_string();
        if name.is_empty() {
            return Err("路径为空".to_string());
        }
        let parent_id = self.folder_id(&parent)?;
        Ok((parent_id, name, parent))
    }

    fn stat_item(&self, path: &str) -> Result<Entry, String> {
        let norm = normalize(path);
        if norm == "/" {
            return Ok(Entry {
                name: "/".to_string(),
                kind: EntryKind::Dir,
                size: 0,
                mtime: 0,
            });
        }
        // 已解析过的文件直接走 id/size 缓存（open_read 的 stat 与随后 read_range 共用同一份结果）。
        if let Some((_, size)) = self.ids.lock().unwrap().get(&norm).cloned() {
            let name = norm.rsplit('/').next().unwrap_or("").to_string();
            return Ok(Entry {
                name,
                kind: EntryKind::File,
                size,
                mtime: 0,
            });
        }
        let (parent_id, name, _) = self.resolve_parent(&norm)?;
        let item = self.find_in(&parent_id, &name)?;
        if !item.is_dir {
            self.ids
                .lock()
                .unwrap()
                .insert(norm.clone(), (item.id.clone(), item.size));
        }
        Ok(entry_of(&item))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        let (parent_id, name, parent) = self.resolve_parent(path)?;
        let url = format!("{API_URL}/createFolder.action");
        let query = [
            ("folderName", name.clone()),
            ("relativePath", String::new()),
            ("parentFolderId", parent_id.clone()),
        ];
        let body = self.api_request("POST", &url, &query, None, None)?;
        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
            if let Some(id) = v.get("id").map(val_str).filter(|s| !s.is_empty()) {
                let norm = if parent == "/" { format!("/{name}") } else { format!("{parent}/{name}") };
                self.folders.lock().unwrap().insert(norm, id);
            }
        }
        self.list_cache.lock().unwrap().remove(&parent_id);
        Ok(())
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        let (parent_id, name, _) = self.resolve_parent(path)?;
        let item = self.find_in(&parent_id, &name)?;
        let info = serde_json::json!([{
            "fileId": item.id,
            "fileName": item.name,
            "isFolder": if item.is_dir { 1 } else { 0 },
        }])
        .to_string();
        let task = self.create_batch("DELETE", None, &[("taskInfos", info.clone())])?;
        self.wait_batch("DELETE", &task)?;
        let task = self.create_batch("CLEAR_RECYCLE", None, &[("taskInfos", info)])?;
        let _ = self.wait_batch("CLEAR_RECYCLE", &task);
        self.forget_path(path);
        Ok(())
    }

    fn rename_item_to(&self, item: &Item, dest_name: &str) -> Result<(), String> {
        let url = if item.is_dir {
            format!("{API_URL}/renameFolder.action")
        } else {
            format!("{API_URL}/renameFile.action")
        };
        let query = if item.is_dir {
            vec![
                ("folderId", item.id.clone()),
                ("destFolderName", dest_name.to_string()),
            ]
        } else {
            vec![
                ("fileId", item.id.clone()),
                ("destFileName", dest_name.to_string()),
            ]
        };
        self.api_request("POST", &url, &query, None, None)?;
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let (from_parent_id, from_name, from_parent) = self.resolve_parent(from)?;
        let (to_parent_id, to_name, to_parent) = self.resolve_parent(to)?;
        if from_parent != to_parent || from_parent_id != to_parent_id {
            return Err("天翼云盘插件只支持同目录重命名".to_string());
        }
        if from_name == to_name {
            return Ok(());
        }
        let item = self.find_in(&from_parent_id, &from_name)?;
        // 天翼服务端在目标名已存在时不会覆盖，而是把改名结果置为「(时间戳).原文件名」
        // （对 `.fscindex` 会变成 `(20261229135514).fscindex`），导致正式索引名消失。
        // 因此覆盖式改名要自己完成：先把旧目标改成临时备份名 → 源改成目标名 → 删备份；
        // 源改名失败则把旧目标改回原名。
        let existing = self.find_in(&to_parent_id, &to_name).ok();
        let backup_name = format!(".fsc-old-{}.tmp", rand::random::<u64>());
        let backup_path = if let Some(old) = existing.as_ref() {
            self.rename_item_to(old, &backup_name)?;
            let full = if to_parent == "/" {
                format!("/{backup_name}")
            } else {
                format!("{to_parent}/{backup_name}")
            };
            self.forget_path(&full);
            Some((full, old.clone()))
        } else {
            None
        };
        match self.rename_item_to(&item, &to_name) {
            Ok(()) => {
                self.forget_path(from);
                self.forget_path(to);
                if let Some((path, _)) = backup_path {
                    let _ = self.remove(&path);
                }
                Ok(())
            }
            Err(e) => {
                if let Some((_, old)) = backup_path {
                    let _ = self.rename_item_to(&old, &to_name);
                }
                Err(e)
            }
        }
    }

    fn create_batch(
        &self,
        kind: &str,
        target_folder: Option<&str>,
        fields: &[(&str, String)],
    ) -> Result<String, String> {
        let url = format!("{API_URL}/batch/createBatchTask.action");
        let mut form: Vec<(&str, String)> = vec![("type", kind.to_string())];
        if let Some(t) = target_folder {
            form.push(("targetFolderId", t.to_string()));
        }
        for (k, v) in fields {
            form.push((k, v.clone()));
        }
        let body = self.api_request("POST", &url, &[], None, Some(form))?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("批量任务解析失败：{e}"))?;
        let task = v.get("taskId").map(val_str).unwrap_or_default();
        if task.is_empty() {
            return Err("批量任务未返回 taskId".to_string());
        }
        Ok(task)
    }

    fn wait_batch(&self, kind: &str, task_id: &str) -> Result<(), String> {
        let url = format!("{API_URL}/batch/checkBatchTask.action");
        for _ in 0..400 {
            let form = vec![
                ("type", kind.to_string()),
                ("taskId", task_id.to_string()),
            ];
            let body = self.api_request("POST", &url, &[], None, Some(form))?;
            let v: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            let status = v.get("taskStatus").and_then(Value::as_i64).unwrap_or(0);
            match status {
                2 => return Err("任务冲突".to_string()),
                4 => return Ok(()),
                _ => std::thread::sleep(Duration::from_millis(300)),
            }
        }
        Err("批量任务超时".to_string())
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        let body = self.api_request(
            "GET",
            &format!("{API_URL}/portal/getUserSizeInfo.action"),
            &[],
            None,
            None,
        )?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("容量应答解析失败：{e}"))?;
        let info = v
            .get("cloudCapacityInfo")
            .or_else(|| v.get("familyCapacityInfo"))
            .cloned()
            .unwrap_or(Value::Null);
        let total = info.get("totalSize").and_then(Value::as_u64);
        let used = info.get("usedSize").and_then(Value::as_u64);
        Ok(QuotaResult { used, total })
    }

    // ---------- 读取 ----------

    fn file_id(&self, path: &str) -> Result<(String, u64), String> {
        let norm = normalize(path);
        if let Some(hit) = self.ids.lock().unwrap().get(&norm).cloned() {
            return Ok(hit);
        }
        let (parent_id, name, _) = self.resolve_parent(&norm)?;
        let item = self.find_in(&parent_id, &name)?;
        if item.is_dir {
            return Err("这是目录，不能按文件读取".to_string());
        }
        let value = (item.id.clone(), item.size);
        self.ids.lock().unwrap().insert(norm, value.clone());
        Ok(value)
    }

    fn resolve_download_url(&self, file_id: &str) -> Result<String, String> {
        let url = format!("{API_URL}/getFileDownloadUrl.action");
        let query = [
            ("fileId", file_id.to_string()),
            ("dt", "3".to_string()),
            ("flag", "1".to_string()),
        ];
        let body = self.api_request("GET", &url, &query, None, None)?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("下载地址解析失败：{e}"))?;
        let mut dl = v.get("fileDownloadUrl").map(val_str).unwrap_or_default();
        if dl.is_empty() {
            return Err("未取得下载地址".to_string());
        }
        dl = dl.replace("&amp;", "&");
        if let Some(rest) = dl.strip_prefix("http://") {
            dl = format!("https://{rest}");
        }
        // 跟随一次 302 取最终地址，不读响应体。
        if let Some(next) = self.probe_redirect(&dl) {
            return Ok(next);
        }
        Ok(dl)
    }

    fn probe_redirect(&self, url: &str) -> Option<String> {
        let result = self.agent.get(url).set("User-Agent", UA).call();
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(_) => return None,
        };
        let status = resp.status();
        let loc = resp.header("location").map(|s| s.to_string());
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(l) = loc {
                return Some(
                    Url::parse(url)
                        .and_then(|b| b.join(&l))
                        .map(|u| u.to_string())
                        .unwrap_or(l),
                );
            }
        }
        None
    }
    fn download_url(&self, file_id: &str, refresh: bool) -> Result<String, String> {
        if !refresh {
            if let Some((url, at)) = self.links.lock().unwrap().get(file_id).cloned() {
                if at.elapsed() < Duration::from_secs(600) {
                    return Ok(url);
                }
            }
        }
        let url = self.resolve_download_url(file_id)?;
        self.links
            .lock()
            .unwrap()
            .insert(file_id.to_string(), (url.clone(), Instant::now()));
        Ok(url)
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let (file_id, _size) = self.file_id(path).map_err(ReadError::Other)?;
        let mut last_err = String::new();
        for attempt in 0..2 {
            let url = match self.download_url(&file_id, attempt > 0) {
                Ok(u) => u,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            let end = offset + length as u64 - 1;
            let result = self
                .agent
                .get(&url)
                .set("User-Agent", UA)
                .set("Range", &format!("bytes={offset}-{end}"));
            let resp = match result.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(ureq::Error::Transport(e)) => {
                    last_err = format!("网络错误：{e}");
                    return Err(ReadError::Network(last_err));
                }
            };
            let status = resp.status();
            if status == 403
                || status == 404
                || status == 410
                || matches!(status, 301 | 302 | 303 | 307 | 308)
            {
                last_err = format!("下载地址失效：HTTP {status}");
                continue;
            }
            if status == 416 {
                return Ok(Vec::new());
            }
            if status == 200 && offset != 0 {
                // 服务器忽略 Range 且返回了整份文件：不读 body，交给宿主走整文件下降。
                return Err(ReadError::NoRange);
            }
            if status != 200 && status != 206 {
                return Err(ReadError::Other(format!("下载失败：HTTP {status}")));
            }
            // 只读到本次请求的长度，200 整份返回时也不把整个文件读进内存。
            let mut buf = Vec::with_capacity(length as usize);
            if let Err(e) = resp
                .into_reader()
                .take(length as u64)
                .read_to_end(&mut buf)
            {
                return Err(ReadError::Network(format!("读取中断：{e}")));
            }
            return Ok(buf);
        }
        Err(ReadError::Other(last_err))
    }

    fn read_all(&self, path: &str, sink: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), ReadError> {
        let (file_id, _) = self.file_id(path).map_err(ReadError::Other)?;
        let mut url = self.download_url(&file_id, true).map_err(ReadError::Other)?;
        let mut reader = None;
        for _ in 0..5 {
            let result = self.agent.get(&url).set("User-Agent", UA).call();
            let resp = match result {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(ureq::Error::Transport(e)) => {
                    return Err(ReadError::Network(format!("网络错误：{e}")));
                }
            };
            let status = resp.status();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp.header("location") {
                    let next = Url::parse(&url)
                        .and_then(|base| base.join(loc))
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| loc.to_string());
                    url = next;
                    continue;
                }
            }
            if status >= 400 || !(200..300).contains(&status) {
                return Err(ReadError::Other(format!("下载失败：HTTP {status}")));
            }
            reader = Some(resp.into_reader());
            break;
        }
        let Some(mut reader) = reader else {
            return Err(ReadError::Other("下载重定向次数过多".to_string()));
        };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| ReadError::Network(format!("读取中断：{e}")))?;
            if n == 0 {
                break;
            }
            sink(&buf[..n]).map_err(ReadError::Other)?;
        }
        Ok(())
    }

    // ---------- 上传 ----------

    fn upload_stream(
        &self,
        path: &str,
        temp: &Path,
        size: u64,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), String> {
        let (parent_id, name, _) = self.resolve_parent(path)?;
        let slice_size = part_size(size).max(1);
        let count = if size == 0 {
            0
        } else {
            (size + slice_size - 1) / slice_size
        };
        let mut init = BTreeMap::new();
        init.insert("parentFolderId".to_string(), parent_id);
        init.insert("fileName".to_string(), query_escape(&name));
        init.insert("fileSize".to_string(), size.to_string());
        init.insert("sliceSize".to_string(), slice_size.to_string());
        init.insert("lazyCheck".to_string(), "1".to_string());
        let body = self.api_request(
            "GET",
            &format!("{UPLOAD_URL}/person/initMultiUpload"),
            &[],
            Some(init),
            None,
        )?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| format!("初始化上传失败：{e}"))?;
        let upload_id = v
            .pointer("/data/uploadFileId")
            .map(val_str)
            .unwrap_or_default();
        if upload_id.is_empty() {
            return Err("初始化上传未返回 uploadFileId".to_string());
        }
        let exists = v
            .pointer("/data/fileDataExists")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut file = File::open(temp).map_err(|e| format!("打开临时文件失败：{e}"))?;
        let mut whole = Md5::new();
        let mut part_hexs: Vec<String> = Vec::with_capacity(count as usize);
        let mut done_total = 0u64;
        {
            // 秒传（exists == 1）跳过分片上传，但整文件与分片 MD5 仍按本地临时文件算，
            // 提交时不能交空内容的摘要。
            let mut buf = vec![0u8; slice_size as usize];
            for part in 1..=count {
                if cancel.load(Ordering::Relaxed) {
                    return Err("已取消".to_string());
                }
                let want = if part == count {
                    let rest = size - (count - 1) * slice_size;
                    rest as usize
                } else {
                    slice_size as usize
                };
                let mut read_total = 0usize;
                while read_total < want {
                    let n = file
                        .read(&mut buf[read_total..want])
                        .map_err(|e| format!("读取临时文件失败：{e}"))?;
                    if n == 0 {
                        return Err("临时文件提前结束".to_string());
                    }
                    read_total += n;
                }
                let data = &buf[..want];
                whole.update(data);
                let part_digest = Md5::digest(data);
                let part_hex = hex::encode_upper(part_digest);
                part_hexs.push(part_hex);
                if exists == 1 {
                    continue;
                }
                let part_info = format!(
                    "{part}-{}",
                    base64::engine::general_purpose::STANDARD.encode(part_digest)
                );
                let mut get_url = BTreeMap::new();
                get_url.insert("uploadFileId".to_string(), upload_id.clone());
                get_url.insert("partInfo".to_string(), part_info);
                let body = self.api_request(
                    "GET",
                    &format!("{UPLOAD_URL}/person/getMultiUploadUrls"),
                    &[],
                    Some(get_url),
                    None,
                )?;
                let uv: Value =
                    serde_json::from_slice(&body).map_err(|e| format!("获取上传地址失败：{e}"))?;
                let entry = uv
                    .get("uploadUrls")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(&format!("partNumber_{part}")).or_else(|| m.values().next()))
                    .ok_or("上传接口未返回分片地址")?;
                let put_url = entry.get("requestURL").map(val_str).unwrap_or_default();
                let header_text = entry.get("requestHeader").map(val_str).unwrap_or_default();
                if put_url.is_empty() {
                    return Err("上传地址为空".to_string());
                }
                let mut headers: Vec<(String, String)> = Vec::new();
                for kv in header_text.split('&') {
                    if let Some((k, val)) = kv.split_once('=') {
                        headers.push((k.to_string(), val.to_string()));
                    }
                }
                let put_url = add_query(&put_url, &client_suffix());
                let resp = self.send_raw("PUT", &put_url, &headers, Some(data), false)?;
                if resp.status >= 300 {
                    let text = String::from_utf8_lossy(&resp.body);
                    return Err(format!(
                        "分片 {part} 上传失败：HTTP {} {}",
                        resp.status,
                        text.chars().take(160).collect::<String>()
                    ));
                }
                done_total += want as u64;
                progress(done_total);
            }
        }
        let file_md5 = hex::encode_upper(whole.finalize());
        let slice_md5 = if size > slice_size {
            let joined = part_hexs.join("\n");
            hex::encode_upper(Md5::digest(joined.as_bytes()))
        } else {
            file_md5.clone()
        };
        let mut commit = BTreeMap::new();
        commit.insert("uploadFileId".to_string(), upload_id);
        commit.insert("fileMd5".to_string(), file_md5);
        commit.insert("sliceMd5".to_string(), slice_md5);
        commit.insert("lazyCheck".to_string(), "1".to_string());
        commit.insert("isLog".to_string(), "0".to_string());
        commit.insert("opertype".to_string(), "3".to_string());
        let body = self.api_request(
            "GET",
            &format!("{UPLOAD_URL}/person/commitMultiUploadFile"),
            &[],
            Some(commit),
            None,
        )?;
        check_api_error(&body)?;
        let cv: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let reported = cv
            .pointer("/file/fileSize")
            .and_then(|x| x.as_u64().or_else(|| val_str(x).parse().ok()))
            .unwrap_or(0);
        if reported != 0 && reported != size {
            return Err(format!(
                "天翼云盘返回大小 {} 与本地 {} 不一致",
                reported, size
            ));
        }
        // 同名覆盖上传后旧 fileId/路径缓存必须作废，否则后续按路径读取仍会命中旧文件。
        self.forget_path(path);
        Ok(())
    }
}

// ---------- 插件 Backend ----------

struct AuthState {
    kind: &'static str,
    username: String,
    client: Arc<Client>,
}

#[derive(Default)]
pub struct TianyiBackend {
    client: Option<Arc<Client>>,
    auth_state: Mutex<Option<AuthState>>,
}

const TIANYI_LOGIN_PAGE: &str = "https://cloud.189.cn/api/portal/unifyLoginForPC.action?appId=9317140619&clientType=10020&returnURL=https%3A%2F%2Fm.cloud.189.cn%2Fzhuanti%2F2020%2FloginErrorPc%2Findex.html";
const TIANYI_WEBVIEW_SCRIPT: &str = r#"
(function () {
  try {
    function done() {
      try {
        var h = location.hostname.toLowerCase();
        if (!(h === "189.cn" || h.endsWith(".189.cn"))) return false;
        var p = location.pathname.toLowerCase();
        if (p.indexOf("unifyloginforpc") >= 0 || p.indexOf("unifyaccountlogin") >= 0) return false;
        try {
          var sp = new URLSearchParams(location.search);
          var keys = Array.from(sp.keys());
          for (var i = 0; i < keys.length; i++) {
            if (keys[i].toLowerCase() === "ticket" && sp.get(keys[i])) return true;
          }
        } catch (e) {}
        if (p.indexOf("loginerrorpc") >= 0) return true;
        return h === "cloud.189.cn" && (p.indexOf("/web/main") === 0 || p.indexOf("/web/redirect") >= 0 || p.indexOf("redirect.html") >= 0);
      } catch (e) { return false; }
    }
    setInterval(function () {
      try {
        if (done()) {
          location.href = "https://m.cloud.189.cn/fsc-login-callback?redirect=" + encodeURIComponent(location.href);
        }
      } catch (e) {}
    }, 800);
  } catch (e) {}
})();
"#;

fn fresh_tianyi_user() -> String {
    format!("网页账号 {}", 100000 + rand::random::<u32>() % 900000)
}

fn tianyi_reply(status: &str, message: Option<&str>, image: Option<String>) -> fsc_plugin::AuthReply {
    fsc_plugin::AuthReply {
        status: status.to_string(),
        message: message.map(str::to_string),
        image,
        account: None,
        login_name: None,
        webview: None,
    }
}

impl TianyiBackend {
    fn client(&self) -> Result<&Arc<Client>, String> {
        self.client.as_ref().ok_or_else(|| "还没有连接网盘".to_string())
    }
}

impl TianyiBackend {
    fn connected_reply(&self, client: &Arc<Client>, username: &str) -> Result<serde_json::Value, String> {
        client.verify_root()?;
        let login_name = client.fetch_login_name().ok().filter(|s| !s.trim().is_empty());
        let reply = fsc_plugin::AuthReply {
            status: "connected".to_string(),
            message: None,
            image: None,
            account: Some(fsc_plugin::AccountSpec {
                url: format!("tianyi://{username}"),
                username: username.to_string(),
                password: String::new(),
                extra: String::new(),
            }),
            login_name,
            webview: None,
        };
        serde_json::to_value(reply).map_err(|e| e.to_string())
    }
}

impl Backend for TianyiBackend {
    fn name(&self) -> &str {
        "天翼"
    }

    fn refresh(&self) {
        if let Some(client) = &self.client {
            client.clear_caches();
        }
    }

    fn invalidate_dir(&self, path: &str) {
        if let Some(client) = &self.client {
            client.invalidate_dir(path);
        }
    }

    fn channel_id(&self) -> String {
        "tianyi".to_string()
    }

    fn auth_methods(&self) -> Vec<fsc_plugin::AuthMethod> {
        vec![
            fsc_plugin::AuthMethod::Sms {
                title: Some("短信登录".to_string()),
            },
            fsc_plugin::AuthMethod::Qr {
                title: Some("扫码登录".to_string()),
                kinds: Vec::new(),
            },
            fsc_plugin::AuthMethod::Webview {
                title: Some("网页登录".to_string()),
            },
        ]
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn capabilities(&self) -> Vec<String> {
        [
            capability::READ_RANGE,
            capability::WRITE,
            capability::MKDIR,
            capability::REMOVE,
            capability::MOVE,
            capability::QUOTA,
            capability::UPLOAD_RESUMABLE,
        ]
        .iter()
        .map(|c| c.to_string())
        .collect()
    }

    fn connect(&mut self, url: &str, username: &str, password: &str) -> Result<(), String> {
        self.connect_with_extra(url, username, password, "")
    }

    fn connect_with_extra(&mut self, _url: &str, username: &str, password: &str, extra: &str) -> Result<(), String> {
        let _ = extra;
        // 登录流程（短信/扫码/网页）在 `auth` 里完成并把令牌落盘；connect 只需按账号恢复会话。
        let client = Arc::new(Client::new(username.trim(), password));
        client.ensure_session()?;
        client.verify_root()?;
        self.client = Some(client);
        Ok(())
    }

    fn auth(&self, op: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let get_str = |key: &str| -> String {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        match op {
            fsc_plugin::auth_op::SMS_SEND => {
                let phone = get_str("phone");
                if phone.is_empty() {
                    return Err("请先填写手机号".to_string());
                }
                let client = Arc::new(Client::new(&phone, ""));
                client.send_sms_code()?;
                *self.auth_state.lock().unwrap() = Some(AuthState {
                    kind: "sms",
                    username: phone,
                    client,
                });
                let mut reply = tianyi_reply("sent", Some("验证码已发送，请查收短信"), None);
                reply.message = reply.message.or(Some("验证码已发送，请查收短信".into()));
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::SMS_LOGIN => {
                let phone = get_str("phone");
                let code = get_str("code");
                if phone.is_empty() || code.is_empty() {
                    return Err("请填写手机号和短信验证码".to_string());
                }
                let client = {
                    let mut guard = self.auth_state.lock().unwrap();
                    match guard.as_ref() {
                        Some(state) if state.kind == "sms" && state.username == phone => state.client.clone(),
                        _ => {
                            let client = Arc::new(Client::new(&phone, ""));
                            *guard = Some(AuthState { kind: "sms", username: phone.clone(), client: client.clone() });
                            client
                        }
                    }
                };
                client.login_with_sms(&code)?;
                self.connected_reply(&client, &phone)
            }
            fsc_plugin::auth_op::QR_START => {
                let user = fresh_tianyi_user();
                let client = Arc::new(Client::new(&user, ""));
                let png = client.start_qr()?;
                *self.auth_state.lock().unwrap() = Some(AuthState {
                    kind: "qr",
                    username: user,
                    client,
                });
                let reply = tianyi_reply(
                    "pending",
                    Some("请用天翼云盘 App 扫码并在手机上确认…"),
                    Some(format!("data:image/png;base64,{png}")),
                );
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::QR_POLL => {
                let (user, client) = {
                    let guard = self.auth_state.lock().unwrap();
                    match guard.as_ref() {
                        Some(state) if state.kind == "qr" => (state.username.clone(), state.client.clone()),
                        _ => {
                            let reply = tianyi_reply("expired", Some("二维码已过期，请重新获取"), None);
                            return serde_json::to_value(reply).map_err(|e| e.to_string());
                        }
                    }
                };
                match client.poll_qr(110) {
                    Ok(session) => {
                        *client.session.lock().unwrap() = Some(session);
                        *self.auth_state.lock().unwrap() = None;
                        self.connected_reply(&client, &user)
                    }
                    Err(e) if e == "QR_EXPIRED" => {
                        *self.auth_state.lock().unwrap() = None;
                        let reply = tianyi_reply("expired", Some("二维码已过期，请重新获取"), None);
                        serde_json::to_value(reply).map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e),
                }
            }
            fsc_plugin::auth_op::WEBVIEW_LOGIN => {
                let user = fresh_tianyi_user();
                let client = Arc::new(Client::new(&user, ""));
                *self.auth_state.lock().unwrap() = Some(AuthState {
                    kind: "webview",
                    username: user,
                    client,
                });
                let reply = fsc_plugin::AuthReply {
                    status: "need_webview".to_string(),
                    message: None,
                    image: None,
                    account: None,
                    login_name: None,
                    webview: Some(fsc_plugin::WebviewRequest {
                        title: "天翼云盘登录".to_string(),
                        url: TIANYI_LOGIN_PAGE.to_string(),
                        width: Some(480.0),
                        height: Some(720.0),
                        init_script: Some(TIANYI_WEBVIEW_SCRIPT.to_string()),
                        cookies_in: Vec::new(),
                        extract_cookies: None,
                        success_url_prefix: Some("https://m.cloud.189.cn/fsc-login-callback".to_string()),
                        cancel_url_prefix: None,
                        success_cookie_names: Vec::new(),
                        success_on_cookie_change: false,
                    }),
                };
                serde_json::to_value(reply).map_err(|e| e.to_string())
            }
            fsc_plugin::auth_op::WEBVIEW_RESULT => {
                let outcome: fsc_plugin::WebviewOutcome =
                    serde_json::from_value(params).map_err(|e| format!("登录窗口结果无效：{e}"))?;
                let state = self
                    .auth_state
                    .lock()
                    .unwrap()
                    .take()
                    .filter(|s| s.kind == "webview")
                    .ok_or("没有进行中的网页登录")?;
                if outcome.cancelled {
                    return Err("已取消登录".to_string());
                }
                let parsed = url::Url::parse(&outcome.url).map_err(|e| format!("回调地址无效：{e}"))?;
                let redirect = parsed
                    .query_pairs()
                    .find(|(k, _)| k == "redirect")
                    .map(|(_, v)| v.to_string())
                    .filter(|v| !v.is_empty())
                    .ok_or("网页登录未返回跳转地址")?;
                state.client.login_with_redirect(&redirect)?;
                self.connected_reply(&state.client, &state.username)
            }
            other => Err(format!("不支持的天翼云盘认证操作：{other}")),
        }
    }

    fn stat(&self, path: &str) -> Result<Entry, String> {
        self.client()?.stat_item(path)
    }

    fn list(&self, path: &str) -> Result<Vec<Entry>, String> {
        let client = self.client()?;
        let id = client.folder_id(path)?;
        let items = client.list_items(&id)?;
        // 回填 路径→folderId / 路径→(fileId,size)：列表后 stat/open_read/read_range 解析子项不再重列目录
        let base = normalize(path);
        {
            let mut folders = client.folders.lock().unwrap();
            let mut ids = client.ids.lock().unwrap();
            for it in &items {
                if it.name.is_empty() {
                    continue;
                }
                let child = if base == "/" {
                    format!("/{}", it.name)
                } else {
                    format!("{base}/{}", it.name)
                };
                if it.is_dir {
                    folders.insert(child, it.id.clone());
                } else {
                    ids.insert(child, (it.id.clone(), it.size));
                }
            }
        }
        Ok(items.iter().map(entry_of).collect())
    }

    fn read_range(&self, path: &str, offset: u64, length: u32) -> Result<Vec<u8>, ReadError> {
        self.client()
            .map_err(ReadError::Other)?
            .read_range(path, offset, length)
    }

    fn read_all(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), ReadError> {
        self.client().map_err(ReadError::Other)?.read_all(path, sink)
    }

    fn create(&self, path: &str, size: u64) -> Result<Box<dyn Upload>, String> {
        let client = self.client()?.clone();
        let temp = std::env::temp_dir().join(format!(
            "fsc-tianyi-upload-{}-{}.bin",
            std::process::id(),
            random_suffix()
        ));
        let file = File::create(&temp).map_err(|e| format!("创建临时文件失败：{e}"))?;
        Ok(Box::new(TempUpload {
            client,
            path: path.to_string(),
            size,
            written: 0,
            file: Some(file),
            temp,
        }))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        self.client()?.mkdir(path)
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        self.client()?.remove(path)
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.client()?.rename(from, to)
    }

    fn quota(&self) -> Result<QuotaResult, String> {
        self.client()?.quota()
    }

    fn account_name(&self) -> Result<String, String> {
        self.client()?.fetch_login_name()
    }

    fn write_range(&self, _path: &str, _offset: u64, _data: &[u8]) -> Result<(), String> {
        Err("天翼云盘不支持按区间改写".to_string())
    }
}

struct TempUpload {
    client: Arc<Client>,
    path: String,
    size: u64,
    written: u64,
    file: Option<File>,
    temp: PathBuf,
}

impl Write for TempUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("上传已结束"))?;
        let n = file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl Upload for TempUpload {
    fn finish(mut self: Box<Self>) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush().map_err(|e| format!("临时文件写入失败：{e}"))?;
        drop(file);
        if self.written != self.size {
            let _ = std::fs::remove_file(&self.temp);
            return Err(format!(
                "上传字节数 {} 与声明的大小 {} 不一致",
                self.written, self.size
            ));
        }
        let cancel = AtomicBool::new(false);
        let result = self
            .client
            .upload_stream(&self.path, &self.temp, self.size, &cancel, &mut |_| {});
        let _ = std::fs::remove_file(&self.temp);
        result
    }

    fn finish_resumable(mut self: Box<Self>, mut control: UploadControl) -> Result<(), String> {
        let mut file = self.file.take().ok_or("上传已结束")?;
        file.flush().map_err(|e| format!("临时文件写入失败：{e}"))?;
        drop(file);
        let result = if self.written != self.size {
            Err(format!(
                "上传字节数 {} 与声明的大小 {} 不一致",
                self.written, self.size
            ))
        } else {
            let mut progress = |done: u64| (control.progress)(done, self.size);
            self.client.upload_stream(
                &self.path,
                &self.temp,
                self.size,
                &control.cancel,
                &mut progress,
            )
        };
        let _ = std::fs::remove_file(&self.temp);
        result
    }
}

impl Drop for TempUpload {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

// ---------- 工具 ----------

fn entry_of(item: &Item) -> Entry {
    Entry {
        name: item.name.clone(),
        kind: if item.is_dir { EntryKind::Dir } else { EntryKind::File },
        size: if item.is_dir { 0 } else { item.size },
        mtime: item.mtime,
    }
}

fn parse_item(v: &Value, is_dir: bool) -> Item {
    let id = v.get("id").map(val_str).unwrap_or_default();
    let name = v.get("name").map(val_str).unwrap_or_default();
    let size = v
        .get("size")
        .and_then(|x| x.as_u64().or_else(|| val_str(x).parse().ok()))
        .unwrap_or(0);
    let time = v
        .get("lastOpTime")
        .or_else(|| v.get("createDate"))
        .map(val_str)
        .unwrap_or_default();
    Item {
        id,
        name,
        is_dir,
        size,
        mtime: parse_time(&time),
    }
}

fn parse_time(text: &str) -> i64 {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let num = |a: usize, b: usize| -> Option<i64> { text.get(a..b)?.parse().ok() };
    let y = match num(0, 4) { Some(v) => v, None => return 0 };
    let mo = match num(5, 7) { Some(v) => v, None => return 0 };
    let d = match num(8, 10) { Some(v) => v, None => return 0 };
    let h = match num(11, 13) { Some(v) => v, None => return 0 };
    let mi = match num(14, 16) { Some(v) => v, None => return 0 };
    let se = match num(17, 19) { Some(v) => v, None => return 0 };
    days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - 8 * 3600
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn normalize(path: &str) -> String {
    let mut parts = Vec::new();
    for p in path.split('/') {
        if p.is_empty() || p == "." {
            continue;
        }
        if p == ".." {
            parts.pop();
        } else {
            parts.push(p);
        }
    }
    format!("/{}", parts.join("/"))
}

fn val_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn value_str(v: Option<&Value>) -> String {
    v.map(val_str).unwrap_or_default()
}

fn session_expired(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.contains("userSessionBO is null")
        || text.contains("InvalidSessionKey")
        || text.contains("session expired")
}

fn check_api_error(body: &[u8]) -> Result<(), String> {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Ok(());
    };
    let res_code = value_str(v.get("res_code"));
    if !res_code.is_empty() && res_code != "0" {
        let msg = v
            .get("res_message")
            .map(val_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        return Err(format!("天翼云盘错误：{res_code} {msg}"));
    }
    let code = value_str(v.get("code"));
    if !code.is_empty() && code != "SUCCESS" && code != "0" {
        let msg = v
            .get("msg")
            .or_else(|| v.get("message"))
            .map(val_str)
            .unwrap_or_default();
        return Err(format!("天翼云盘错误：{code} {msg}"));
    }
    let err_code = value_str(v.get("errorCode"));
    if !err_code.is_empty() {
        let msg = v.get("errorMsg").map(val_str).unwrap_or_default();
        return Err(format!("天翼云盘错误：{err_code} {msg}"));
    }
    let error = value_str(v.get("error"));
    if !error.is_empty() {
        let msg = v.get("message").map(val_str).unwrap_or_default();
        return Err(format!("天翼云盘错误：{error} {msg}"));
    }
    Ok(())
}

fn client_suffix() -> Vec<(&'static str, String)> {
    vec![
        ("clientType", "TELEPC".to_string()),
        ("version", VERSION.to_string()),
        ("channelId", "web_cloud.189.cn".to_string()),
        ("rand", format!("{}_{}", rand::random::<u64>() % 100000, rand::random::<u64>() % 10_000_000_000)),
    ]
}

fn add_query(url: &str, pairs: &[(&str, String)]) -> String {
    let Ok(mut u) = Url::parse(url) else {
        return url.to_string();
    };
    {
        let mut q = u.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    u.to_string()
}

fn encode_pairs(pairs: &[(&str, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn aes_ecb_encrypt(data: &str, key: &[u8]) -> Result<String, String> {
    if key.len() < 16 {
        return Err("sessionSecret 太短".to_string());
    }
    let cipher = Aes128::new_from_slice(&key[..16]).map_err(|e| e.to_string())?;
    let mut buf = data.as_bytes().to_vec();
    let pad = 16 - (buf.len() % 16);
    buf.extend(std::iter::repeat(pad as u8).take(pad));
    for chunk in buf.chunks_exact_mut(16) {
        let block = GenericArray::from_mut_slice(chunk);
        cipher.encrypt_block(block);
    }
    Ok(hex::encode_upper(buf))
}

fn query_escape(text: &str) -> String {
    let mut out = String::new();
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    for x in &mut b {
        *x = rand::random::<u8>();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn part_size(size: u64) -> u64 {
    const DEFAULT: u64 = 10 * 1024 * 1024;
    if size > DEFAULT * 2 * 999 {
        let parts = (size as f64 / 1999.0 / DEFAULT as f64).ceil() as u64;
        parts.max(5) * DEFAULT
    } else if size > DEFAULT * 999 {
        DEFAULT * 2
    } else {
        DEFAULT
    }
}

fn random_suffix() -> String {
    let mut bytes = [0u8; 8];
    for b in &mut bytes {
        *b = rand::random::<u8>();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn extract_attr(body: &str, key: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = body[start..].find(key) {
        let at = start + pos;
        // 只在独立名字处匹配：挡住 data-lt= 与 default= 这类子串误命中。
        let boundary = at == 0 || {
            let prev = bytes[at - 1];
            !(prev.is_ascii_alphanumeric() || prev == b'-' || prev == b'_')
        };
        if boundary {
            let mut i = at + key.len();
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i] as char;
                    i += 1;
                    let end = body[i..].find(quote)?;
                    return Some(body[i..i + end].to_string());
                }
            }
        }
        start = at + key.len();
    }
    None
}

fn extract_quoted_value(body: &str, key: &str) -> Option<String> {
    for needle in [format!("'{key}'"), format!("\"{key}\"")] {
        if let Some(value) = extract_quoted_value_after(body, &needle) {
            return Some(value);
        }
    }
    None
}

fn extract_quoted_value_after(body: &str, needle: &str) -> Option<String> {
    let pos = body.find(needle)?;
    let rest = &body[pos + needle.len()..];
    let vpos = rest.find("value")?;
    let rest = &rest[vpos + 5..];
    let eq = rest.find('=')?;
    let rest = rest[eq + 1..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let end = rest[1..].find(quote)?;
    Some(rest[1..1 + end].to_string())
}


// 让测试可以替换的常量占位（未使用，保持链接）。
#[allow(dead_code)]
const _KEEP: &str = API_URL;
#[allow(dead_code)]
const _KEEP_UPLOAD: &str = UPLOAD_URL;

fn format_local_date(t: SystemTime) -> String {
    let dur = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let total_ms = dur.as_millis() as i64 + 8 * 3600 * 1000;
    let ms = total_ms.rem_euclid(1000);
    let secs = total_ms.div_euclid(1000);
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{:03}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60,
        ms
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
fn token_key(username: &str) -> String {
    let name = if username.trim().is_empty() { "default" } else { username.trim() };
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// 插件数据目录：插件装在 `<app>/plugins/fsc-tianyi.exe` 时和界面共用 `<app>/data/tianyi`，
/// 这样界面“删除账号”能清掉这里的令牌；插件不在 plugins 子目录就直接放 `data/tianyi`。
fn token_path(username: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let base = match exe_dir.parent() {
        Some(parent) if exe_dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("plugins")) => parent.to_path_buf(),
        _ => exe_dir.to_path_buf(),
    };
    let dir = base.join("data").join("tianyi");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join(format!("{}.tok", token_key(username))))
}

fn load_tokens(username: &str) -> (String, String) {
    let Some(path) = token_path(username) else {
        return (String::new(), String::new());
    };
    let Ok(blob) = std::fs::read(path) else {
        return (String::new(), String::new());
    };
    let root = fsc_core::builtin_root_key();
    let aad = format!("tianyi-token:{}", username.trim());
    let Ok(plain) = fsc_core::open_blob(&root, aad.as_bytes(), &blob) else {
        return (String::new(), String::new());
    };
    let Ok(v) = serde_json::from_slice::<Value>(&plain) else {
        return (String::new(), String::new());
    };
    (
        v.get("access").map(val_str).unwrap_or_default(),
        v.get("refresh").map(val_str).unwrap_or_default(),
    )
}

fn save_tokens(username: &str, session: &Session) {
    if session.access_token.is_empty() && session.refresh_token.is_empty() {
        return;
    }
    let Some(path) = token_path(username) else {
        return;
    };
    let root = fsc_core::builtin_root_key();
    let aad = format!("tianyi-token:{}", username.trim());
    let data = serde_json::json!({
        "access": session.access_token,
        "refresh": session.refresh_token,
    })
    .to_string();
    let blob = fsc_core::seal_blob(&root, aad.as_bytes(), data.as_bytes());
    let _ = std::fs::write(path, blob);
}