//! 百度网盘开放平台 OAuth：应用凭据配置（data\baidu\config.json）、设备码登录、令牌刷新，
//! 以及设备码二维码的本地兜底渲染。令牌交换/刷新都走 openapi.baidu.com/oauth/2.0。

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};

use crate::{enc, now_secs, raw_http, Agent};

const OPENAPI: &str = "https://openapi.baidu.com/oauth/2.0";
const SCOPE: &str = "basic,netdisk";

/// 控制台创建应用后拿到的凭据；`app_name` 是应用名称，即沙盒目录 `/apps/<app_name>`。
#[derive(Clone, Debug)]
pub(crate) struct AppConfig {
    pub app_key: String,
    pub secret_key: String,
    pub app_name: String,
}

pub(crate) fn channel_data_dir() -> Result<PathBuf, String> {
    let dir = std::env::var("FSC_DATA_DIR").map_err(|_| "未设置插件数据目录（FSC_DATA_DIR）".to_string())?;
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("未设置插件数据目录（FSC_DATA_DIR）".to_string());
    }
    let path = PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&path);
    Ok(path)
}

pub(crate) fn config_path() -> Result<PathBuf, String> {
    Ok(channel_data_dir()?.join("config.json"))
}

fn config_hint(path: &Path) -> String {
    format!(
        "未配置百度网盘开放平台应用：请填写 AppKey / SecretKey / 应用名称（在 pan.baidu.com/union 控制台「应用详情」查看；只需 AppKey、SecretKey 与应用名称，AppID/SignKey 不用填），保存后再点「扫码授权」。也可手工写入 {}。",
        path.display()
    )
}

pub(crate) fn load_config() -> Result<AppConfig, String> {
    let path = config_path()?;
    let text = std::fs::read_to_string(&path).map_err(|_| config_hint(&path))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{} 不是合法 JSON：{e}", path.display()))?;
    let pick = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = v.get(*k).and_then(Value::as_str) {
                let s = s.trim();
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
        String::new()
    };
    let app_key = pick(&["app_key", "appKey", "client_id"]);
    let secret_key = pick(&["secret_key", "secretKey", "client_secret"]);
    let app_name = pick(&["app_name", "appName"]);
    if app_key.is_empty() || secret_key.is_empty() || app_name.is_empty() {
        return Err(config_hint(&path));
    }
    Ok(AppConfig {
        app_key,
        secret_key,
        app_name,
    })
}

/// 把关联系式填写（或校验通过）的应用凭据写入 data\baidu\config.json（先写临时文件再改名）。
pub(crate) fn save_config(cfg: &AppConfig) -> Result<PathBuf, String> {
    let path = config_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建插件数据目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(&json!({
        "app_key": cfg.app_key,
        "secret_key": cfg.secret_key,
        "app_name": cfg.app_name,
    }))
    .map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("保存应用配置失败：{e}"))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path).map_err(|e| format!("保存应用配置失败：{e}"))?;
    }
    Ok(path)
}

/// OAuth 令牌三元组。`expires_at` 为 Unix 秒；0 表示未知（手动令牌），交给服务端判失效后再刷新。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
}

impl Tokens {
    pub fn to_json(&self) -> Value {
        json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "expires_at": self.expires_at,
        })
    }

    pub fn from_json(v: &Value) -> Option<Tokens> {
        let access_token = v
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if access_token.is_empty() {
            return None;
        }
        Some(Tokens {
            access_token,
            refresh_token: v
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            expires_at: v.get("expires_at").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

/// 设备码申请结果（`GET /oauth/2.0/device/code?response_type=device_code`）。
#[derive(Clone, Debug)]
pub(crate) struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub qrcode_url: String,
    pub expires_in: i64,
    pub interval: u64,
}

/// 轮询设备码换令牌的结果。
pub(crate) enum DevicePoll {
    Pending,
    SlowDown,
    Expired,
    Declined,
    Granted(Tokens),
}

fn parse_json(reply: &crate::Reply) -> Result<Value, String> {
    serde_json::from_slice(&reply.body).map_err(|_| {
        let text = String::from_utf8_lossy(&reply.body);
        let snippet: String = text.chars().take(160).collect();
        format!("百度授权接口返回异常（HTTP {}）：{snippet}", reply.status)
    })
}

fn error_text(v: &Value, fallback: &str) -> String {
    let err = v.get("error").and_then(Value::as_str).unwrap_or(fallback);
    let desc = v
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    if desc.is_empty() {
        err.to_string()
    } else {
        format!("{err}（{desc}）")
    }
}

/// 申请设备码：用户在浏览器/百度 App 里输入给出的 user_code 并同意授权。
pub(crate) fn device_code_start(agent: &Agent, cfg: &AppConfig) -> Result<DeviceCode, String> {
    let url = format!(
        "{OPENAPI}/device/code?response_type=device_code&client_id={}&scope={}",
        enc(&cfg.app_key),
        enc(SCOPE)
    );
    let reply = raw_http(agent, "GET", &url, &[], None)?;
    let v = parse_json(&reply)?;
    if v.get("error").is_some() || v.get("device_code").is_none() {
        return Err(format!("获取百度设备码失败：{}", error_text(&v, "缺少 device_code")));
    }
    Ok(DeviceCode {
        device_code: v
            .get("device_code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        user_code: v
            .get("user_code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        verification_url: v
            .get("verification_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("https://openapi.baidu.com/device")
            .to_string(),
        qrcode_url: v
            .get("qrcode_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        expires_in: v.get("expires_in").and_then(Value::as_i64).unwrap_or(300),
        interval: v.get("interval").and_then(Value::as_u64).unwrap_or(5).max(2),
    })
}

/// 用设备码换令牌（`grant_type=device_token`）；未授权时返回 Pending / SlowDown 等状态。
pub(crate) fn device_code_poll(
    agent: &Agent,
    cfg: &AppConfig,
    device_code: &str,
) -> Result<DevicePoll, String> {
    let url = format!(
        "{OPENAPI}/token?grant_type=device_token&code={}&client_id={}&client_secret={}",
        enc(device_code),
        enc(&cfg.app_key),
        enc(&cfg.secret_key)
    );
    let reply = raw_http(agent, "GET", &url, &[], None)?;
    let v = parse_json(&reply)?;
    if let Some(token) = v
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let expires_in = v.get("expires_in").and_then(Value::as_i64).unwrap_or(2_592_000);
        return Ok(DevicePoll::Granted(Tokens {
            access_token: token.to_string(),
            refresh_token: v
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            expires_at: now_secs() + expires_in,
        }));
    }
    match v.get("error").and_then(Value::as_str).unwrap_or("") {
        "authorization_pending" => Ok(DevicePoll::Pending),
        "slow_down" => Ok(DevicePoll::SlowDown),
        "expired_token" | "invalid_grant" => Ok(DevicePoll::Expired),
        "access_denied" | "authorization_declined" => Ok(DevicePoll::Declined),
        _ => Err(format!("百度授权失败：{}", error_text(&v, "未知错误"))),
    }
}

/// 用 refresh_token 换新 access_token（百度可能同时下发新的 refresh_token，缺省沿用旧的）。
pub(crate) fn refresh_tokens(agent: &Agent, cfg: &AppConfig, refresh_token: &str) -> Result<Tokens, String> {
    let url = format!(
        "{OPENAPI}/token?grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
        enc(refresh_token),
        enc(&cfg.app_key),
        enc(&cfg.secret_key)
    );
    let reply = raw_http(agent, "GET", &url, &[], None)?;
    let v = parse_json(&reply)?;
    let Some(token) = v
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(format!("刷新百度令牌失败：{}", error_text(&v, "未返回 access_token")));
    };
    let expires_in = v.get("expires_in").and_then(Value::as_i64).unwrap_or(2_592_000);
    let next_refresh = v
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(refresh_token)
        .to_string();
    Ok(Tokens {
        access_token: token.to_string(),
        refresh_token: next_refresh,
        expires_at: now_secs() + expires_in,
    })
}

/// 拉取百度返回的二维码图片（`qrcode_url`）转成 data URL；失败返回 None 由调用方用本地二维码兜底。
pub(crate) fn fetch_qr_image(agent: &Agent, url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let headers = vec![
        ("Accept".to_string(), "image/*,*/*;q=0.8".to_string()),
        ("User-Agent".to_string(), "pan.baidu.com".to_string()),
    ];
    let reply = raw_http(agent, "GET", url, &headers, None).ok()?;
    if reply.status >= 400 || reply.body.is_empty() || reply.body.len() > 512 * 1024 {
        return None;
    }
    let body = &reply.body;
    let mime = if body.starts_with(b"\x89PNG") {
        "image/png"
    } else if body.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if body.starts_with(b"GIF8") {
        "image/gif"
    } else if body.starts_with(b"<svg") || body.starts_with(b"<?xml") {
        "image/svg+xml"
    } else {
        return None;
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(body);
    Some(format!("data:{mime};base64,{b64}"))
}

/// 把二维码文本渲染成本地生成的 SVG（data URL），不依赖任何在线二维码服务。
pub(crate) fn qr_svg_data_url(content: &str) -> Result<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_json_roundtrip() {
        let t = Tokens {
            access_token: "121.abc".to_string(),
            refresh_token: "122.def".to_string(),
            expires_at: 1_800_000_000,
        };
        assert_eq!(Tokens::from_json(&t.to_json()), Some(t));
        assert!(Tokens::from_json(&json!({})).is_none());
        assert!(Tokens::from_json(&json!({"access_token": "  "})).is_none());
        // 缺 refresh_token / expires_at 时按空串 / 0 兜底
        assert_eq!(
            Tokens::from_json(&json!({"access_token": "x"})),
            Some(Tokens {
                access_token: "x".to_string(),
                refresh_token: String::new(),
                expires_at: 0,
            })
        );
    }
}
