use md5::{Digest, Md5};
use pclr_platform::{protect_local_bytes, unprotect_local_bytes};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Built-in public Microsoft Live / Xbox client ID (zero configuration required for users).
const LIVE_PUBLIC_CLIENT_ID: &str = "00000000441cc96b";
const LIVE_SCOPE: &str = "service::user.auth.xboxlive.com::MBI_SSL";

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),
    #[error("文件读写失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("数据解析失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("认证失败: {0}")]
    AuthFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountKind {
    Offline,
    Microsoft,
}

impl AccountKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Offline => "离线模式",
            Self::Microsoft => "微软正版已登录",
        }
    }

    pub fn mc_user_type(&self) -> &'static str {
        match self {
            Self::Offline => "legacy",
            Self::Microsoft => "msa",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub username: String,
    pub uuid: String,
    pub kind: AccountKind,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_at_unix: u64,
}

impl Account {
    pub fn new_offline(username: impl Into<String>) -> Self {
        let name = username.into().trim().to_string();
        let safe_name = if name.is_empty() {
            "Steve".to_string()
        } else {
            name
        };
        let uuid = offline_uuid(&safe_name);
        Self {
            id: format!("offline:{safe_name}"),
            username: safe_name,
            uuid,
            kind: AccountKind::Offline,
            access_token: "0".to_string(),
            refresh_token: None,
            expires_at_unix: 0,
        }
    }

    pub fn avatar_letter(&self) -> String {
        self.username
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "S".to_string())
    }
}

/// Computes the official Minecraft Offline UUID v3 (`MD5("OfflinePlayer:" + name)`),
/// returned as a 32-character lowercase hex string.
pub fn offline_uuid(username: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{username}").as_bytes());
    let mut bytes: [u8; 16] = hasher.finalize().into();
    bytes[6] = (bytes[6] & 0x0f) | 0x30; // Version 3
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 Variant
    hex::encode(bytes)
}

/// Encrypted portable account vault stored strictly at `<PCLR_ROOT>\PCLR\accounts.dat`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountStore {
    pub accounts: Vec<Account>,
}

impl AccountStore {
    pub fn load(path: &Path) -> Self {
        let loaded = std::fs::read(path)
            .ok()
            .and_then(|raw| unprotect_local_bytes(&raw))
            .and_then(|plain| serde_json::from_slice::<Self>(&plain).ok());

        let mut store = loaded.unwrap_or_default();
        if store.accounts.is_empty() {
            store.accounts.push(Account::new_offline("Steve"));
        }
        store
    }

    pub fn save(&self, path: &Path) -> Result<(), AuthError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let plain = serde_json::to_vec(self)?;
        let protected = protect_local_bytes(&plain);
        std::fs::write(path, protected)?;
        Ok(())
    }

    pub fn upsert(&mut self, account: Account) {
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == account.id) {
            *existing = account;
        } else {
            self.accounts.push(account);
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodePrompt {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default = "default_interval")]
    pub interval: u64,
    #[serde(default = "default_expires")]
    pub expires_in: u64,
}

fn default_interval() -> u64 {
    5
}
fn default_expires() -> u64 {
    900
}

fn http_client() -> Result<reqwest::Client, AuthError> {
    Ok(reqwest::Client::builder()
        .user_agent("PCLR/0.1 (Plain Craft Launcher Rust)")
        .timeout(Duration::from_secs(30))
        .build()?)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Step 1: Zero-configuration Microsoft Live Device Code request.
pub async fn request_microsoft_device_code() -> Result<DeviceCodePrompt, AuthError> {
    let client = http_client()?;
    let resp = client
        .post("https://login.live.com/oauth20_connect.srf")
        .form(&[
            ("client_id", LIVE_PUBLIC_CLIENT_ID),
            ("scope", LIVE_SCOPE),
            ("response_type", "device_code"),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AuthError::AuthFailed(format!("申请微软登录码失败: {body}")));
    }
    Ok(resp.json::<DeviceCodePrompt>().await?)
}

/// Step 2: Polls Microsoft Live token endpoint until user completes login in browser,
/// then completes Xbox Live -> XSTS -> Minecraft Java profile authentication.
pub async fn poll_and_complete_microsoft_login(
    prompt: &DeviceCodePrompt,
) -> Result<Account, AuthError> {
    let client = http_client()?;
    let interval = Duration::from_secs(prompt.interval.max(3));
    let deadline = now_unix() + prompt.expires_in.min(600);

    loop {
        if now_unix() >= deadline {
            return Err(AuthError::AuthFailed("微软登录超时，请重新点击登录".into()));
        }
        tokio::time::sleep(interval).await;

        let resp = client
            .post("https://login.live.com/oauth20_token.srf")
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", LIVE_PUBLIC_CLIENT_ID),
                ("device_code", prompt.device_code.as_str()),
            ])
            .send()
            .await?;

        let val: serde_json::Value = resp.json().await?;
        if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
            match err {
                "authorization_pending" => continue,
                "slow_down" => {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
                "authorization_declined" => {
                    return Err(AuthError::AuthFailed("你取消了微软登录授权".into()));
                }
                "expired_token" => {
                    return Err(AuthError::AuthFailed("授权码已过期，请重新点击登录".into()));
                }
                other => {
                    return Err(AuthError::AuthFailed(format!("微软 OAuth 返回错误: {other}")));
                }
            }
        }

        let ms_access = val
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AuthError::AuthFailed("未返回微软 access_token".into()))?;
        let ms_refresh = val
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        return exchange_ms_token_to_minecraft(&client, ms_access, ms_refresh).await;
    }
}

/// Silently refreshes an expired Microsoft Minecraft account using its stored refresh token.
pub async fn refresh_microsoft_account(account: &Account) -> Result<Account, AuthError> {
    if account.kind != AccountKind::Microsoft {
        return Ok(account.clone());
    }
    if account.expires_at_unix > now_unix() + 120 {
        return Ok(account.clone());
    }
    let refresh = account
        .refresh_token
        .as_deref()
        .ok_or_else(|| AuthError::AuthFailed("缺少 refresh_token，请重新登录微软账号".into()))?;

    let client = http_client()?;
    let resp = client
        .post("https://login.live.com/oauth20_token.srf")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", LIVE_PUBLIC_CLIENT_ID),
            ("refresh_token", refresh),
            ("scope", LIVE_SCOPE),
        ])
        .send()
        .await?;

    let val: serde_json::Value = resp.json().await?;
    let ms_access = val
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("微软登录态已过期，请重新点击登录".into()))?;
    let next_refresh = val
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| account.refresh_token.clone());

    exchange_ms_token_to_minecraft(&client, ms_access, next_refresh).await
}

async fn exchange_ms_token_to_minecraft(
    client: &reqwest::Client,
    ms_access_token: &str,
    ms_refresh_token: Option<String>,
) -> Result<Account, AuthError> {
    // 1. Xbox Live authentication (try `t=` for Live MBI_SSL first, fallback to raw / `d=`)
    let ticket_candidates = [
        format!("t={ms_access_token}"),
        ms_access_token.to_string(),
        format!("d={ms_access_token}"),
    ];
    let mut xbl_opt: Option<serde_json::Value> = None;
    let mut last_xbl_err = String::from("Xbox Live 认证失败");

    for rps_ticket in &ticket_candidates {
        let xbl_body = serde_json::json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": rps_ticket
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        });
        match client
            .post("https://user.auth.xboxlive.com/user/authenticate")
            .json(&xbl_body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(val) = resp.json::<serde_json::Value>().await {
                    xbl_opt = Some(val);
                    break;
                }
            }
            Ok(resp) => {
                last_xbl_err = format!("Xbox Live HTTP {}", resp.status());
            }
            Err(e) => {
                last_xbl_err = e.to_string();
            }
        }
    }

    let xbl = xbl_opt.ok_or(AuthError::AuthFailed(last_xbl_err))?;

    let xbl_token = xbl
        .get("Token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("Xbox Live 未返回 Token".into()))?;
    let uhs = xbl
        .pointer("/DisplayClaims/xui/0/uhs")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("Xbox Live 未返回 uhs".into()))?;

    // 2. XSTS authorization
    let xsts_body = serde_json::json!({
        "Properties": {
            "SandboxId": "RETAIL",
            "UserTokens": [xbl_token]
        },
        "RelyingParty": "rp://api.minecraftservices.com/",
        "TokenType": "JWT"
    });
    let xsts_resp = client
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .json(&xsts_body)
        .send()
        .await?;
    let xsts: serde_json::Value = xsts_resp.json().await?;
    if let Some(xerr) = xsts.get("XErr").and_then(|v| v.as_u64()) {
        let msg = match xerr {
            2148916233 => "该微软账号尚未创建 Xbox 玩家档案，请先在 xbox.com 登录一次",
            2148916238 => "该账号属于未成年人家庭组账号，需要家长在 Xbox 隐私设置中允许",
            _ => "XSTS 授权失败",
        };
        return Err(AuthError::AuthFailed(format!("{msg} (XErr={xerr})")));
    }
    let xsts_token = xsts
        .get("Token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("XSTS 未返回 Token".into()))?;

    // 3. Minecraft Services login
    let mc_body = serde_json::json!({
        "identityToken": format!("XBL3.0 x={uhs};{xsts_token}")
    });
    let mc_auth: serde_json::Value = client
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&mc_body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mc_access = mc_auth
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("Minecraft 服务未返回 access_token".into()))?;
    let expires_in = mc_auth
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(86400);

    // 4. Fetch Minecraft Profile (username + UUID)
    let profile: serde_json::Value = client
        .get("https://api.minecraftservices.com/minecraft/profile")
        .bearer_auth(mc_access)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let uuid = profile
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("该微软账号似乎未拥有正版 Minecraft Java 版档案".into()))?;
    let username = profile
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::AuthFailed("无法读取正版玩家名称".into()))?;

    Ok(Account {
        id: format!("msa:{uuid}"),
        username: username.to_string(),
        uuid: uuid.to_string(),
        kind: AccountKind::Microsoft,
        access_token: mc_access.to_string(),
        refresh_token: ms_refresh_token,
        expires_at_unix: now_unix() + expires_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_matches_minecraft_v3_spec() {
        let u = offline_uuid("Steve");
        assert_eq!(u.len(), 32);
        // Version 3 nibble at index 12 must be '3'
        assert_eq!(&u[12..13], "3");
        // Deterministic across repeated calls
        assert_eq!(u, offline_uuid("Steve"));
        assert_ne!(u, offline_uuid("Alex"));
    }
}
