use std::path::Path;

#[test]
#[ignore = "联网探测插件 auth 协议（会触发官方风控/假账号）"]
fn plugin_auth_probe() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/plugins");
    // 蓝奏云账号密码登录（错误账号）
    let lz = fsc_plugin::Plugin::spawn(&base.join("fsc-lanzou.exe")).expect("spawn lanzou");
    match lz.auth("login_account", serde_json::json!({"username":"fsc_probe_nonexistent_user_xyz","password":"wrongpassword123"})) {
        Ok(v) => println!("[lanzou auth] unexpectedly ok: {v}"),
        Err(e) => println!("[lanzou auth] error (expected): {e}"),
    }
    // 阿里云盘二维码 + 短信（假手机号触发风控返回 captcha 对象）
    let ali = fsc_plugin::Plugin::spawn(&base.join("fsc-aliyun.exe")).expect("spawn aliyun");
    let qr = ali.auth("qr_start", serde_json::json!({})).expect("qr_start");
    let img = qr.get("image").and_then(|v| v.as_str()).unwrap_or("");
    println!("[aliyun auth] qr_start image_prefix={}", &img[..img.len().min(30)]);
    let poll = ali.auth("qr_poll", serde_json::json!({})).expect("qr_poll");
    println!("[aliyun auth] qr_poll status={}", poll.get("status").and_then(|v| v.as_str()).unwrap_or(""));
    let sms = ali.auth("sms_send", serde_json::json!({"phone":"13800000000"}));
    match sms {
        Ok(v) => println!("[aliyun auth] sms_send ok status={} keys={}", v.get("status").and_then(|x|x.as_str()).unwrap_or(""), v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default()),
        Err(e) => println!("[aliyun auth] sms_send error: {e}"),
    }
    let _ = ali.auth("cancel", serde_json::json!({}));

    // 夸克网盘：二维码 / 微信二维码 / 短信（假手机号只触发滑块要求，不发真实短信）
    let qk = fsc_plugin::Plugin::spawn(&base.join("fsc-quark.exe")).expect("spawn quark");
    match qk.auth("qr_start", serde_json::json!({})) {
        Ok(v) => {
            let img = v.get("image").and_then(|x| x.as_str()).unwrap_or("");
            println!("[quark auth] qr_start image_prefix={} len={}", &img[..img.len().min(40)], img.len());
            match qk.auth("qr_poll", serde_json::json!({})) {
                Ok(p) => println!("[quark auth] qr_poll status={} msg={}", p.get("status").and_then(|x| x.as_str()).unwrap_or(""), p.get("message").and_then(|x| x.as_str()).unwrap_or("")),
                Err(e) => println!("[quark auth] qr_poll error: {e}"),
            }
        }
        Err(e) => println!("[quark auth] qr_start error: {e}"),
    }
    let _ = qk.auth("cancel", serde_json::json!({}));
    match qk.auth("wechat_start", serde_json::json!({})) {
        Ok(v) => {
            let img = v.get("image").and_then(|x| x.as_str()).unwrap_or("");
            println!("[quark auth] wechat_start image_prefix={} len={}", &img[..img.len().min(40)], img.len());
            match qk.auth("wechat_poll", serde_json::json!({})) {
                Ok(p) => println!("[quark auth] wechat_poll status={} msg={}", p.get("status").and_then(|x| x.as_str()).unwrap_or(""), p.get("message").and_then(|x| x.as_str()).unwrap_or("")),
                Err(e) => println!("[quark auth] wechat_poll error: {e}"),
            }
        }
        Err(e) => println!("[quark auth] wechat_start error: {e}"),
    }
    let _ = qk.auth("cancel", serde_json::json!({}));
    match qk.auth("sms_send", serde_json::json!({"phone":"123"})) {
        Ok(v) => println!("[quark auth] sms_send bad phone ok: {v}"),
        Err(e) => println!("[quark auth] sms_send bad phone error: {e}"),
    }
    match qk.auth("sms_send", serde_json::json!({"phone":"13800138000"})) {
        Ok(v) => println!("[quark auth] sms_send status={} msg={} keys={}", v.get("status").and_then(|x|x.as_str()).unwrap_or(""), v.get("message").and_then(|x|x.as_str()).unwrap_or(""), v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default()),
        Err(e) => println!("[quark auth] sms_send error: {e}"),
    }
    let _ = qk.auth("cancel", serde_json::json!({}));
}
