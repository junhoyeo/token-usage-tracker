use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::IsTerminal;
use std::io::Write;
use std::path::PathBuf;

const API_TOKEN_ENV_VAR: &str = "TOKSCALE_API_TOKEN";

fn home_dir() -> Result<PathBuf> {
    crate::paths::home_dir().context("Could not determine home directory")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub token: String,
    pub username: String,
    #[serde(rename = "avatarUrl", skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiTokenSource {
    Environment,
    StoredCredentials,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenAuth {
    pub token: String,
    pub username: Option<String>,
    pub source: ApiTokenSource,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    #[serde(rename = "deviceCode")]
    device_code: String,
    #[serde(rename = "userCode")]
    user_code: String,
    #[serde(rename = "verificationUrl")]
    verification_url: String,
    #[serde(rename = "expiresIn")]
    #[allow(dead_code)]
    expires_in: u64,
    interval: u64,
}

#[derive(Debug, Deserialize)]
struct PollResponse {
    status: String,
    token: Option<String>,
    user: Option<UserInfo>,
    #[allow(dead_code)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserInfo {
    username: String,
    #[serde(rename = "avatarUrl")]
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenValidationResponse {
    user: UserInfo,
}

fn get_credentials_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".config/tokscale/credentials.json"))
}

fn ensure_config_dir() -> Result<()> {
    let config_dir = home_dir()?.join(".config/tokscale");

    if !config_dir.exists() {
        fs::create_dir_all(&config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

pub fn save_credentials(credentials: &Credentials) -> Result<()> {
    ensure_config_dir()?;
    let path = get_credentials_path()?;
    let json = serde_json::to_string_pretty(credentials)?;

    crate::commands::usage::helpers::atomic_write_secret(&path, json.as_bytes())?;

    Ok(())
}

pub fn load_credentials() -> Option<Credentials> {
    let path = get_credentials_path().ok()?;
    if !path.exists() {
        return None;
    }

    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Update the saved `credentials.json` username (and optional avatar URL) in
/// place when the server reports that the linked GitHub account was renamed,
/// without touching unrelated credentials or env-sourced tokens.
pub fn sync_stored_credentials_profile(
    expected_token: &str,
    username: &str,
    avatar_url: Option<String>,
) -> bool {
    let trimmed = username.trim();
    if trimmed.is_empty() {
        return false;
    }

    let Some(mut creds) = load_credentials() else {
        return false;
    };
    if creds.token != expected_token {
        return false;
    }

    let mut changed = false;
    if creds.username != trimmed {
        creds.username = trimmed.to_string();
        changed = true;
    }
    if let Some(next_avatar) = avatar_url {
        if creds.avatar_url.as_deref() != Some(next_avatar.as_str()) {
            creds.avatar_url = Some(next_avatar);
            changed = true;
        }
    }

    if !changed {
        return false;
    }

    save_credentials(&creds).is_ok()
}

fn refresh_stored_credentials_from_server(creds: &Credentials) -> Option<Credentials> {
    if tokscale_core::network::is_offline() {
        return None;
    }

    let base_url = get_api_base_url();
    let url = format!("{}/api/auth/token?sync=1", base_url.trim_end_matches('/'));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let payload = rt.block_on(async {
        let client = tokscale_core::http::client_builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .ok()?;
        let response = client
            .get(url)
            .header("Authorization", format!("Bearer {}", creds.token))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<TokenValidationResponse>().await.ok()
    })?;

    let _ = sync_stored_credentials_profile(
        &creds.token,
        &payload.user.username,
        payload.user.avatar_url.clone(),
    );

    Some(Credentials {
        token: creds.token.clone(),
        username: payload.user.username,
        avatar_url: payload.user.avatar_url.or_else(|| creds.avatar_url.clone()),
        created_at: creds.created_at.clone(),
    })
}

pub fn load_api_token_from_env() -> Option<String> {
    let token = std::env::var(API_TOKEN_ENV_VAR).ok()?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

pub fn resolve_api_token() -> Option<ApiTokenAuth> {
    if let Some(token) = load_api_token_from_env() {
        return Some(ApiTokenAuth {
            token,
            username: None,
            source: ApiTokenSource::Environment,
        });
    }

    load_credentials().map(|credentials| ApiTokenAuth {
        token: credentials.token,
        username: Some(credentials.username),
        source: ApiTokenSource::StoredCredentials,
    })
}

pub fn clear_credentials() -> Result<bool> {
    let path = get_credentials_path()?;
    if path.exists() {
        fs::remove_file(path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn get_api_base_url() -> String {
    std::env::var("TOKSCALE_API_URL").unwrap_or_else(|_| "https://tokscale.ai".to_string())
}

fn get_device_name() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string());
    format!("CLI on {}", hostname)
}

#[cfg(target_os = "linux")]
fn has_non_empty_env_var(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
fn should_auto_open_browser() -> bool {
    has_non_empty_env_var("DISPLAY") || has_non_empty_env_var("WAYLAND_DISPLAY")
}

#[cfg(not(target_os = "linux"))]
fn should_auto_open_browser() -> bool {
    true
}

pub(crate) fn open_browser(url: &str) -> bool {
    if !should_auto_open_browser() {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("open").arg(url).spawn().is_ok();
    }

    #[cfg(target_os = "windows")]
    {
        return std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .is_ok();
    }

    #[cfg(target_os = "linux")]
    {
        return std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .is_ok();
    }

    #[allow(unreachable_code)]
    false
}

pub async fn login() -> Result<()> {
    use colored::Colorize;

    if let Some(creds) = load_credentials() {
        println!(
            "\n  {}",
            format!("Already logged in as {}", creds.username.bold()).yellow()
        );
        println!(
            "{}",
            "  Run 'bunx tokscale@latest logout' to sign out first.\n".bright_black()
        );
        return Ok(());
    }

    let base_url = get_api_base_url();

    println!("\n  {}\n", "Tokscale - Login".cyan());
    println!("{}", "  Requesting authorization code...".bright_black());

    let client = tokscale_core::http::client_builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let device_code_response = client
        .post(format!("{}/api/auth/device", base_url))
        .json(&serde_json::json!({
            "deviceName": get_device_name()
        }))
        .send()
        .await?;

    if !device_code_response.status().is_success() {
        anyhow::bail!("Server returned {}", device_code_response.status());
    }

    let device_data: DeviceCodeResponse = device_code_response.json().await?;

    println!();
    println!("{}", "  Open this URL in your browser:".white());
    let url_display = if std::io::stdout().is_terminal() {
        format!(
            "\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\",
            device_data.verification_url, device_data.verification_url
        )
    } else {
        device_data.verification_url.clone()
    };
    println!("{}", format!("  {}\n", url_display).cyan());
    println!("{}", "  Enter this code:".white());
    println!(
        "{}\n",
        format!("  {}", device_data.user_code).green().bold()
    );

    if !open_browser(&device_data.verification_url) {
        println!(
            "{}",
            "  Browser auto-open unavailable in this environment. Continue with the URL above.\n"
                .bright_black()
        );
    }

    println!("{}", "  Waiting for authorization...".bright_black());

    let poll_interval = std::time::Duration::from_secs(device_data.interval);
    let max_attempts = 180;

    for attempt in 0..max_attempts {
        tokio::time::sleep(poll_interval).await;

        let poll_response = client
            .post(format!("{}/api/auth/device/poll", base_url))
            .json(&serde_json::json!({
                "deviceCode": device_data.device_code
            }))
            .send()
            .await;

        match poll_response {
            Ok(response) => {
                if let Ok(data) = response.json::<PollResponse>().await {
                    if data.status == "complete" {
                        if let (Some(token), Some(user)) = (data.token, data.user) {
                            let credentials = Credentials {
                                token,
                                username: user.username.clone(),
                                avatar_url: user.avatar_url,
                                created_at: chrono::Utc::now().to_rfc3339(),
                            };

                            save_credentials(&credentials)?;

                            println!(
                                "\n  {}",
                                format!("Success! Logged in as {}", user.username.bold()).green()
                            );
                            println!(
                                "{}",
                                "  You can now use 'bunx tokscale@latest submit' to share your usage.\n"
                                    .bright_black()
                            );
                            return Ok(());
                        }
                    }

                    if data.status == "expired" {
                        anyhow::bail!("Authorization code expired. Please try again.");
                    }

                    print!("{}", ".".bright_black());
                    use std::io::Write;
                    std::io::stdout().flush()?;
                }
            }
            Err(_) => {
                print!("{}", "!".red());
                use std::io::Write;
                std::io::stdout().flush()?;
            }
        }

        if attempt >= max_attempts - 1 {
            anyhow::bail!("Timeout: Authorization took too long. Please try again.");
        }
    }

    Ok(())
}

pub async fn login_with_token(token: &str) -> Result<()> {
    use colored::Colorize;

    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("API token cannot be empty.");
    }
    if !token.starts_with("tt_") {
        anyhow::bail!("Tokscale API tokens must start with `tt_`.");
    }

    let base_url = get_api_base_url();
    let client = tokscale_core::http::client_builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let response = client
        .get(format!("{}/api/auth/token", base_url))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        let error = body
            .get("error")
            .and_then(|value| value.as_str())
            .unwrap_or("API token validation failed");
        anyhow::bail!("{} ({})", error, status);
    }

    let data: TokenValidationResponse = response.json().await?;
    let credentials = Credentials {
        token: token.to_string(),
        username: data.user.username.clone(),
        avatar_url: data.user.avatar_url,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    save_credentials(&credentials)?;

    println!(
        "\n  {}",
        format!("Success! Logged in as {}", credentials.username.bold()).green()
    );
    println!(
        "{}",
        "  You can now use 'bunx tokscale@latest submit' to share your usage.\n".bright_black()
    );

    Ok(())
}

pub fn logout() -> Result<()> {
    use colored::Colorize;

    let credentials = load_credentials();

    let Some(creds) = credentials else {
        println!("\n  {}\n", "Not logged in.".yellow());
        return Ok(());
    };

    let username = creds.username;
    let cleared = clear_credentials()?;

    if cleared {
        println!(
            "\n  {}\n",
            format!("Logged out from {}", username.bold()).green()
        );
    } else {
        anyhow::bail!("Failed to clear credentials.");
    }

    Ok(())
}

pub fn whoami() -> Result<()> {
    use colored::Colorize;

    let Some(stored_creds) = load_credentials() else {
        println!("\n  {}", "Not logged in.".yellow());
        println!(
            "{}",
            "  Run 'bunx tokscale@latest login' to authenticate.\n".bright_black()
        );
        return Ok(());
    };
    let creds = refresh_stored_credentials_from_server(&stored_creds).unwrap_or(stored_creds);

    println!("\n  {}\n", "Tokscale - Account Info".cyan());
    println!(
        "{}",
        format!("  Username:  {}", creds.username.bold()).white()
    );

    if let Ok(created) = chrono::DateTime::parse_from_rfc3339(&creds.created_at) {
        println!(
            "{}",
            format!("  Logged in: {}", created.format("%Y-%m-%d")).bright_black()
        );
    }

    println!();

    Ok(())
}

/// Build the JSON payload encoded into the login QR code.
///
/// Uses `serde_json` so that usernames or tokens containing `"` / `\` cannot
/// break the payload structure or inject extra fields. Exposed for tests.
pub(crate) fn qr_login_payload(token: &str, username: &str) -> Result<String> {
    serde_json::to_string(&serde_json::json!({
        "token": token,
        "username": username,
    }))
    .context("Failed to encode QR payload")
}

pub fn show_qr(yes: bool) -> Result<()> {
    use colored::Colorize;
    use qrcode::render::unicode;
    use qrcode::QrCode;

    let Some(stored_creds) = load_credentials() else {
        println!("\n  {}", "Not logged in.".yellow());
        println!(
            "{}",
            "  Run 'bunx tokscale@latest login' to authenticate.\n".bright_black()
        );
        return Ok(());
    };
    let creds = refresh_stored_credentials_from_server(&stored_creds).unwrap_or(stored_creds);

    // Anyone who can see the terminal can scan and replay the token: screen
    // shares, recorded demos, office cameras, shoulder surfing. Block unless
    // the user explicitly confirms (or passes --yes for scripted use).
    println!();
    println!(
        "  {}",
        "⚠  This will render your API token as a QR code on screen.".yellow()
    );
    println!(
        "  {}",
        "Anyone who can see your terminal (screen share, recording, camera)".bright_black()
    );
    println!(
        "  {}",
        "can scan it and gain full access to your tokscale account.".bright_black()
    );
    println!();

    if !yes {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("Refusing to render token QR: stdin is not a TTY. Pass --yes to bypass.");
        }
        print!("  Continue? [y/N] ");
        std::io::stdout().flush().ok();
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .context("Failed to read confirmation")?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("\n  {}\n", "Aborted.".bright_black());
            return Ok(());
        }
    }

    let payload = qr_login_payload(&creds.token, &creds.username)?;
    let code = QrCode::new(payload.as_bytes()).context("Failed to generate QR code")?;

    let image = code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build();

    println!("\n  {}\n", "Tokscale - API Token QR Code".cyan());
    println!("  {}\n", "Scan to get your API token:".bright_black());

    for line in image.lines() {
        println!("  {}", line);
    }

    println!("\n  {}: {}\n", "User".bright_black(), creds.username.bold());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    struct TestEnvGuard {
        name: &'static str,
        original: Option<std::ffi::OsString>,
    }

    impl TestEnvGuard {
        fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let original = env::var_os(name);
            unsafe {
                env::set_var(name, value);
            }
            Self { name, original }
        }
    }

    impl Drop for TestEnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => unsafe {
                    env::set_var(self.name, value);
                },
                None => unsafe {
                    env::remove_var(self.name);
                },
            }
        }
    }

    #[cfg(target_os = "linux")]
    struct EnvVarGuard {
        name: &'static str,
        original: Option<std::ffi::OsString>,
    }

    #[cfg(target_os = "linux")]
    impl EnvVarGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let original = env::var_os(name);
            unsafe {
                env::set_var(name, value);
            }
            Self { name, original }
        }

        fn remove(name: &'static str) -> Self {
            let original = env::var_os(name);
            unsafe {
                env::remove_var(name);
            }
            Self { name, original }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => unsafe {
                    env::set_var(self.name, value);
                },
                None => unsafe {
                    env::remove_var(self.name);
                },
            }
        }
    }

    #[test]
    #[serial]
    fn test_get_api_base_url_default() {
        unsafe {
            env::remove_var("TOKSCALE_API_URL");
        }
        assert_eq!(get_api_base_url(), "https://tokscale.ai");
    }

    #[test]
    #[serial]
    fn test_get_api_base_url_custom() {
        unsafe {
            env::set_var("TOKSCALE_API_URL", "https://custom.api.url");
        }
        assert_eq!(get_api_base_url(), "https://custom.api.url");
        unsafe {
            env::remove_var("TOKSCALE_API_URL");
        }
    }

    #[test]
    fn test_credentials_serialization() {
        let creds = Credentials {
            token: "test_token_123".to_string(),
            username: "testuser".to_string(),
            avatar_url: Some("https://example.com/avatar.png".to_string()),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&creds).unwrap();
        let deserialized: Credentials = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.token, creds.token);
        assert_eq!(deserialized.username, creds.username);
        assert_eq!(deserialized.avatar_url, creds.avatar_url);
        assert_eq!(deserialized.created_at, creds.created_at);
    }

    #[test]
    fn test_credentials_serialization_without_avatar() {
        let creds = Credentials {
            token: "test_token_456".to_string(),
            username: "testuser2".to_string(),
            avatar_url: None,
            created_at: "2024-01-02T00:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&creds).unwrap();
        let deserialized: Credentials = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.token, creds.token);
        assert_eq!(deserialized.username, creds.username);
        assert_eq!(deserialized.avatar_url, None);
        assert_eq!(deserialized.created_at, creds.created_at);

        assert!(!json.contains("avatarUrl"));
    }

    #[test]
    #[serial]
    #[cfg(target_os = "linux")]
    fn test_should_not_auto_open_browser_without_desktop_session() {
        let _display = EnvVarGuard::remove("DISPLAY");
        let _wayland = EnvVarGuard::remove("WAYLAND_DISPLAY");

        assert!(!should_auto_open_browser());
    }

    #[test]
    #[serial]
    #[cfg(target_os = "linux")]
    fn test_should_auto_open_browser_with_display() {
        let _display = EnvVarGuard::set("DISPLAY", ":0");
        let _wayland = EnvVarGuard::remove("WAYLAND_DISPLAY");

        assert!(should_auto_open_browser());
    }

    #[test]
    #[serial]
    #[cfg(target_os = "linux")]
    fn test_should_auto_open_browser_with_wayland_display() {
        let _display = EnvVarGuard::remove("DISPLAY");
        let _wayland = EnvVarGuard::set("WAYLAND_DISPLAY", "wayland-0");

        assert!(should_auto_open_browser());
    }

    #[test]
    #[serial]
    fn test_get_credentials_path() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let path = get_credentials_path().unwrap();
        let expected = temp_dir.path().join(".config/tokscale/credentials.json");

        assert_eq!(path, expected);
    }

    #[test]
    #[serial]
    fn test_save_credentials() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let creds = Credentials {
            token: "save_test_token".to_string(),
            username: "saveuser".to_string(),
            avatar_url: Some("https://example.com/save.png".to_string()),
            created_at: "2024-01-03T00:00:00Z".to_string(),
        };

        save_credentials(&creds).unwrap();

        let path = get_credentials_path().unwrap();
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(&path).unwrap();
            let permissions = metadata.permissions();
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }

        let content = fs::read_to_string(&path).unwrap();
        let loaded: Credentials = serde_json::from_str(&content).unwrap();
        assert_eq!(loaded.token, creds.token);
        assert_eq!(loaded.username, creds.username);
    }

    #[test]
    #[serial]
    #[cfg(unix)]
    fn saving_credentials_replaces_public_files_and_does_not_follow_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", dir.path());
        let path = get_credentials_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "old fixture").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let creds = Credentials {
            token: "synthetic-test-token".into(),
            username: "fixture".into(),
            avatar_url: None,
            created_at: "2026-10-09T00:00:00Z".into(),
        };
        save_credentials(&creds).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load_credentials().unwrap().username, "fixture");

        let target = dir.path().join("unrelated-file");
        fs::write(&target, "must remain unchanged").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        save_credentials(&creds).unwrap();
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(target).unwrap(), "must remain unchanged");
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    #[serial]
    fn test_load_credentials() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let creds = Credentials {
            token: "load_test_token".to_string(),
            username: "loaduser".to_string(),
            avatar_url: None,
            created_at: "2024-01-04T00:00:00Z".to_string(),
        };

        save_credentials(&creds).unwrap();

        let loaded = load_credentials().unwrap();

        assert_eq!(loaded.token, creds.token);
        assert_eq!(loaded.username, creds.username);
        assert_eq!(loaded.avatar_url, creds.avatar_url);
        assert_eq!(loaded.created_at, creds.created_at);
    }

    #[test]
    #[serial]
    fn test_load_credentials_nonexistent() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let loaded = load_credentials();
        assert!(loaded.is_none());
    }

    #[test]
    #[serial]
    fn test_clear_credentials() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let creds = Credentials {
            token: "clear_test_token".to_string(),
            username: "clearuser".to_string(),
            avatar_url: None,
            created_at: "2024-01-05T00:00:00Z".to_string(),
        };

        save_credentials(&creds).unwrap();
        let path = get_credentials_path().unwrap();
        assert!(path.exists());

        let cleared = clear_credentials().unwrap();
        assert!(cleared);
        assert!(!path.exists());
    }

    #[test]
    #[serial]
    fn test_clear_credentials_nonexistent() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let cleared = clear_credentials().unwrap();
        assert!(!cleared);
    }

    #[test]
    #[serial]
    fn test_ensure_config_dir() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let config_dir = temp_dir.path().join(".config/tokscale");
        assert!(!config_dir.exists());

        ensure_config_dir().unwrap();

        assert!(config_dir.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(&config_dir).unwrap();
            let permissions = metadata.permissions();
            assert_eq!(permissions.mode() & 0o777, 0o700);
        }
    }

    #[test]
    #[serial]
    fn test_save_and_load_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        let original = Credentials {
            token: "roundtrip_token".to_string(),
            username: "roundtripuser".to_string(),
            avatar_url: Some("https://example.com/roundtrip.png".to_string()),
            created_at: "2024-01-06T12:34:56Z".to_string(),
        };

        save_credentials(&original).unwrap();
        let loaded = load_credentials().unwrap();

        assert_eq!(loaded.token, original.token);
        assert_eq!(loaded.username, original.username);
        assert_eq!(loaded.avatar_url, original.avatar_url);
        assert_eq!(loaded.created_at, original.created_at);
    }

    #[test]
    #[serial]
    fn test_load_api_token_from_env_trims_value() {
        let _token = TestEnvGuard::set("TOKSCALE_API_TOKEN", "  tt_ci_token  ");

        assert_eq!(load_api_token_from_env(), Some("tt_ci_token".to_string()));
    }

    #[test]
    #[serial]
    fn test_load_api_token_from_env_ignores_empty_values() {
        let _token = TestEnvGuard::set("TOKSCALE_API_TOKEN", "   ");

        assert_eq!(load_api_token_from_env(), None);
    }

    #[test]
    #[serial]
    fn test_resolve_api_token_prefers_env_over_saved_credentials() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());
        let _token = TestEnvGuard::set("TOKSCALE_API_TOKEN", "tt_env_token");

        save_credentials(&Credentials {
            token: "tt_saved_token".to_string(),
            username: "saved-user".to_string(),
            avatar_url: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

        let auth = resolve_api_token().unwrap();

        assert_eq!(auth.token, "tt_env_token");
        assert_eq!(auth.username.as_deref(), None);
        assert_eq!(auth.source, ApiTokenSource::Environment);
    }

    #[test]
    fn qr_login_payload_round_trips_through_json() {
        let payload = qr_login_payload("tok_abc123", "alice").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["token"], "tok_abc123");
        assert_eq!(parsed["username"], "alice");
    }

    #[test]
    fn qr_login_payload_escapes_dangerous_username_chars() {
        // The old hand-rolled format!() would have produced invalid JSON for
        // any of these inputs; serde_json must escape them safely.
        for bad in [
            "alice\"; DROP TABLE users;--",
            "alice\\",
            "with\nnewline",
            "tab\there",
            r#"quote"and\backslash"#,
        ] {
            let payload = qr_login_payload("tok", bad).unwrap();
            let parsed: serde_json::Value =
                serde_json::from_str(&payload).expect("must remain valid JSON");
            assert_eq!(
                parsed["username"], bad,
                "round-trip must preserve the original username"
            );
        }
    }

    #[test]
    fn qr_login_payload_escapes_dangerous_token_chars() {
        let payload = qr_login_payload(r#"tok"with"quotes"#, "bob").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["token"], r#"tok"with"quotes"#);
        assert_eq!(parsed["username"], "bob");
    }

    #[test]
    #[serial]
    fn sync_stored_credentials_updates_matching_token_username() {
        let temp_dir = TempDir::new().unwrap();
        let _home = TestEnvGuard::set("HOME", temp_dir.path());

        save_credentials(&Credentials {
            token: "tt_account_token".to_string(),
            username: "Jackson57279".to_string(),
            avatar_url: Some("https://avatars.githubusercontent.com/u/181460144?v=4".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

        // Mismatched token must not overwrite saved credentials.
        assert!(!sync_stored_credentials_profile(
            "tt_other_token",
            "SomeoneElse",
            None
        ));
        assert_eq!(load_credentials().unwrap().username, "Jackson57279");

        // Matching token updates username in place and preserves created_at/avatar.
        assert!(sync_stored_credentials_profile(
            "tt_account_token",
            "Freakyskittle",
            None
        ));
        let updated = load_credentials().unwrap();
        assert_eq!(updated.username, "Freakyskittle");
        assert_eq!(updated.token, "tt_account_token");
        assert_eq!(updated.created_at, "2026-01-01T00:00:00Z");

        // Idempotent when already synced.
        assert!(!sync_stored_credentials_profile(
            "tt_account_token",
            "Freakyskittle",
            None
        ));
    }
}
