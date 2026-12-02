//! `CodeBuddy`'s ACP extensions (its CLI runs `CodeBuddy` Code and `WorkBuddy`): a prompt that fails answers `refusal`
//! with the error in `_meta["codebuddy.ai/errorMessage"]`, `authenticate` posts the sign-in page on
//! `_codebuddy.ai/authUrl`, and `_codebuddy.ai/getUserInfo` names the signed-in account.

use super::{Incoming, rpc_error};
use anyhow::Result;
use serde_json::{Value, json};

/// A `session/prompt` answer, with the error `CodeBuddy` hides in a refusal returned as that error, so a sign-in, a
/// fallback or the agent's own words follow from it as from any other agent's error answer.
pub fn prompt_result(result: Value) -> Result<Value> {
    let Some(raw) = result["_meta"]["codebuddy.ai/errorMessage"].as_str().filter(|_| result["stopReason"] == "refusal")
    else {
        return Ok(result);
    };
    let error =
        serde_json::from_str::<Value>(raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({"message": raw}));
    Err(rpc_error(&error).into())
}

/// The sign-in page `authenticate` posted, when it is a web page: the host opens it in the browser.
pub fn sign_in_url(incoming: &Incoming) -> Option<String> {
    let Incoming::Notification { method, params } = incoming else { return None };
    let url = params["authUrl"].as_str().filter(|_| method == "_codebuddy.ai/authUrl")?;
    let url = reqwest::Url::parse(url).ok()?;
    (matches!(url.scheme(), "https" | "http") && url.has_host()).then(|| url.into())
}

/// 兼容新旧 CLI 的令牌字段，只借用内存中的值，不向日志或客户端输出。
pub(crate) fn access_token(info: &Value) -> Option<&str> {
    // 空的新字段可以回退到旧字段；账号名称本身不表示会话已完成解密。
    ["accessToken", "token"]
        .into_iter()
        .find_map(|key| info["userInfo"][key].as_str().filter(|token| !token.is_empty()))
}

/// 已知会改写 `CodeBuddy` 系列的配置目录、产品或模型地址的环境变量。
pub(crate) const ROUTING_ENVIRONMENT: &[&str] = &[
    "CODEBUDDY_HOME",
    "CODEBUDDY_CONFIG_DIR",
    "WORKBUDDY_CONFIG_DIR",
    "CODEBUDDY_BASE_URL",
    "CODEBUDDY_INTERNET_ENVIRONMENT",
    "CODEBUDDY_INTERNET_ENVIROMENT",
    "ACC_PRODUCT_CONFIG",
    "ACC_PRODUCT_CONFIG_V3",
    "ACC_PRODUCT_CONFIG_V2",
    "ACC_PRODUCT_CONFIG_PATH",
];

/// 只接受实测过的原生 ACP 程序、版本和默认路由。未知链路由用户看证据。
#[cfg(target_os = "macos")]
pub(crate) async fn verified_visual_adapter(
    backend: &str,
    customized: bool,
    candidate: &crate::agent::registry::Cmd,
    cwd: &str,
    env: &[(String, String)],
) -> bool {
    use std::{path::Path, process::Stdio, time::Duration};
    if backend != "codebuddy" || customized || candidate.args != "--acp" || has_visual_override(env) {
        return false;
    }
    let Some(path) = ["codebuddy", "cbc"]
        .into_iter()
        .filter_map(crate::agent::backends::which)
        .find(|path| crate::shell::quote(&path.to_string_lossy()) == candidate.program)
    else {
        return false;
    };
    if !default_visual_settings(Path::new(cwd)).await {
        return false;
    }
    let mut command = tokio::process::Command::new(path);
    command.arg("--version").current_dir(cwd).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(3), command.output()).await.is_ok_and(|output| {
        output
            .is_ok_and(|output| output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "2.188.0")
    })
}

/// 有自定义 endpoint 或账号产品配置时，同名模型不能复用已验证链路。
#[cfg(target_os = "macos")]
fn has_visual_override(env: &[(String, String)]) -> bool {
    ROUTING_ENVIRONMENT
        .iter()
        .chain(["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL", "OPENAI_API_BASE"].iter())
        .any(|key| std::env::var_os(key).is_some() || env.iter().any(|(name, _)| name == key))
}

/// 检查用户、项目和本地设置。配置无法读取时保守地保留图片给用户审核。
#[cfg(target_os = "macos")]
async fn default_visual_settings(cwd: &std::path::Path) -> bool {
    let folders = cwd
        .ancestors()
        .map(|folder| folder.join(".codebuddy"))
        .chain(dirs::home_dir().into_iter().map(|home| home.join(".codebuddy")));
    for folder in folders {
        if tokio::fs::try_exists(folder.join("models.json")).await.unwrap_or(true) {
            return false;
        }
        for file in ["settings.json", "settings.local.json"] {
            let text = match tokio::fs::read_to_string(folder.join(file)).await {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            let Ok(settings) = serde_json::from_str::<Value>(&text) else { return false };
            if ["endpoint", "enterpriseEndpoint", "envRouteMode", "modelProviders", "providers"]
                .iter()
                .any(|key| !settings[key].is_null())
                || ROUTING_ENVIRONMENT.iter().any(|key| !settings["env"][key].is_null())
            {
                return false;
            }
        }
    }
    true
}

/// 模型必须由正处理当前回合的 ACP 会话确认。
#[cfg(target_os = "macos")]
pub(crate) fn verified_visual_model(adapter: bool, model: Option<&str>) -> bool {
    adapter && model == Some("hy4std")
}

#[cfg(test)]
mod tests {
    use super::super::{AUTH_REQUIRED, RpcError, needs_sign_in};
    use super::*;

    /// 旧记录中的账号名称不能掩盖令牌缺失，并兼容两种有效令牌字段。
    #[test]
    fn account_name_without_access_token_is_signed_out() {
        assert!(access_token(&json!({"userInfo": {"userId": "old"}})).is_none());
        assert!(access_token(&json!({"userInfo": null})).is_none());
        assert_eq!(access_token(&json!({"userInfo": {"accessToken": "new"}})), Some("new"));
        assert_eq!(access_token(&json!({"userInfo": {"accessToken": "", "token": "legacy"}})), Some("legacy"));
    }

    /// 未确认的模型、版本或配置继续保存证据，不走图像工具链。
    #[cfg(target_os = "macos")]
    #[test]
    fn images_require_the_confirmed_adapter_and_model() {
        assert!(!verified_visual_model(false, Some("hy4std")));
        assert!(!verified_visual_model(true, None));
        assert!(!verified_visual_model(true, Some("hy4flash")));
        assert!(verified_visual_model(true, Some("hy4std")));
        assert!(has_visual_override(&[("CODEBUDDY_BASE_URL".into(), "https://example.invalid".into())]));
    }

    fn refusal(error: &str) -> Value {
        json!({"stopReason": "refusal", "_meta": {"codebuddy.ai/errorMessage": error}})
    }

    fn error_of(result: Value) -> anyhow::Error {
        prompt_result(result).expect_err("an error in the refusal")
    }

    #[test]
    fn a_refusal_that_hides_a_sign_in_error_asks_to_sign_in() {
        let error = error_of(refusal(
            r#"{"code":-32000,"message":"Authentication required","data":{"details":"Please use /login command to sign in to your account","category":"auth"}}"#,
        ));
        let rpc = error.downcast_ref::<RpcError>().expect("an RpcError");
        assert_eq!((rpc.code, rpc.kind.as_deref()), (AUTH_REQUIRED, Some("auth")));
        assert!(needs_sign_in(&error));
        assert!(error.to_string().contains("sign in to your account"));
    }

    #[test]
    fn a_custom_model_key_error_shows_its_own_words() {
        let error = error_of(refusal(
            r#"{"code":-32603,"message":"Internal error","data":{"details":"Authentication failed for custom model my-model. Check if the apiKey in your models.json is correct","category":"custom_model_auth"}}"#,
        ));
        assert!(!needs_sign_in(&error), "signing in doesn't fix a bad key in models.json");
        assert!(error.to_string().contains("models.json"));
    }

    #[test]
    fn a_plain_refusal_or_answer_stays() {
        let plain = json!({"stopReason": "refusal"});
        assert_eq!(prompt_result(plain.clone()).unwrap(), plain);
        let done = json!({"stopReason": "end_turn", "_meta": {"codebuddy.ai/errorMessage": "{}"}});
        assert_eq!(prompt_result(done.clone()).unwrap(), done);
        assert_eq!(error_of(refusal("Network unreachable")).to_string(), "Network unreachable");
    }

    #[test]
    fn only_a_web_page_is_opened() {
        let posted = |url: &str| Incoming::Notification {
            method: "_codebuddy.ai/authUrl".into(),
            params: json!({"authUrl": url}),
        };
        assert_eq!(
            sign_in_url(&posted("https://www.workbuddy.ai/login?state=a b")).as_deref(),
            Some("https://www.workbuddy.ai/login?state=a%20b")
        );
        for refused in ["file:///etc/passwd", "javascript:alert(1)", "workbuddy://login", "https://", "not a url"] {
            assert_eq!(sign_in_url(&posted(refused)), None, "{refused}");
        }
        let other =
            Incoming::Notification { method: "session/update".into(), params: json!({"authUrl": "https://x.dev"}) };
        assert_eq!(sign_in_url(&other), None);
    }
}
