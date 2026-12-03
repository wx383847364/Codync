//! Computer MCP 的工具声明、有限入参和模型结果格式。
use super::Session;
use crate::LockExt;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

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
            "Start an isolated test in a registered Codync worktree or development server when your own authorized visual tools lack a required capability, or when the user requests Codync's isolated test. For an authorized native macOS background test use nativeWindow, an already opened dedicated window identified by pid and windowId. Supply one target and required checks. Report denied access on the original route.",
            &["goal", "steps"],
            &json!({
                "worktreeId":{"type":"string"}, "devServerId":{"type":"string"}, "goal":{"type":"string"},
                "nativeWindow":{"type":"object","required":["pid","windowId"],"additionalProperties":false,
                    "properties":{"pid":{"type":"integer","minimum":1},"windowId":{"type":"integer","minimum":1}}},
                "steps":{"type":"array","minItems":1,"maxItems":12,"items":{"type":"object","required":["label"],"additionalProperties":false,
                    "properties":{"label":{"type":"string"},"imageRequired":{"type":"boolean"},"inputRequired":{"type":"boolean"}}}}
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
            "Click or fill an exact accessible role and name from look_visual_test. Coordinate clicks and scrolling require a fresh snapshot ID. For native windows use one click or press_key per numbered step, then look on the same step and confirm with an independent observation. Missing evidence means blocked; never retry with foreground input.",
            &["sessionId", "action"],
            &json!({
                "sessionId":session, "action":{"enum":["click","input","scroll","press_key","confirm"]},"step":{"type":"integer","minimum":1},
                "key":{"type":"string"},"elementToken":{"type":"string"},"button":{"enum":["left","right"]},"observation":{"type":"string"}, "role":{"type":"string"},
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

const NATIVE_STEP_TIMEOUT: Duration = Duration::from_secs(45);

pub(super) struct NativeProgress {
    pub(super) step: usize,
    deadline: Instant,
    acted: bool,
    pub(super) observed: bool,
}

impl NativeProgress {
    /// 确认一步之后才开始计算下一步的时间，截图和审批耗时计在所属步骤。
    pub(super) fn new(step: usize) -> Self {
        Self { step, deadline: Instant::now() + NATIVE_STEP_TIMEOUT, acted: false, observed: false }
    }

    /// 同一个截止时间供工具入口和宿主看门狗核验。
    pub(super) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// 不接受重复输入。输入前的画面不能用来证明输入之后的效果。
    fn dispatch(&mut self) -> Result<()> {
        ensure!(!self.acted, "Verify the previous input before attempting another step.");
        self.acted = true;
        self.observed = false;
        Ok(())
    }

    /// 声明关键输入的步骤必须有一次输入和后置观察，纯读步骤只需观察。
    fn verify(&self, input_required: bool) -> Result<()> {
        ensure!(
            self.observed && (!input_required || self.acted),
            "Inspect the current step after its required input before confirming."
        );
        Ok(())
    }
}

/// 只允许正在计时的步骤操作，清掉本步输入前的图片，避免旧证据冒充后置断言。
pub(super) fn begin_native_command(run: &Session, name: &str, look_step: Option<usize>, args: &Value) -> Result<()> {
    let mut evidence = run.evidence.locked();
    let progress = evidence
        .native_progress
        .as_mut()
        .filter(|p| p.step <= run.test.steps.len())
        .context("All native checks have been confirmed. Finish the test.")?;
    ensure!(!progress.expired(), "The native step timed out.");
    let number = if name == LOOK { look_step } else { args["step"].as_u64().and_then(|n| usize::try_from(n).ok()) };
    ensure!(number == Some(progress.step), "Use the current native check number.");
    if name == ACT {
        progress.dispatch()?;
        let step = progress.step;
        // 保留输入前图作为阻塞诊断，只有输入后新抓到的图才有资格通过。
        evidence.delivered_steps.retain(|n| *n != step);
    }
    Ok(())
}

/// 一步只在本步窗口状态取证后推进，最后一步确认后仍有固定时间发布结果。
pub(super) fn confirm_native(run: &Session, args: &Value) -> Result<Value> {
    let mut evidence = run.evidence.locked();
    let progress = evidence
        .native_progress
        .as_ref()
        .filter(|p| p.step <= run.test.steps.len())
        .context("All native checks have been confirmed. Finish the test.")?;
    ensure!(!progress.expired(), "The native step timed out.");
    let step = progress.step;
    ensure!(args["step"] == step, "Use the current native check number.");
    let check = &run.test.steps[step - 1];
    progress.verify(check.input_required)?;
    ensure!(
        args["observation"].as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 800),
        "Describe the independently observed effect."
    );
    ensure!(
        !check.image_required || evidence.delivered_steps.contains(&step),
        "This step needs a screenshot available to the model. End as blocked if you cannot verify it."
    );
    evidence.snapshot_id = None;
    evidence.native_progress = Some(NativeProgress::new(step + 1));
    Ok(content(
        &json!({"status":"confirmed","step":step,"nextStep":(step < run.test.steps.len()).then_some(step + 1)}),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 窗口的输入回执和前置截图不能单独通过验收，缺少后置观察必须阻塞。
    #[test]
    fn native_input_needs_a_fresh_observation() {
        let mut step = NativeProgress::new(1);
        step.observed = true;
        assert!(step.verify(true).is_err());
        step.dispatch().unwrap();
        assert!(step.dispatch().is_err());
        assert!(step.verify(true).is_err());
        step.observed = true;
        assert!(step.verify(true).is_ok());
        step.deadline = Instant::now();
        assert!(step.expired());
    }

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
