//! 新版边缘加密通道 dx150-edge-v1。
//!
//! 按站点路由选择通道，先 ECDH 握手，再用 AES-256-GCM 收发信封。

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64U};
use base64::Engine as _;
use hkdf::Hkdf;
use once_cell::sync::Lazy;
use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::PublicKey;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const PROTOCOL: &str = "dx150-edge-v1";
const MAX_SEQ: u32 = 16384;
const SCOPES: [&str; 4] = ["user", "playback", "dynamic", "public"];

struct Session {
    info: String,
    kid: String,
    sid: String,
    seq: u32,
    offset: i64,
    expires: i64,
    req: Aes256Gcm,
    res: Aes256Gcm,
}

static SESSIONS: Lazy<HashMap<&str, tokio::sync::Mutex<Option<Session>>>> = Lazy::new(|| {
    SCOPES.into_iter().map(|scope| (scope, tokio::sync::Mutex::new(None))).collect()
});
static ROUTES: Lazy<Mutex<Option<Value>>> = Lazy::new(|| Mutex::new(None));

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn b64u(bytes: &[u8]) -> String {
    B64U.encode(bytes)
}

/// 响应体内的 base64（标准表，是否补齐都接受）。
fn unb64_std(s: &str) -> Result<Vec<u8>, String> {
    let t = s.trim_end_matches('=');
    B64.decode(s)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(t))
        .map_err(|_| "加密响应编码无效".to_string())
}

/// 握手/密文用的 base64url（无补齐）。
fn unb64_url(s: &str) -> Result<Vec<u8>, String> {
    B64U.decode(s.trim_end_matches('=')).map_err(|_| "加密响应编码无效".to_string())
}

async fn post_json(path: &str, body: &Value) -> Result<Value, String> {
    let url = format!("{}{path}", crate::net::BASE);
    let resp = crate::net::client()
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Referer", format!("{}/", crate::net::BASE))
        .json(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    parse_response(i64::from(status.as_u16()), &text)
}

fn parse_response(status: i64, text: &str) -> Result<Value, String> {
    if matches!(status, 401 | 403) {
        return Err("401".into());
    }
    if !(200..300).contains(&status) {
        if let Ok(v) = serde_json::from_str::<Value>(text) {
            if let Some(msg) = v["msg"].as_str().or(v["error"].as_str()).filter(|s| !s.is_empty()) {
                return Err(format!("HTTP {status}: {}", msg.chars().take(160).collect::<String>()));
            }
        }
        return Err(format!("HTTP {status}"));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_auth_errors_and_handles_multibyte_messages() {
        for status in [401, 403] {
            assert_eq!(parse_response(status, ""), Err("401".into()));
        }
        let msg = "服务维护中".repeat(15);
        let body = json!({"msg": msg}).to_string();
        assert_eq!(parse_response(503, &body), Err(format!("HTTP 503: {msg}")));
    }
}

async fn open(scope: &'static str) -> Result<Session, String> {
    let secret = EphemeralSecret::random(&mut rand::rngs::OsRng);
    let client_pub = secret.public_key().to_encoded_point(false).as_bytes().to_vec();
    let hello = post_json(
        &format!("/api/{scope}/request"),
        &json!({ "v": 1, "type": "hello", "client_pub": b64u(&client_pub) }),
    )
    .await?;

    let kid = hello.get("kid").and_then(|v| v.as_str()).ok_or("加密握手响应无效")?.to_string();
    let sid = hello.get("sid").and_then(|v| v.as_str()).ok_or("加密握手响应无效")?.to_string();
    let site = hello.get("site").and_then(|v| v.as_str()).ok_or("加密握手响应无效")?.to_string();
    let server_time = hello.get("server_time").and_then(|v| v.as_i64()).ok_or("加密握手响应无效")?;
    let expires_at = hello.get("expires_at").and_then(|v| v.as_i64()).ok_or("加密握手响应无效")?;
    let server_pub = unb64_url(hello.get("server_pub").and_then(|v| v.as_str()).ok_or("加密握手响应无效")?)?;
    let salt = unb64_url(hello.get("salt").and_then(|v| v.as_str()).ok_or("加密握手响应无效")?)?;
    if salt.len() != 32 {
        return Err("加密握手响应无效".to_string());
    }

    let peer = PublicKey::from_sec1_bytes(&server_pub).map_err(|_| "加密握手响应无效".to_string())?;
    let shared = secret.diffie_hellman(&peer);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared.raw_secret_bytes().as_slice());
    let info = format!("{PROTOCOL}\n{scope}\n{site}\n{kid}\n{sid}");
    let mut req_key = [0u8; 32];
    let mut res_key = [0u8; 32];
    hk.expand(format!("{info}\nreq").as_bytes(), &mut req_key).map_err(|_| "派生密钥失败")?;
    hk.expand(format!("{info}\nres").as_bytes(), &mut res_key).map_err(|_| "派生密钥失败")?;

    let local = now();
    Ok(Session {
        info,
        kid,
        sid,
        seq: 0,
        offset: server_time - local,
        expires: local + (expires_at - server_time).max(0),
        req: Aes256Gcm::new_from_slice(&req_key).map_err(|_| "派生密钥失败")?,
        res: Aes256Gcm::new_from_slice(&res_key).map_err(|_| "派生密钥失败")?,
    })
}

fn nonce(seq: u32) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// 走加密通道调用一次接口，返回接口原始信封（{data,status,msg}）。
pub async fn call(method: &str, path: &str, body: Option<&Value>, token: Option<&str>) -> Result<Value, String> {
    let scope = scope_for(method, path).await;
    // 同一会话按序发送；响应未验证或任务被取消时丢弃会话，避免重复使用 nonce。
    let mut slot = SESSIONS[scope].lock().await;
    let mut s = match slot.take() {
        Some(s) if s.expires > now() + 5 && s.seq < MAX_SEQ => s,
        _ => open(scope).await?,
    };
    let seq = s.seq + 1;
    let ts = now() + s.offset;
    let iv = nonce(seq);
    let aad = |dir: &str| format!("{}\n{dir}\n{seq}\n{ts}", s.info).into_bytes();

    let mut request = json!({
        "method": method,
        "path": path,
        "body": body.map(|b| B64.encode(serde_json::to_vec(b).unwrap_or_default())).unwrap_or_default(),
        "content_type": if body.is_some() { "application/json" } else { "" },
    });
    if let Some(b) = body {
        if let Some(obj) = request.as_object_mut() {
            obj.insert("content_type".into(), json!("application/json"));
        }
        let _ = b;
    }
    let mut packet = json!({ "request": request });
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        packet["authorization"] = json!(format!("Bearer {t}"));
    }

    let plain = serde_json::to_vec(&packet).map_err(|e| e.to_string())?;
    let cipher = s
        .req
        .encrypt(Nonce::from_slice(&iv), Payload { msg: &plain, aad: &aad("req") })
        .map_err(|_| "加密请求失败".to_string())?;

    let outer = post_json(
        &format!("/api/{scope}/request"),
        &json!({ "v": 1, "type": "call", "kid": s.kid, "sid": s.sid, "seq": seq, "ts": ts, "ciphertext": b64u(&cipher) }),
    )
    .await
    .map_err(|e| {
        eprintln!("[edge] outer call failed: {e}");
        e
    })?;

    if outer.get("type").and_then(|v| v.as_str()) != Some("result") {
        let code = outer.get("error").and_then(|v| v.as_str()).unwrap_or("加密接口请求失败");
        return Err(code.to_string());
    }
    if outer.get("seq").and_then(|v| v.as_u64()) != Some(seq as u64) {
        return Err("加密接口响应不匹配".to_string());
    }

    let raw = unb64_url(outer.get("ciphertext").and_then(|v| v.as_str()).ok_or("加密接口响应不匹配")?)?;
    let plain = s
        .res
        .decrypt(Nonce::from_slice(&iv), Payload { msg: &raw, aad: &aad("res") })
        .map_err(|_| "解密响应失败".to_string())?;
    let inner: Value = serde_json::from_slice(&plain).map_err(|_| "加密接口响应格式无效".to_string())?;

    s.seq = seq;
    *slot = Some(s);

    let status = inner.get("status").and_then(|v| v.as_i64()).unwrap_or(0);
    let bytes = unb64_std(inner["body"].as_str().unwrap_or(""))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "加密响应正文不是 UTF-8".to_string())?;
    parse_response(status, text)
}

/// 从站点首页的 __cloudfrontCompat 里取加密路由表（取一次缓存）。
async fn routes() -> Option<Value> {
    if let Some(v) = ROUTES.lock().unwrap().as_ref() {
        return Some(v.clone());
    }
    let url = format!("{}/", crate::net::BASE);
    let html = crate::net::client().get(&url).send().await.ok()?.text().await.ok()?;
    let at = html.find("\"encryptedAPIRoutes\"")?;
    let start = html[..at].rfind('{')?;
    let bytes = html.as_bytes();
    let mut depth = 0i32;
    let mut end = start;
    for (i, ch) in bytes.iter().enumerate().skip(start) {
        match ch {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let snippet = &html[start..end];
    let cfg: Value = serde_json::from_str(snippet).ok()?;
    let table = cfg.get("encryptedAPIRoutes")?.clone();
    *ROUTES.lock().unwrap() = Some(table.clone());
    Some(table)
}

fn matches(pattern: &str, method: &str, segs: &[&str]) -> bool {
    let mut it = pattern.splitn(2, ' ');
    let pm = it.next().unwrap_or("");
    let pp = it.next().unwrap_or("");
    if pm != method {
        return false;
    }
    let ps: Vec<&str> = pp.split('/').collect();
    if ps.len() != segs.len() {
        return false;
    }
    ps.iter().zip(segs).all(|(p, s)| p.starts_with(':') || p == s)
}

async fn scope_for(method: &str, path: &str) -> &'static str {
    let m = if method.eq_ignore_ascii_case("HEAD") { "GET" } else { method };
    let no_query = path.split('?').next().unwrap_or(path);
    let segs: Vec<&str> = no_query.split('/').collect();
    if let Some(table) = routes().await {
        for scope in SCOPES {
            if let Some(list) = table.get(scope).and_then(|v| v.as_array()) {
                for entry in list.iter().filter_map(|v| v.as_str()) {
                    if matches(entry, m, &segs) {
                        if scope == "public" && path.contains("sort=random") {
                            return "dynamic";
                        }
                        return scope;
                    }
                }
            }
        }
    }
    "public"
}
