//! Computer MCP 的工具声明、有限入参和模型结果格式。
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const START: &str = "start_visual_test";
pub(super) const LOOK: &str = "look_visual_test";
pub(super) const ACT: &str = "act_visual_test";
pub(super) const END: &str = "end_visual_test";

/// 列出限定操作，保留现有 Codex 显式委托工具。
pub(in crate::screen) fn tools() -> [Value; 4] {
    let session = json!({"type":"string","description":"Session ID from start_visual_test."});
    [
        tool(
            START,
            "Start an isolated test in a registered Codync worktree or development server when your own authorized visual tools lack a required capability, or when the user requests Codync's isolated test. Supply exactly one target ID and the required checks. Report denied access on the original route.",
            &["goal", "steps"],
            &json!({
                "worktreeId":{"type":"string"}, "devServerId":{"type":"string"}, "goal":{"type":"string"},
                "steps":{"type":"array","minItems":1,"maxItems":12,"items":{"type":"object","required":["label"],"additionalProperties":false,
                    "properties":{"label":{"type":"string"},"imageRequired":{"type":"boolean"}}}}
            }),
        ),
        tool(
            LOOK,
            "Read controls and state first. Request a screenshot only for visual evidence; crop it when possible. If the picture is unavailable to you, the saved screenshot can be reviewed in chat. Set step to the 1-based check number.",
            &["sessionId"],
            &json!({
                "sessionId":session, "step":{"type":"integer","minimum":1}, "screenshot":{"type":"boolean"},
                "region":{"type":"object","required":["x","y","width","height"],"additionalProperties":false,
                    "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":{"type":"integer"},"height":{"type":"integer"}}}
            }),
        ),
        tool(
            ACT,
            "Click or fill an exact accessible role and name from look_visual_test. Coordinate clicks and scrolling require a fresh snapshot ID and viewport coordinates.",
            &["sessionId", "action"],
            &json!({
                "sessionId":session, "action":{"enum":["click","input","scroll"]}, "role":{"type":"string"},
                "name":{"type":"string"}, "text":{"type":"string"}, "snapshotId":{"type":"string"},
                "x":{"type":"number"}, "y":{"type":"number"}, "deltaY":{"type":"number"}
            }),
        ),
        tool(
            END,
            "Finish the test and send the verdict and saved evidence to the original chat. Report each required step truthfully. Use needs_confirmation for visual evidence you cannot inspect.",
            &["sessionId", "results"],
            &json!({
                "sessionId":session, "results":{"type":"array","maxItems":12,"items":{"type":"object","additionalProperties":false,
                    "required":["step","status","observation"],
                    "properties":{"step":{"type":"integer","minimum":1},"status":{"enum":["passed","failed","blocked","needs_confirmation","cancelled"]},"observation":{"type":"string"}}}}
            }),
        ),
    ]
}

/// 加入统一工具描述和严格顶层字段校验。
fn tool(name: &str, description: &str, required: &[&str], properties: &Value) -> Value {
    json!({"name":name,"description":description,"inputSchema":{
        "type":"object","required":required,"properties":properties,"additionalProperties":false
    }})
}

/// 默认只发文本；截图只在经过验证的当前回合用标准 MCP 图片块返回。
pub(super) fn content(value: &Value, image: Option<&str>) -> Value {
    let mut blocks = vec![json!({"type":"text","text":value.to_string()})];
    if let Some(image) = image {
        blocks.push(json!({"type":"image","mimeType":"image/png","data":image}));
    }
    json!({"content":blocks})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Look {
    session_id: String,
    #[serde(default)]
    screenshot: bool,
    step: Option<usize>,
    region: Option<Region>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// 执行器只接收规范化的截图开关、裁剪及步骤。字符串不能被 Node 当作真值。
pub(super) fn prepare_look(args: &mut Value, steps: usize) -> Result<Option<usize>> {
    let look: Look = serde_json::from_value(args.take())?;
    ensure!(look.region.is_none() || look.screenshot, "A screenshot region requires screenshot=true.");
    ensure!(look.step.is_none_or(|step| (1..=steps).contains(&step)), "Unknown visual check number.");
    *args = json!({"op":"look","sessionId":look.session_id,"screenshot":look.screenshot,"region":look.region});
    Ok(look.step)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 截图只接受明确的真或假，并保留标准 MCP 图片格式。
    #[test]
    fn only_the_explicit_image_flag_requests_png() {
        let mut bad = json!({"sessionId":"current","screenshot":"false"});
        assert!(prepare_look(&mut bad, 1).is_err());
        let mut valid = json!({"sessionId":"current","step":1});
        assert_eq!(prepare_look(&mut valid, 1).unwrap(), Some(1));
        assert_eq!(valid["screenshot"], false);
        assert_eq!(content(&Value::Null, None)["content"].as_array().unwrap().len(), 1);
        assert_eq!(content(&Value::Null, Some("test"))["content"][1]["mimeType"], "image/png");
    }
}
